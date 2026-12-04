//! IPv6: listeners on `[::]` with and without IPv4, sockets passed by systemd, v6 literals in
//! Host and forwarded headers, and v6 prefixes in allowlists and `anonymous_from`.
//!
//! Each test needs IPv6 loopback (`[::1]`) and says so, passing, where it is missing.

use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;

use super::access::{access_lines, capture};
use super::{PlanStub, Token, admin, get, prefixes, route, send, start_with, with_headers};
use crate::settings::{ForwardedHeaders, Listener};
use crate::{Inherited, Metrics, Route, RouteTable, Server, Spec, StartError};

/// Whether this host has IPv6 loopback; prints why the test passes without running if not. In
/// CI (`CI` set, as GitHub's runners set it, which have IPv6 loopback) its absence fails, so
/// the tests cannot silently stop running there.
fn ipv6_loopback() -> bool {
    match std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)) {
        Ok(_) => true,
        Err(error) if std::env::var_os("CI").is_some() => {
            panic!("CI is set but this runner has no IPv6 loopback ([::1]: {error})")
        }
        Err(error) => {
            eprintln!("SKIPPED: this host has no IPv6 loopback ([::1]: {error})");
            false
        }
    }
}

fn any6() -> SocketAddr {
    SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
}

/// The caches of these tests: `v4` allows loopback's IPv4 prefix, `v6` its IPv6 address, and
/// `literal` answers on an IPv6 literal host; `docs` allows the IPv6 documentation prefix and
/// `lab` admits it without credentials.
fn routes() -> Vec<Route> {
    let mut v4 = route("v4", &["v4.example.org"], "/");
    v4.allow = prefixes(&["127.0.0.0/8"]);
    let mut v6 = route("v6", &["v6.example.org"], "/");
    v6.allow = prefixes(&["::1/128"]);
    let mut docs = route("docs", &["docs.example.org"], "/");
    docs.allow = prefixes(&["2001:db8::/32"]);
    let mut lab = route("lab", &["lab.example.org"], "/");
    lab.auth = vec![("token".to_owned(), Arc::new(Token))];
    lab.anonymous_from = prefixes(&["2001:db8:1::/48"]);
    vec![
        v4,
        v6,
        docs,
        lab,
        route("literal", &["2001:DB8:0::1", "::1"], "/"),
    ]
}

async fn serve(listener: Listener) -> (Server, u16) {
    let server = start_with(listener, routes(), Arc::new(PlanStub)).await;
    let port = server.addresses().await[0].port();
    (server, port)
}

fn at(ip: &str, port: u16) -> SocketAddr {
    SocketAddr::new(ip.parse().unwrap(), port)
}

#[tokio::test]
async fn one_listener_on_the_ipv6_wildcard_takes_both_families() {
    if !ipv6_loopback() {
        return;
    }
    let (captured, _logging) = capture();
    let (_server, port) = serve(Listener::new(any6())).await;
    // IPv4 through the dual-stack socket is judged, and logged, as IPv4.
    let reply = send(at("127.0.0.1", port), &get("v4.example.org", "/x")).await;
    assert_eq!(reply.status, 501, "{reply:?}");
    let reply = send(at("127.0.0.1", port), &get("v6.example.org", "/x")).await;
    assert_eq!(reply.status, 403, "{reply:?}");
    // IPv6 by its own prefix.
    let reply = send(at("::1", port), &get("v6.example.org", "/x")).await;
    assert_eq!(reply.status, 501, "{reply:?}");
    let reply = send(at("::1", port), &get("v4.example.org", "/x")).await;
    assert_eq!(reply.status, 403, "{reply:?}");
    let lines = access_lines(&captured, 4).await;
    assert_eq!(lines.len(), 4, "{lines:?}");
    for (line, client) in lines.iter().zip(["127.0.0.1", "127.0.0.1", "::1", "::1"]) {
        assert!(
            line.contains(&format!("\"client\":\"{client}\"")),
            "{client} in {line}"
        );
    }
}

/// A server on `listener` whose one cache, `name`, answers `family.example.org`, so a reply
/// names the listener that took the connection.
fn family_server(listener: Listener, name: &str) -> Result<Server, StartError> {
    start_on(
        listener,
        vec![route(name, &["family.example.org"], "/")],
        Inherited::default(),
    )
}

