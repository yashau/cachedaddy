//! Routing: a request reaches the cache its host (or HTTP/2 authority) and longest path
//! prefix name, and anything else is a 400, 404 or 405.

use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;

use super::{get, local, prefixes, send, start, with_headers};
use crate::settings::Listener;

#[tokio::test]
async fn routes_by_host_and_alias() {
    let (_server, address) = start(Listener::new(local())).await;
    let reply = send(address, &get("npm.example.org", "/lodash")).await;
    assert_eq!(reply.status, 501, "{reply:?}");
    assert!(reply.body.contains("cache: npm\n"), "{reply:?}");
    assert!(reply.body.contains("path: /lodash\n"), "{reply:?}");
    assert!(reply.body.contains("key: /lodash\n"), "{reply:?}");
    assert!(
        reply.body.contains("base_url: http://npm.example.org\n"),
        "{reply:?}"
    );

    let reply = send(address, &get("NPM-old.example.org:8080", "/lodash")).await;
    assert!(reply.body.contains("cache: npm\n"), "{reply:?}");
    assert!(
        reply
            .body
            .contains("base_url: http://npm-old.example.org:8080\n"),
        "{reply:?}"
    );
}

#[tokio::test]
async fn spellings_of_one_host_are_one_base_url() {
    let (_server, address) = start(Listener::new(local())).await;
    // The five spellings the Envoy run sent (case, port, trailing dot), and two more.
    for host in [
        "npm.example.org",
        "NPM.EXAMPLE.ORG",
        "npm.example.org:80",
        "npm.example.org.",
        "Npm.Example.Org.:80",
        "npm.example.org:",
        "npm.example.org:0080",
    ] {
        let reply = send(address, &get(host, "/lodash")).await;
        assert!(reply.body.contains("cache: npm\n"), "{host}: {reply:?}");
        assert!(
            reply.body.contains("base_url: http://npm.example.org\n"),
            "{host}: {reply:?}"
        );
    }
    // Another port is another endpoint; so is 443 over plain HTTP.
    for (host, base) in [
        ("NPM.example.org.:8080", "http://npm.example.org:8080"),
        ("npm.example.org:443", "http://npm.example.org:443"),
    ] {
        let reply = send(address, &get(host, "/lodash")).await;
        assert!(
            reply.body.contains(&format!("base_url: {base}\n")),
            "{host}: {reply:?}"
        );
    }
    // Behind a trusted proxy, the default port is the forwarded scheme's.
    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.0/8"]);
    let (_server, address) = start(listener).await;
    for (headers, base) in [
        (
            "X-Forwarded-Proto: https\r\nX-Forwarded-Host: NPM.example.org.:443\r\n",
            "https://npm.example.org",
        ),
        (
            "X-Forwarded-Proto: https\r\nX-Forwarded-Host: npm.example.org:80\r\n",
            "https://npm.example.org:80",
        ),
    ] {
        let reply = send(address, &with_headers("internal", "/lodash", headers)).await;
        assert!(
            reply.body.contains(&format!("base_url: {base}\n")),
            "{headers}: {reply:?}"
        );
    }
    let reply = send(
        address,
        &with_headers(
            "npm.example.org:443",
            "/lodash",
            "X-Forwarded-Proto: https\r\n",
        ),
    )
    .await;
    assert!(
        reply.body.contains("base_url: https://npm.example.org\n"),
        "{reply:?}"
    );
}

#[tokio::test]
async fn a_host_that_is_not_a_host_and_port_is_400() {
    let (_server, address) = start(Listener::new(local())).await;
    for host in ["npm.example.org:99999", "npm.example.org:http", "[::1"] {
        let reply = send(address, &get(host, "/lodash")).await;
        assert_eq!(reply.status, 400, "{host}: {reply:?}");
    }
}

#[tokio::test]
async fn routes_by_the_longest_path_prefix() {
    let (_server, address) = start(Listener::new(local())).await;
    for (path, cache, rest, base) in [
        ("/pypi/simple/x/", "pypi", "/simple/x/", "/pypi"),
        ("/pypi", "pypi", "/", "/pypi"),
        (
            "/pypi/torch/whl/cu121",
            "torch",
            "/whl/cu121",
            "/pypi/torch",
        ),
        ("/pypix", "root", "/pypix", ""),
        ("/other", "root", "/other", ""),
    ] {
        let reply = send(address, &get("cache.example.org", path)).await;
        assert!(
            reply.body.contains(&format!("cache: {cache}\n")),
            "{path}: {reply:?}"
        );
        assert!(
            reply.body.contains(&format!("path: {rest}\n")),
            "{path}: {reply:?}"
        );
        assert!(
            reply
                .body
                .contains(&format!("base_url: http://cache.example.org{base}\n")),
            "{path}: {reply:?}"
        );
    }
}

#[tokio::test]
async fn http2_routes_by_authority() {
    let (_server, address) = start(Listener::new(local())).await;
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(connection);
    let request = http::Request::get("http://cache.example.org/pypi/simple/")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), 501);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("cache: pypi\n"), "{body}");
    assert!(body.contains("path: /simple/\n"), "{body}");
}

#[tokio::test]
async fn unknown_hosts_and_paths_are_404_and_other_methods_405() {
    let (_server, address) = start(Listener::new(local())).await;
    let reply = send(address, &get("unknown.example.org", "/x")).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    assert_eq!(
        reply.body,
        "not found: no cache answers at unknown.example.org/x\n"
    );

    let reply = send(address, &get("npm.example.org", "/missing")).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    let reply = send(address, &get("npm.example.org", "/bad")).await;
    assert_eq!(reply.status, 400, "{reply:?}");
    assert!(reply.body.contains("no such thing"), "{reply:?}");

    for method in ["DELETE", "PATCH", "OPTIONS", "BREW"] {
        let raw = format!(
            "{method} /lodash HTTP/1.1\r\nHost: npm.example.org\r\nConnection: close\r\n\r\n"
        );
        let reply = send(address, raw.as_bytes()).await;
        assert_eq!(reply.status, 405, "{method}: {reply:?}");
        assert!(
            reply.head.contains("allow: get, head, post, put"),
            "{reply:?}"
        );
    }

    let reply = send(address, b"GET / HTTP/1.0\r\n\r\n").await;
    assert_eq!(reply.status, 400, "{reply:?}");
}
