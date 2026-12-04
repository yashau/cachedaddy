//! Who the client is: listener and cache allowlists, and the client address that trusted
//! proxies forward (`Forwarded`, `X-Forwarded-For`) and untrusted ones cannot.

use super::{get, local, prefixes, send, start, with_headers};
use crate::settings::Listener;

#[tokio::test]
async fn the_listener_allowlist_closes_other_peers() {
    let mut listener = Listener::new(local());
    listener.allow = prefixes(&["192.0.2.0/24"]);
    let (_server, address) = start(listener).await;
    let reply = send(address, &get("npm.example.org", "/lodash")).await;
    assert_eq!(reply.status, 0, "{reply:?}");

    let mut listener = Listener::new(local());
    listener.allow = prefixes(&["127.0.0.0/8"]);
    let (_server, address) = start(listener).await;
    assert_eq!(
        send(address, &get("npm.example.org", "/lodash"))
            .await
            .status,
        501
    );
}

#[tokio::test]
async fn the_cache_allowlist_answers_403() {
    let (_server, address) = start(Listener::new(local())).await;
    let reply = send(address, &get("members.example.org", "/x")).await;
    assert_eq!(reply.status, 403, "{reply:?}");
    assert!(reply.body.contains("cache members"), "{reply:?}");
}

#[tokio::test]
async fn allowlists_see_the_client_behind_a_trusted_proxy() {
    let mut listener = Listener::new(local());
    listener.allow = prefixes(&["192.0.2.0/24"]);
    listener.trusted_proxies = prefixes(&["127.0.0.1"]);
    let (_server, address) = start(listener).await;
    // The proxy itself is not an allowed client...
    let reply = send(address, &get("npm.example.org", "/x")).await;
    assert_eq!(reply.status, 403, "{reply:?}");
    // ...the client it forwards for is, at the listener and at the cache.
    let forwarded = with_headers(
        "members.example.org",
        "/x",
        "X-Forwarded-For: 192.0.2.9\r\n",
    );
    assert_eq!(send(address, &forwarded).await.status, 501);
    let forwarded = with_headers("npm.example.org", "/x", "X-Forwarded-For: 198.51.100.1\r\n");
    assert_eq!(send(address, &forwarded).await.status, 403);
}

#[tokio::test]
async fn a_clients_forwarded_through_a_trusted_proxy_changes_nothing_by_default() {
    // What a client sends when the proxy (Envoy, nginx, Caddy, Traefik, ingress-nginx) passes
    // its `Forwarded` on, beside the `X-Forwarded-*` the proxy set.
    let proxy = "X-Forwarded-For: 198.51.100.9\r\nX-Forwarded-Proto: https\r\n";
    let spoof = "Forwarded: for=192.0.2.66;proto=http;host=members.example.org\r\n";
    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.0/8"]);
    let (_server, address) = start(listener).await;
    let honest = send(address, &with_headers("npm.example.org", "/x", proxy)).await;
    assert!(
        honest.body.contains("base_url: https://npm.example.org\n"),
        "{honest:?}"
    );
    let spoofed = send(
        address,
        &with_headers("npm.example.org", "/x", &format!("{spoof}{proxy}")),
    )
    .await;
    assert_eq!(spoofed.status, honest.status, "{spoofed:?}");
    assert_eq!(spoofed.body, honest.body);
    // The members cache admits 192.0.2.0/24: the client's claim to be in it is not believed.
    let reply = send(
        address,
        &with_headers("members.example.org", "/x", &format!("{spoof}{proxy}")),
    )
    .await;
    assert_eq!(reply.status, 403, "{reply:?}");
}

#[tokio::test]
async fn a_listener_reading_forwarded_ignores_x_forwarded() {
    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.0/8"]);
    listener.forwarded_headers = crate::settings::ForwardedHeaders::Forwarded;
    let (_server, address) = start(listener).await;
    let claims = "X-Forwarded-For: 192.0.2.9\r\nX-Forwarded-Proto: https\r\nX-Forwarded-Host: npm.example.org\r\n";
    let reply = send(address, &with_headers("members.example.org", "/x", claims)).await;
    assert_eq!(reply.status, 403, "{reply:?}");
    let reply = send(address, &with_headers("internal", "/x", claims)).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    let reply = send(address, &with_headers("npm.example.org", "/x", claims)).await;
    assert!(
        reply.body.contains("base_url: http://npm.example.org\n"),
        "{reply:?}"
    );
    // Its own family is believed.
    let forwarded = "Forwarded: for=192.0.2.9;proto=https;host=npm.example.org\r\nX-Forwarded-For: 203.0.113.1\r\n";
    let reply = send(address, &with_headers("internal", "/x", forwarded)).await;
    assert!(
        reply.body.contains("base_url: https://npm.example.org\n"),
        "{reply:?}"
    );
    let reply = send(
        address,
        &with_headers(
            "members.example.org",
            "/x",
            "Forwarded: for=192.0.2.9\r\nX-Forwarded-For: 203.0.113.1\r\n",
        ),
    )
    .await;
    assert_eq!(reply.status, 501, "{reply:?}");
}

#[tokio::test]
async fn forwarded_headers_are_trusted_only_from_trusted_proxies() {
    let claims = "X-Forwarded-For: 192.0.2.9\r\nX-Forwarded-Proto: https\r\nX-Forwarded-Host: npm.example.org\r\n";

    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.0/8"]);
    let (_server, address) = start(listener).await;
    let reply = send(address, &with_headers("internal", "/x", claims)).await;
    assert!(reply.body.contains("cache: npm\n"), "{reply:?}");
    assert!(
        reply.body.contains("base_url: https://npm.example.org\n"),
        "{reply:?}"
    );
    // Behind the proxy, the members cache admits the forwarded client.
    let reply = send(address, &with_headers("members.example.org", "/x", claims)).await;
    assert_eq!(reply.status, 501, "{reply:?}");

    let (_server, address) = start(Listener::new(local())).await;
    let reply = send(address, &with_headers("internal", "/x", claims)).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    let reply = send(address, &with_headers("npm.example.org", "/x", claims)).await;
    assert!(
        reply.body.contains("base_url: http://npm.example.org\n"),
        "{reply:?}"
    );
    let reply = send(address, &with_headers("members.example.org", "/x", claims)).await;
    assert_eq!(reply.status, 403, "{reply:?}");
}
