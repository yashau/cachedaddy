//! A cache answers only on the listeners it names; elsewhere it does not exist.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpStream;

use super::{PlanStub, admin, caches, closed_within, get, local, parse, send};
use crate::settings::Listener;
use crate::{Inherited, Metrics, Route, RouteTable, Server, Spec};

/// A second listener, on another loopback address so its configured address is its own.
fn other() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 2], 0))
}

/// `caches()`, with npm on `npm` alone and the `/pypi` prefix on `pypi` alone.
fn routes(npm: SocketAddr, pypi: SocketAddr) -> Vec<Route> {
    caches()
        .into_iter()
        .map(|mut route| {
            match route.name.as_str() {
                "npm" => route.listeners = Some(vec![npm]),
                "pypi" => route.listeners = Some(vec![pypi]),
                _ => {}
            }
            route
        })
        .collect()
}

/// A server on `local()` and `other()`, and their bound addresses.
async fn start(routes: Vec<Route>) -> (Server, SocketAddr, SocketAddr) {
    let server = Server::start(
        Spec {
            listeners: vec![Listener::new(local()), Listener::new(other())],
            admin: admin(),
            admin_auth: Vec::new(),
            routes: RouteTable::new(routes).unwrap(),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::new(Metrics::new().unwrap()),
        Inherited::default(),
    )
    .await
    .unwrap();
    let bound = server.addresses().await;
    (server, bound[0], bound[1])
}

#[tokio::test]
async fn a_cache_on_other_listeners_is_not_there() {
    let (_server, first, second) = start(routes(other(), local())).await;
    let reply = send(second, &get("npm.example.org", "/lodash")).await;
    assert!(reply.body.contains("cache: npm\n"), "{reply:?}");
    // On the first it is the 404 of a host no cache answers, not a 403 that says it exists.
    let refused = send(first, &get("npm.example.org", "/lodash")).await;
    let unknown = send(first, &get("nothing.example.org", "/lodash")).await;
    assert_eq!(refused.status, 404, "{refused:?}");
    assert_eq!(
        refused.body,
        "not found: no cache answers at npm.example.org/lodash\n"
    );
    assert_eq!(
        unknown.body.replace("nothing", "npm"),
        refused.body,
        "{unknown:?}"
    );
    // Prefixes stay per listener: where `/pypi` is not, the host's `/` cache answers.
    let reply = send(first, &get("cache.example.org", "/pypi/simple/")).await;
    assert!(reply.body.contains("cache: pypi\n"), "{reply:?}");
    let reply = send(second, &get("cache.example.org", "/pypi/simple/")).await;
    assert!(reply.body.contains("cache: root\n"), "{reply:?}");
    // Caches that name no listeners are on both.
    for address in [first, second] {
        let reply = send(address, &get("cache.example.org", "/x")).await;
        assert!(reply.body.contains("cache: root\n"), "{reply:?}");
    }
}

#[tokio::test]
async fn a_reload_moves_a_cache_between_listeners_at_once() {
    let (server, first, second) = start(routes(local(), local())).await;
    assert!(
        send(first, &get("npm.example.org", "/x"))
            .await
            .body
            .contains("cache: npm\n")
    );
    assert_eq!(
        send(second, &get("npm.example.org", "/x")).await.status,
        404
    );
    // A keep-alive connection to the second, opened before the reload.
    let mut early = TcpStream::connect(second).await.unwrap();

    let reloaded = server
        .reload(
            vec![Listener::new(local()), Listener::new(other())],
            &admin(),
            Vec::new(),
            RouteTable::new(routes(other(), local())).unwrap(),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert_eq!(reloaded.kept, [local(), other()]);

    assert_eq!(send(first, &get("npm.example.org", "/x")).await.status, 404);
    let reply = send(second, &get("npm.example.org", "/x")).await;
    assert!(reply.body.contains("cache: npm\n"), "{reply:?}");
    early
        .write_all(&get("npm.example.org", "/x"))
        .await
        .unwrap();
    let reply = parse(&closed_within(&mut early, Duration::from_secs(5)).await);
    assert!(reply.body.contains("cache: npm\n"), "{reply:?}");
}
