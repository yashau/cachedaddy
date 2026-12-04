//! The dialer on loopback, with the resolver and the routing table stood in for.

use std::io;
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::TcpListener;
use tower_service::Service as _;

use super::{Dialer, Resolve, Route, system_route};
use crate::tests::ClosedPort;

fn answers(addresses: Vec<SocketAddr>) -> Resolve {
    Arc::new(move |_, _| {
        let addresses = addresses.clone();
        Box::pin(async move { Ok(addresses) })
    })
}

/// A routing table with no IPv6 route; the addresses it was asked about.
fn no_ipv6(asked: &Arc<Mutex<Vec<SocketAddr>>>) -> Route {
    let asked = Arc::clone(asked);
    Arc::new(move |address| {
        asked.lock().unwrap().push(address);
        if address.is_ipv6() {
            Err(io::Error::from_raw_os_error(101))
        } else {
            Ok(())
        }
    })
}

fn uri(text: &str) -> http::Uri {
    text.parse().unwrap()
}

#[tokio::test]
async fn a_failure_names_every_address_and_skips_those_without_a_route() {
    let held = [ClosedPort::new(), ClosedPort::new()];
    let (closed, other) = (held[0].port(), held[1].port());
    let addresses: Vec<SocketAddr> = vec![
        format!("[2001:db8::1]:{closed}").parse().unwrap(),
        format!("127.0.0.1:{closed}").parse().unwrap(),
        format!("127.0.0.1:{other}").parse().unwrap(),
    ];
    let asked = Arc::new(Mutex::new(Vec::new()));
    let mut dialer = Dialer::with(
        Duration::from_secs(2),
        answers(addresses.clone()),
        no_ipv6(&asked),
    );
    let started = Instant::now();
    let error = dialer
        .call(uri(&format!("http://registry.example:{closed}/v2/")))
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        *asked.lock().unwrap(),
        addresses,
        "each address's route was asked"
    );
    let unreachable = io::Error::from_raw_os_error(101);
    assert!(
        error.starts_with("cannot connect to registry.example: "),
        "{error}"
    );
    for expected in [
        format!("[2001:db8::1]:{closed} not tried, no route: {unreachable}"),
        format!("127.0.0.1:{closed} {}", refused_text(closed).await),
        format!("127.0.0.1:{other} {}", refused_text(other).await),
    ] {
        assert!(error.contains(&expected), "{expected:?} not in {error:?}");
    }
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the IPv6 address was never tried, so its family's timeout was not waited for"
    );
}

/// What connecting to a closed port on loopback fails with, as the OS words it.
async fn refused_text(port: u16) -> String {
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap_err()
        .to_string()
}

/// A port refused on both loopbacks while these live: [`ClosedPort`] holds `127.0.0.1`, and a
/// socket bound on `[::1]` (never listening, without `SO_REUSEADDR`) holds the IPv6 side, which
/// the IPv4 bind leaves to any socket. Without IPv6 loopback there is no IPv6 side to hold.
fn closed_on_both() -> (ClosedPort, Option<tokio::net::TcpSocket>) {
    for _ in 0..5 {
        let held = ClosedPort::new();
        let Ok(v6) = tokio::net::TcpSocket::new_v6() else {
            return (held, None);
        };
        match v6.bind(SocketAddr::from((Ipv6Addr::LOCALHOST, held.port()))) {
            Ok(()) => return (held, Some(v6)),
            // Another socket holds the port on IPv6: try another.
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {}
            Err(_) => return (held, None),
        }
    }
    panic!("no port free on both loopbacks in five tries");
}

#[tokio::test]
async fn the_first_address_that_answers_is_used_and_a_failing_family_gives_way_at_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let open = listener.local_addr().unwrap().port();
    let (held, _held_v6) = closed_on_both();
    let closed = held.port();
    // IPv6 first, as getaddrinfo puts it on a dual-stack host: its address fails at once (it
    // is refused, or this host has no IPv6 loopback), so IPv4 starts before the 300 ms.
    let addresses: Vec<SocketAddr> = vec![
        format!("[::1]:{closed}").parse().unwrap(),
        format!("127.0.0.1:{closed}").parse().unwrap(),
        format!("127.0.0.1:{open}").parse().unwrap(),
    ];
    let mut dialer = Dialer::with(
        Duration::from_secs(2),
        answers(addresses),
        Arc::new(|_| Ok(())),
    );
    let started = Instant::now();
    let stream = dialer
        .call(uri(&format!("http://registry.example:{open}/")))
        .await
        .unwrap();
    assert_eq!(
        stream.inner().peer_addr().unwrap().port(),
        open,
        "the address that answers"
    );
    assert!(
        started.elapsed() < super::HAPPY_EYEBALLS,
        "took {:?}",
        started.elapsed()
    );
    assert!(stream.inner().nodelay().unwrap(), "no delay, as before");
}

#[tokio::test]
async fn an_address_literal_is_not_resolved_and_a_name_that_fails_to_resolve_says_so() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let open = listener.local_addr().unwrap().port();
    let never: Resolve = Arc::new(|host, _| {
        Box::pin(async move { Err(io::Error::other(format!("{host} is unknown"))) })
    });
    let mut dialer = Dialer::with(Duration::from_secs(2), never, Arc::new(|_| Ok(())));
    assert!(
        dialer
            .call(uri(&format!("http://127.0.0.1:{open}/")))
            .await
            .is_ok()
    );
    let error = dialer
        .call(uri("https://nowhere.example/"))
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "cannot connect to nowhere.example: cannot resolve it: nowhere.example is unknown"
    );
}

