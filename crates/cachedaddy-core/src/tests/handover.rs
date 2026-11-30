//! Two servers on one address, as in a handover: with `SO_REUSEPORT` the new one binds the old
//! one's listener and admin addresses while the old one serves, and serves alone once the old
//! one has drained.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use super::{PlanStub, get, route, send};
use crate::settings::{Admin, Listener};
use crate::{Inherited, Metrics, RouteTable, Server, Spec, StartError};

/// A server whose one cache (`name`) answers `cache.example.org`, on `listener` and `admin`.
async fn start(
    name: &str,
    listener: SocketAddr,
    admin: SocketAddr,
    inherited: Inherited,
) -> Result<Server, StartError> {
    Server::start(
        Spec {
            listeners: vec![Listener::new(listener)],
            admin: Admin {
                address: admin,
                ..Admin::default()
            },
            admin_auth: Vec::new(),
            routes: RouteTable::new(vec![route(name, &["cache.example.org"], "/")]).unwrap(),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::new(Metrics::new().unwrap()),
        inherited,
    )
    .await
}

/// Which server's cache answered a request to `address`.
async fn answered_by(address: SocketAddr) -> String {
    let reply = send(address, &get("cache.example.org", "/x")).await;
    assert_eq!(reply.status, 501, "{reply:?}");
    reply
        .body
        .lines()
        .find_map(|line| line.strip_prefix("cache: "))
        .unwrap_or_else(|| panic!("no cache named: {reply:?}"))
        .to_owned()
}

fn any_port() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

#[tokio::test]
async fn a_server_sharing_its_ports_lets_another_bind_them_and_take_over() {
    let old = start(
        "old",
        any_port(),
        any_port(),
        Inherited::default().sharing_ports(),
    )
    .await
    .unwrap();
    let address = old.addresses().await[0];
    let admin = old.admin_address();
    let new = start("new", address, admin, Inherited::default().sharing_ports())
        .await
        .expect("the new server binds the old one's addresses");
    assert_eq!(new.addresses().await, [address]);
    assert_eq!(new.admin_address(), admin);
    // Both accept: the kernel spreads connections across the two sockets.
    let mut seen = Vec::new();
    for _ in 0..64 {
        seen.push(answered_by(address).await);
    }
    assert!(seen.iter().any(|name| name == "new"), "{seen:?}");
    // The old one drains and closes its sockets; the new one serves every connection.
    let drained = old.shutdown(Duration::from_secs(5)).await;
    assert_eq!(drained.cut, 0);
    for _ in 0..32 {
        assert_eq!(answered_by(address).await, "new");
    }
    let reply = send(admin, &get("localhost", "/readyz")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
}

#[tokio::test]
async fn a_server_not_sharing_its_ports_keeps_them_to_itself() {
    let old = start("old", any_port(), any_port(), Inherited::default())
        .await
        .unwrap();
    let address = old.addresses().await[0];
    let refused = start(
        "new",
        address,
        any_port(),
        Inherited::default().sharing_ports(),
    )
    .await;
    assert!(
        matches!(&refused, Err(StartError::Bind { address: a, .. }) if *a == address),
        "{refused:?}"
    );
}
