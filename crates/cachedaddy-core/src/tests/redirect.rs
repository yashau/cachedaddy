//! A plain-HTTP listener's `redirect_to_https`: what no cache on it answers goes to a TLS
//! listener that serves it, with a `308`; what its own caches answer, and what no TLS listener
//! serves, stay as they were.

use std::net::SocketAddr;
use std::sync::Arc;

use cachedaddy_api::StatsCounts;

use super::{PlanStub, admin, caches, local, send, with_headers};
use crate::settings::Listener;
use crate::{Inherited, Metrics, Route, RouteTable, Server, Spec};

/// A TLS listener's configured address: only the route table's, never bound here.
fn secure(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 9], port))
}

/// `caches()` with npm on the plain listener alone (as an apt cache kept to plain HTTP) and
/// every other cache on the TLS listeners alone.
fn routes(tls: &[SocketAddr]) -> Vec<Route> {
    caches()
        .into_iter()
        .map(|mut route| {
            route.listeners = Some(if route.name.as_str() == "npm" {
                vec![local()]
            } else {
                tls.to_vec()
            });
            route
        })
        .collect()
}

/// A server whose one plain listener redirects to `tls` (at `https_port`, when set), and its
/// metrics.
async fn start(tls: &[SocketAddr], https_port: Option<u16>) -> (Server, SocketAddr, Arc<Metrics>) {
    let mut listener = Listener::new(local());
    listener.redirect_to_https = true;
    listener.https_port = https_port;
    listener.trusted_proxies = super::prefixes(&["127.0.0.0/8"]);
    let metrics = Arc::new(Metrics::new().unwrap());
    let server = Server::start(
        Spec {
            listeners: vec![listener],
            admin: admin(),
            admin_auth: Vec::new(),
            routes: RouteTable::new(routes(tls))
                .unwrap()
                .with_secure(tls.to_vec()),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::clone(&metrics),
        Inherited::default(),
    )
    .unwrap();
    let address = server.addresses().await[0];
    (server, address, metrics)
}

fn request(method: &str, host: &str, target: &str, headers: &str) -> Vec<u8> {
    format!(
        "{method} {target} HTTP/1.1\r\nHost: {host}\r\n{headers}Content-Length: 0\r\nConnection: \
         close\r\n\r\n"
    )
    .into_bytes()
}

fn location(head: &str) -> &str {
    head.lines()
        .find_map(|line| line.strip_prefix("location: "))
        .unwrap_or_default()
}

#[tokio::test]
async fn what_a_tls_listener_serves_is_redirected_and_the_listeners_own_caches_answer() {
    let (_server, address, metrics) = start(&[secure(8443), secure(443)], None).await;
    // Kept to plain HTTP: answered here, as ever.
    let own = send(address, request("GET", "npm.example.org", "/lodash", "")).await;
    assert!(own.body.contains("cache: npm\n"), "{own:?}");
    // Served over TLS: the same URL there, at the port HTTPS is known on, every method kept.
    for method in ["GET", "HEAD", "POST", "PUT"] {
        let reply = send(
            address,
            request(method, "Cache.Example.org.", "/pypi/simple/a/?x=1&y", ""),
        )
        .await;
        assert_eq!(reply.status, 308, "{method}: {reply:?}");
        assert_eq!(
            location(&reply.head),
            "https://cache.example.org/pypi/simple/a/?x=1&y",
            "{method}"
        );
    }
    // The documents about a host its caches on the TLS listener are in.
    let doc = send(
        address,
        request("GET", "cache.example.org", "/llms.txt", ""),
    )
    .await;
    assert_eq!(doc.status, 308, "{doc:?}");
    assert_eq!(location(&doc.head), "https://cache.example.org/llms.txt");
    // A redirect is answered before any cache is chosen: no cache's request, hit or miss.
    assert_eq!(metrics.stats.totals("pypi"), StatsCounts::default());
}

#[tokio::test]
async fn a_host_no_tls_listener_serves_is_404_never_a_redirect() {
    let (_server, address, _) = start(&[secure(443)], None).await;
    for (host, path) in [
        ("nothing.example.org", "/"),
        ("evil.example.net", "/pypi/simple/"),
        ("127.0.0.1", "/"),
        ("[::1]", "/"),
    ] {
        let reply = send(address, request("GET", host, path, "")).await;
        assert_eq!(reply.status, 404, "{host}{path}: {reply:?}");
        assert_eq!(location(&reply.head), "", "{host}{path}");
    }
    // A request that came over HTTPS to a proxy in front is not sent round again.
    let proxied = send(
        address,
        with_headers(
            "cache.example.org",
            "/pypi/simple/",
            "X-Forwarded-Proto: https\r\n",
        ),
    )
    .await;
    assert_eq!(proxied.status, 404, "{proxied:?}");
}

#[tokio::test]
async fn the_redirect_names_the_tls_listeners_port_or_https_port() {
    let (_server, address, _) = start(&[secure(8443)], None).await;
    let reply = send(address, request("GET", "cache.example.org", "/x", "")).await;
    assert_eq!(location(&reply.head), "https://cache.example.org:8443/x");
    let (_server, address, _) = start(&[secure(443)], Some(10443)).await;
    let reply = send(address, request("GET", "cache.example.org", "/x", "")).await;
    assert_eq!(location(&reply.head), "https://cache.example.org:10443/x");
    // A TLS listener on port 0 has no port to name until `https_port` names one.
    let (_server, address, _) = start(&[secure(0)], None).await;
    let reply = send(address, request("GET", "cache.example.org", "/x", "")).await;
    assert_eq!(reply.status, 404, "{reply:?}");
}
