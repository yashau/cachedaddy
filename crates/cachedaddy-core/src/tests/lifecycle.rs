//! A server's life past startup: sockets it inherits, a reload that swaps routes and
//! listeners or refuses a bad configuration, and a shutdown that drains within its grace.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cachedaddy_api::{BoxFuture, Plan, Request, Result};
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpStream;
use tokio::sync::Semaphore;

use super::{
    PlanStub, admin, caches, closed_within, gate, get, local, parse, prefixes, refused, route,
    send, start_with,
};
use crate::settings::{Listener, Tls};
use crate::{Drained, Handler, Inherited, Metrics, Response, Route, RouteTable, Server, Spec};

#[tokio::test]
async fn inherited_sockets_are_used_for_their_address() {
    let socket = std::net::TcpListener::bind(local()).unwrap();
    let address = socket.local_addr().unwrap();
    let server = Server::start(
        Spec {
            listeners: vec![Listener::new(address)],
            admin: admin(),
            admin_auth: Vec::new(),
            routes: RouteTable::new(caches()).unwrap(),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::new(Metrics::new().unwrap()),
        Inherited::from_sockets(vec![socket]),
    )
    .unwrap();
    assert_eq!(server.addresses().await, [address]);
    assert_eq!(
        send(address, &get("npm.example.org", "/x")).await.status,
        501
    );
}

#[tokio::test]
async fn reload_swaps_routes_and_keeps_unchanged_listeners() {
    let server = start_with(Listener::new(local()), caches(), Arc::new(PlanStub)).await;
    let address = server.addresses().await[0];
    assert!(
        send(address, &get("npm.example.org", "/x"))
            .await
            .body
            .contains("cache: npm\n")
    );
    // A keep-alive connection opened before the reload.
    let mut early = TcpStream::connect(address).await.unwrap();

    let routes = RouteTable::new(vec![route("npm-two", &["npm.example.org"], "/")]).unwrap();
    let reloaded = server
        .reload(
            vec![Listener::new(local())],
            &admin(),
            Vec::new(),
            routes,
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert_eq!(reloaded.kept, [local()]);
    assert!(reloaded.added.is_empty() && reloaded.removed.is_empty());
    assert_eq!(server.addresses().await, [address]);

    let reply = send(address, &get("npm.example.org", "/x")).await;
    assert!(reply.body.contains("cache: npm-two\n"), "{reply:?}");
    assert_eq!(
        send(address, &get("cache.example.org", "/x")).await.status,
        404
    );
    early
        .write_all(&get("npm.example.org", "/x"))
        .await
        .unwrap();
    let reply = parse(&closed_within(&mut early, Duration::from_secs(5)).await);
    assert!(reply.body.contains("cache: npm-two\n"), "{reply:?}");
}

#[tokio::test]
async fn reload_moves_listeners_and_refuses_a_bad_configuration() {
    let server = start_with(Listener::new(local()), caches(), Arc::new(PlanStub)).await;
    let old = server.addresses().await[0];

    let mut broken = Listener::new(local());
    broken.tls = Some(Tls::files(
        PathBuf::from("/nonexistent/cert.pem"),
        PathBuf::from("/nonexistent/key.pem"),
    ));
    let error = server
        .reload(
            vec![broken],
            &admin(),
            Vec::new(),
            RouteTable::default(),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("/nonexistent/cert.pem"),
        "{error}"
    );
    assert!(
        send(old, &get("npm.example.org", "/x"))
            .await
            .body
            .contains("cache: npm\n")
    );

    let moved = SocketAddr::from(([127, 0, 0, 2], 0));
    let mut changed_admin = admin();
    changed_admin.allow = prefixes(&["127.0.0.0/8"]);
    let reloaded = server
        .reload(
            vec![Listener::new(moved)],
            &changed_admin,
            Vec::new(),
            RouteTable::new(caches()).unwrap(),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert_eq!(reloaded.added, [moved]);
    assert_eq!(reloaded.removed, [local()]);
    assert_eq!(reloaded.needs_restart.len(), 1, "{reloaded:?}");
    let new = server.addresses().await[0];
    assert_eq!(new.ip(), moved.ip());
    assert!(refused(old).await, "the removed listener still accepts");
    assert_eq!(send(new, &get("npm.example.org", "/x")).await.status, 501);
}

#[tokio::test]
async fn shutdown_drains_in_flight_requests() {
    let (gate, mut waiting, open) = gate();
    let server = start_with(Listener::new(local()), caches(), gate).await;
    let address = server.addresses().await[0];
    let admin = server.admin_address();
    let in_flight = tokio::spawn(send(address, get("npm.example.org", "/x")));
    waiting.recv().await.unwrap();
    let shutdown = tokio::spawn(server.shutdown(Duration::from_secs(10)));
    assert!(refused(address).await, "still accepting while draining");
    // Time for a cut connection to reach the client, if it were cut.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!in_flight.is_finished(), "the in-flight request was cut");
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 503);
    open.add_permits(1);
    assert_eq!(in_flight.await.unwrap().status, 501);
    assert_eq!(shutdown.await.unwrap().cut, 0);
    assert!(
        refused(admin).await,
        "the admin listener outlived the shutdown"
    );
}

/// The router tests' handler, with work of its own running until `done` gives a permit: a fetch
/// whose clients have left.
#[derive(Debug)]
struct Busy {
    done: Arc<Semaphore>,
    aborted: Arc<AtomicUsize>,
}

impl Handler for Busy {
    fn serve(
        &self,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
    ) -> BoxFuture<'static, Result<Response>> {
        PlanStub.serve(route, request, plan)
    }

    fn idle(&self) -> BoxFuture<'static, ()> {
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            let _ = done.acquire().await;
        })
    }

    fn abort(&self) -> BoxFuture<'static, usize> {
        self.aborted.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(1))
    }
}

#[tokio::test]
async fn shutdown_waits_for_the_handlers_own_work_within_the_grace_period() {
    let done = Arc::new(Semaphore::new(0));
    let aborted = Arc::new(AtomicUsize::new(0));
    let busy = || {
        Arc::new(Busy {
            done: Arc::clone(&done),
            aborted: Arc::clone(&aborted),
        })
    };
    let server = start_with(Listener::new(local()), caches(), busy()).await;
    let admin = server.admin_address();
    let shutdown = tokio::spawn(server.shutdown(Duration::from_secs(10)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!shutdown.is_finished(), "the drain waits for the work");
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 503);
    done.add_permits(1);
    assert_eq!(shutdown.await.unwrap(), Drained { cut: 0, stopped: 0 });
    assert_eq!(aborted.load(Ordering::SeqCst), 0);

    // Past the grace period it is stopped.
    let done = Arc::new(Semaphore::new(0));
    let server = start_with(
        Listener::new(local()),
        caches(),
        Arc::new(Busy {
            done,
            aborted: Arc::clone(&aborted),
        }),
    )
    .await;
    let drained = server.shutdown(Duration::from_millis(100)).await;
    assert_eq!(drained, Drained { cut: 0, stopped: 1 });
    assert_eq!(aborted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shutdown_cuts_what_outlives_the_grace_period() {
    let (gate, mut waiting, _open) = gate();
    let server = start_with(Listener::new(local()), caches(), gate).await;
    let address = server.addresses().await[0];
    let in_flight = tokio::spawn(send(address, get("npm.example.org", "/x")));
    waiting.recv().await.unwrap();
    let drained = server.shutdown(Duration::from_millis(100)).await;
    assert_eq!(drained.cut, 1);
    assert_eq!(in_flight.await.unwrap().status, 0);
}