#[tokio::test]
async fn an_ipv6_only_listener_leaves_ipv4_to_another() {
    if !ipv6_loopback() {
        return;
    }
    // The IPv4 listener binds first, so the port's IPv4 side is this test's and no other socket
    // on the host answers there; the IPv6-only listener then takes the same port, which a
    // dual-stack one cannot. The IPv4 bind leaves the port's IPv6 side free to any socket, so
    // one may hold it there: a few ports are tried. A dual-stack listener fails on each.
    let mut failures = Vec::new();
    let (_v4, _v6, port) = loop {
        let v4 = family_server(Listener::new(at("0.0.0.0", 0)), "on-v4").unwrap();
        let port = v4.addresses().await[0].port();
        let mut listener = Listener::new(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)));
        listener.ipv6_only = true;
        match family_server(listener, "on-v6") {
            Ok(v6) => break (v4, v6, port),
            Err(error) if failures.len() < 4 => failures.push(error.to_string()),
            Err(error) => panic!("no IPv6-only listener beside an IPv4 one: {error}; {failures:?}"),
        }
    };
    for (client, cache) in [("127.0.0.1", "on-v4"), ("::1", "on-v6")] {
        let reply = send(at(client, port), &get("family.example.org", "/x")).await;
        assert_eq!(reply.status, 501, "{client}: {reply:?}");
        assert!(
            reply.body.contains(&format!("cache: {cache}\n")),
            "{client}: {reply:?}"
        );
    }
}

/// A listening socket on `ip` (port 0) with `IPV6_V6ONLY` as given, as systemd would pass it.
fn passed(ip: Ipv6Addr, v6_only: bool) -> std::net::TcpListener {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV6,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )
    .unwrap();
    socket.set_only_v6(v6_only).unwrap();
    socket.bind(&SocketAddr::from((ip, 0)).into()).unwrap();
    socket.listen(16).unwrap();
    socket.into()
}

fn start_on(
    listener: Listener,
    routes: Vec<Route>,
    inherited: Inherited,
) -> Result<Server, StartError> {
    Server::start(
        Spec {
            listeners: vec![listener],
            admin: admin(),
            admin_auth: Vec::new(),
            routes: RouteTable::new(routes).unwrap(),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::new(Metrics::new().unwrap()),
        inherited,
    )
}

#[tokio::test]
async fn a_socket_systemd_passed_must_agree_on_ipv6_only() {
    if !ipv6_loopback() {
        return;
    }
    // On `[::]` the flag decides whether IPv4 arrives too, so it must be what was configured.
    for (socket_v6_only, listener_v6_only) in [(true, false), (false, true)] {
        let socket = passed(Ipv6Addr::UNSPECIFIED, socket_v6_only);
        let mut listener = Listener::new(socket.local_addr().unwrap());
        listener.ipv6_only = listener_v6_only;
        let error = start_on(listener, routes(), Inherited::from_sockets(vec![socket]))
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("set BindIPv6Only= in the socket unit to match ipv6_only"),
            "{error}"
        );
    }
    // Agreeing, it is used: IPv6 alone.
    let socket = passed(Ipv6Addr::UNSPECIFIED, true);
    let address = socket.local_addr().unwrap();
    let mut listener = Listener::new(address);
    listener.ipv6_only = true;
    let server = start_on(listener, routes(), Inherited::from_sockets(vec![socket])).unwrap();
    assert_eq!(server.addresses().await, [address]);
    let reply = send(at("::1", address.port()), &get("v6.example.org", "/x")).await;
    assert_eq!(reply.status, 501, "{reply:?}");
    drop(server);
    // On a particular IPv6 address the system makes every socket IPv6-only, so a socket passed
    // for `[::1]` is taken whatever ipv6_only says.
    for listener_v6_only in [false, true] {
        let socket = passed(Ipv6Addr::LOCALHOST, false);
        let address = socket.local_addr().unwrap();
        let mut listener = Listener::new(address);
        listener.ipv6_only = listener_v6_only;
        let server = start_on(listener, routes(), Inherited::from_sockets(vec![socket])).unwrap();
        let reply = send(address, &get("v6.example.org", "/x")).await;
        assert_eq!(reply.status, 501, "{reply:?}");
        drop(server);
    }
}