#[test]
fn the_routing_table_is_asked_without_sending() {
    assert!(system_route()("127.0.0.1:9".parse().unwrap()).is_ok());
}

fn prefixes(texts: &[&str]) -> Vec<crate::net::AddrPrefix> {
    texts
        .iter()
        .map(|text| crate::net::AddrPrefix::try_from((*text).to_owned()).unwrap())
        .collect()
}

/// A routing table with a route to loopback alone, so a test that goes wrong sends nothing off
/// this host; the addresses it was asked about.
fn loopback_only(asked: &Arc<Mutex<Vec<SocketAddr>>>) -> Route {
    let asked = Arc::clone(asked);
    Arc::new(move |address| {
        asked.lock().unwrap().push(address);
        if address.ip().is_loopback() {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(101))
        }
    })
}

#[tokio::test]
async fn a_guarded_dialer_connects_to_no_private_address_unless_allowed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let open = listener.local_addr().unwrap().port();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let metadata: Vec<SocketAddr> = vec![
        "169.254.169.254:80".parse().unwrap(),
        "10.0.0.1:80".parse().unwrap(),
        "[fd00::1]:80".parse().unwrap(),
    ];
    let mut dialer = Dialer::with(
        Duration::from_secs(2),
        answers(metadata),
        loopback_only(&asked),
    )
    .guarded(&[]);
    let error = dialer.call(uri("http://cdn.example/x")).await.unwrap_err();
    assert!(error.refused, "{error}");
    let text = error.to_string();
    for (address, kind) in [
        ("169.254.169.254:80", "link-local"),
        ("10.0.0.1:80", "private"),
        ("[fd00::1]:80", "unique local"),
    ] {
        let expected = format!(
            "{address} not tried: a {kind} address, which another host's redirect or token realm reaches \
             only when fetch.redirect_private allows it"
        );
        assert!(text.contains(&expected), "{expected:?} not in {text:?}");
    }
    assert!(
        asked.lock().unwrap().is_empty(),
        "nothing was even routed, let alone sent"
    );

    // An address literal is checked too, though it is never resolved.
    let literal = dialer
        .call(uri(&format!("http://127.0.0.1:{open}/")))
        .await
        .unwrap_err();
    assert!(literal.refused, "{literal}");

    // Of a name's addresses only those allowed are tried (the private one is never sent to);
    // an allowed prefix is reached.
    let asked = Arc::new(Mutex::new(Vec::new()));
    let mut mixed = Dialer::with(
        Duration::from_secs(2),
        answers(vec![
            "10.0.0.1:80".parse().unwrap(),
            format!("127.0.0.1:{open}").parse().unwrap(),
        ]),
        loopback_only(&asked),
    )
    .guarded(&prefixes(&["127.0.0.0/8"]));
    let stream = mixed.call(uri("http://cdn.example/x")).await.unwrap();
    assert_eq!(stream.inner().peer_addr().unwrap().port(), open);
    assert_eq!(
        *asked.lock().unwrap(),
        [format!("127.0.0.1:{open}").parse::<SocketAddr>().unwrap()],
        "the refused address was not tried"
    );
}

#[tokio::test]
async fn a_guarded_dialer_judges_nat64_addresses_by_the_ipv4_address_behind_them() {
    // An IPv6-only network reaches IPv4-only hosts through NAT64: a public IPv4 address behind
    // the prefix is reached, a private one refused, with the well-known prefix and the site's.
    let asked = Arc::new(Mutex::new(Vec::new()));
    let addresses: Vec<SocketAddr> = vec![
        "[64:ff9b::808:808]:80".parse().unwrap(),
        "[64:ff9b::a00:1]:80".parse().unwrap(),
        "[2001:db8:64::101:101]:80".parse().unwrap(),
        "[2001:db8:64::a9fe:a9fe]:80".parse().unwrap(),
        "[64:ff9b:1::808:808]:80".parse().unwrap(),
    ];
    let mut dialer = Dialer::with(
        Duration::from_secs(2),
        answers(addresses),
        loopback_only(&asked),
    )
    .guarded_via(
        &prefixes(&["192.0.2.0/24"]),
        &prefixes(&["2001:db8:64::/96"]),
    );
    let error = dialer.call(uri("http://cdn.example/x")).await.unwrap_err();
    assert!(!error.refused, "some addresses were allowed: {error}");
    let text = error.to_string();
    for (address, kind) in [
        ("[64:ff9b::a00:1]:80", "private"),
        ("[2001:db8:64::a9fe:a9fe]:80", "link-local"),
        ("[64:ff9b:1::808:808]:80", "local-use NAT64"),
    ] {
        let expected = format!("{address} not tried: a {kind} address");
        assert!(text.contains(&expected), "{expected:?} not in {text:?}");
    }
    assert_eq!(
        *asked.lock().unwrap(),
        [
            "[64:ff9b::808:808]:80".parse::<SocketAddr>().unwrap(),
            "[2001:db8:64::101:101]:80".parse().unwrap(),
        ],
        "only the public addresses behind NAT64 were routed"
    );

    // redirect_private's IPv4 prefixes hold for the same address behind NAT64.
    let asked = Arc::new(Mutex::new(Vec::new()));
    let mut dialer = Dialer::with(
        Duration::from_secs(2),
        answers(vec!["[2001:db8:64::a00:5]:80".parse().unwrap()]),
        loopback_only(&asked),
    )
    .guarded_via(
        &prefixes(&["10.0.0.0/24"]),
        &prefixes(&["2001:db8:64::/96"]),
    );
    let error = dialer.call(uri("http://cdn.example/x")).await.unwrap_err();
    assert!(!error.refused, "{error}");
    assert_eq!(asked.lock().unwrap().len(), 1);
}
