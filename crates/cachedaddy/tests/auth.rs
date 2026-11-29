//! Client authentication end to end, in process, through the binary's own path: a `[[auth]]`
//! scheme of type `static` built from the configuration, an `http` cache naming it, against a
//! fake upstream on 127.0.0.1 that records every request's fields. No other network.
#![cfg(all(
    feature = "auth-static",
    feature = "proto-http",
    feature = "blob-fs",
    feature = "meta-redb"
))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use cachedaddy::config;
use cachedaddy::registry::Registry;
use cachedaddy_core::{
    Fetcher, InProcessCoordinator, Inherited, Metrics, Options, Server, connection_memory,
};
use http::HeaderMap;
use http_body_util::{BodyExt as _, Empty, Full};
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};

const TOKEN: &str = "ci-token-0123456789abcdef";

/// Every request the upstream saw: its path and its fields.
type Seen = Arc<Mutex<Vec<(String, HeaderMap)>>>;

async fn start_upstream() -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Seen::default();
    let shared = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = Arc::clone(&shared);
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request: http::Request<_>| {
                    let seen = Arc::clone(&seen);
                    async move {
                        seen.lock()
                            .unwrap()
                            .push((request.uri().path().to_owned(), request.headers().clone()));
                        Ok::<_, Infallible>(http::Response::new(Full::new(Bytes::from_static(
                            b"file",
                        ))))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (address, seen)
}

struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

async fn send(address: SocketAddr, host: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut request = http::Request::builder().uri(path).header("host", host);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = sender
        .send_request(request.body(Empty::<Bytes>::new()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

fn basic(user: &str, password: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = format!("{user}:{password}").into_bytes();
    let mut text = String::from("Basic ");
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                text.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                text.push('=');
            }
        }
    }
    text
}

#[tokio::test]
async fn a_cache_with_auth_admits_its_principals_and_nothing_reaches_upstream() {
    let (upstream, seen) = start_upstream().await;
    let scratch = tempfile::tempdir().unwrap();
    let hash = cachedaddy_auth_static::hash_password("alice's password").unwrap();
    let text = format!(
        r#"
        [admin]
        address = "127.0.0.1:0"

        [[listener]]
        address = "127.0.0.1:0"

        [[auth]]
        name = "staff"
        type = "static"
        principals = [
            {{ name = "ci", token = "{TOKEN}" }},
            {{ name = "alice", password_hash = "{hash}" }},
        ]

        [[cache]]
        name = "private"
        type = "http"
        hosts = ["private.test"]
        upstream = "http://{upstream}"
        paths = ["/**"]
        auth = ["staff"]
        # The cache's own upstream credential, which the upstream sees instead.
        fetch = {{ headers = {{ authorization = "Bearer upstream-secret" }} }}

        [[cache]]
        name = "open"
        type = "http"
        hosts = ["open.test"]
        upstream = "http://{upstream}"
        paths = ["/**"]

        [blob]
        type = "fs"
        path = "{blobs}"

        [metadata]
        type = "redb"
        path = "{metadata}"

        [spool]
        path = "{spool}"
        "#,
        blobs = scratch.path().join("blobs").display(),
        metadata = scratch.path().join("metadata.redb").display(),
        spool = scratch.path().join("spool").display(),
    );
    let loaded = config::parse(
        &text,
        Vec::<(OsString, OsString)>::new(),
        &Registry::compiled_in(),
    )
    .unwrap();
    let printed = config::render(&loaded.config).unwrap();
    assert!(
        !printed.contains(TOKEN) && !printed.contains("argon2"),
        "{printed}"
    );
    let instances = loaded.plugins.build().await.unwrap();
    let spec = cachedaddy::serve::spec_of(&loaded.config, &instances).unwrap();
    let metrics = Arc::new(Metrics::new().unwrap());
    let config = &loaded.config;
    let fetcher = Arc::new(
        Fetcher::new(
            Arc::clone(&instances.blob),
            Arc::clone(&instances.metadata),
            Arc::new(InProcessCoordinator::new()),
            &metrics,
            Options {
                spool: config.spool.path.clone(),
                memory: config.limits.memory.0,
                set_aside: connection_memory(&config.listener),
                touch_interval: config.touches.interval.0,
                upstream_roots: None,
            },
        )
        .unwrap(),
    );
    let server = Server::start(
        spec,
        Arc::clone(&fetcher) as _,
        metrics,
        Inherited::default(),
    )
    .await
    .unwrap();
    let address = server.addresses().await[0];

    let refused = send(address, "private.test", "/a.bin", &[]).await;
    assert_eq!(refused.status, 401);
    assert_eq!(
        refused.headers["www-authenticate"],
        "Basic realm=\"private\", charset=\"UTF-8\""
    );
    let wrong = basic("alice", "guess");
    let refused = send(
        address,
        "private.test",
        "/a.bin",
        &[("authorization", &wrong)],
    )
    .await;
    assert_eq!(refused.status, 401);
    assert!(
        seen.lock().unwrap().is_empty(),
        "a refused request went upstream"
    );

    let bearer = format!("Bearer {TOKEN}");
    let alice = basic("alice", "alice's password");
    let pip_style = basic("__token__", TOKEN);
    for (path, credential) in [
        ("/a.bin", bearer.as_str()),
        ("/b.bin", alice.as_str()),
        ("/c.bin", pip_style.as_str()),
        // cargo's bare token.
        ("/d.bin", TOKEN),
    ] {
        let reply = send(
            address,
            "private.test",
            path,
            &[("authorization", credential), ("cookie", "session=client")],
        )
        .await;
        assert_eq!(
            (reply.status, reply.body.as_slice()),
            (200, &b"file"[..]),
            "{path}"
        );
    }
    // Served from storage: the credential is checked again, the upstream not asked.
    let hit = send(
        address,
        "private.test",
        "/a.bin",
        &[("authorization", &alice)],
    )
    .await;
    assert_eq!(hit.status, 200);
    let refused = send(address, "private.test", "/a.bin", &[]).await;
    assert_eq!(refused.status, 401);

    // R22: the upstream saw the cache's credential, never a client's, and no cookie.
    let open = send(
        address,
        "open.test",
        "/e.bin",
        &[("authorization", &bearer)],
    )
    .await;
    assert_eq!(open.status, 200);
    let seen = seen.lock().unwrap().clone();
    let paths: Vec<&str> = seen.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, ["/a.bin", "/b.bin", "/c.bin", "/d.bin", "/e.bin"]);
    for (path, headers) in &seen {
        let authorization: Vec<_> = headers.get_all("authorization").iter().collect();
        if path == "/e.bin" {
            assert_eq!(authorization.len(), 0, "{path}: {headers:?}");
        } else {
            assert_eq!(
                authorization,
                ["Bearer upstream-secret"],
                "{path}: {headers:?}"
            );
        }
        assert!(headers.get("cookie").is_none(), "{path}: {headers:?}");
    }

    server.shutdown(std::time::Duration::from_secs(1)).await;
    fetcher.shutdown().await;
}