#[tokio::test]
async fn an_ipv6_literal_host_routes_and_makes_a_bracketed_base_url() {
    if !ipv6_loopback() {
        return;
    }
    let (_server, port) = serve(Listener::new(SocketAddr::from((Ipv6Addr::LOCALHOST, 0)))).await;
    for (host, base) in [
        (format!("[::1]:{port}"), format!("http://[::1]:{port}")),
        (
            "[2001:db8:0:0::1]:80".to_owned(),
            "http://[2001:db8::1]".to_owned(),
        ),
        (
            "[2001:DB8::1]:8080".to_owned(),
            "http://[2001:db8::1]:8080".to_owned(),
        ),
    ] {
        let reply = send(at("::1", port), &get(&host, "/x")).await;
        assert_eq!(reply.status, 501, "{host}: {reply:?}");
        assert!(reply.body.contains("cache: literal\n"), "{host}: {reply:?}");
        assert!(
            reply.body.contains(&format!("base_url: {base}\n")),
            "{host}: {reply:?}"
        );
    }
    // Unbracketed, or with a zone, it is no authority at all.
    for host in ["2001:db8::1", "[fe80::1%25lo]"] {
        let reply = send(at("::1", port), &get(host, "/x")).await;
        assert_eq!(reply.status, 400, "{host}: {reply:?}");
    }
}

#[tokio::test]
async fn ipv6_clients_and_hosts_behind_a_trusted_ipv6_proxy() {
    if !ipv6_loopback() {
        return;
    }
    let (captured, _logging) = capture();
    let mut forwarded = Listener::new(SocketAddr::from((Ipv6Addr::LOCALHOST, 0)));
    forwarded.trusted_proxies = prefixes(&["::1"]);
    forwarded.forwarded_headers = ForwardedHeaders::Forwarded;
    let (_rfc, rfc_port) = serve(forwarded).await;
    let mut x_forwarded = Listener::new(SocketAddr::from((Ipv6Addr::LOCALHOST, 0)));
    x_forwarded.trusted_proxies = prefixes(&["::1"]);
    let (_xf, xf_port) = serve(x_forwarded).await;
    let cases = [
        // RFC 7239: an IPv6 node is quoted and bracketed, with or without a port.
        (
            rfc_port,
            "docs.example.org",
            "Forwarded: for=\"[2001:db8::7]:4711\";proto=https\r\n",
            501,
            "https://docs.example.org",
        ),
        (
            rfc_port,
            "unused.example.org",
            "Forwarded: for=\"[2001:db8::7]\";host=\"[2001:db8::1]:8443\";proto=https\r\n",
            501,
            "https://[2001:db8::1]:8443",
        ),
        (
            rfc_port,
            "docs.example.org",
            "Forwarded: for=\"[2001:db9::7]\"\r\n",
            403,
            "",
        ),
        // X-Forwarded-For writes it bare, or bracketed with a port.
        (
            xf_port,
            "docs.example.org",
            "X-Forwarded-For: 2001:db8::7\r\n",
            501,
            "http://docs.example.org",
        ),
        (
            xf_port,
            "docs.example.org",
            "X-Forwarded-For: [2001:db8::7]:4711\r\nX-Forwarded-Host: [2001:db8::1]\r\n",
            501,
            "http://[2001:db8::1]",
        ),
        // A client the proxy names in an anonymous_from prefix needs no credential.
        (
            xf_port,
            "lab.example.org",
            "X-Forwarded-For: 2001:db8:1::9\r\n",
            501,
            "http://lab.example.org",
        ),
        (
            xf_port,
            "lab.example.org",
            "X-Forwarded-For: 2001:db8:2::9\r\n",
            401,
            "",
        ),
    ];
    for (port, host, headers, status, base) in cases {
        let reply = send(at("::1", port), &with_headers(host, "/x", headers)).await;
        assert_eq!(reply.status, status, "{headers}: {reply:?}");
        if status == 501 {
            assert!(
                reply.body.contains(&format!("base_url: {base}\n")),
                "{headers}: {reply:?}"
            );
        }
    }
    let lines = access_lines(&captured, cases.len()).await;
    assert!(
        lines
            .iter()
            .any(|line| line.contains("\"client\":\"2001:db8::7\"")),
        "{lines:?}"
    );
}
