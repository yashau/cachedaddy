//! The dialer on loopback, with the resolver and the routing table stood in for.

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::TcpListener;
use tower_service::Service as _;

use super::{Dialer, Resolve, Route, system_route};

/// A port on 127.0.0.1 nothing listens on.
async fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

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
    let closed = closed_port().await;
    let other = closed_port().await;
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

#[tokio::test]
async fn the_first_address_that_answers_is_used_and_a_failing_family_gives_way_at_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let open = listener.local_addr().unwrap().port();
    let closed = closed_port().await;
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
