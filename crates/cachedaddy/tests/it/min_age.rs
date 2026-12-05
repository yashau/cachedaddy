//! A minimum release age end to end, in process, through the binary's own path, for each
//! ecosystem that has one: the configuration loaded with the compiled-in registry (a 3-day
//! `[min_age]`), every plugin built, the fetcher and the server; against a fake upstream on
//! 127.0.0.1 that serves each ecosystem's documents with one version 30 days old and one an hour
//! old. No other network.
#![cfg(all(
    feature = "proto-npm",
    feature = "proto-pypi",
    feature = "proto-crates",
    feature = "proto-go",
    feature = "proto-composer",
    feature = "proto-rubygems",
    feature = "blob-fs",
    feature = "meta-redb"
))]

use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy::config::{self, Instances};
use cachedaddy::registry::Registry;
use cachedaddy_core::{
    Fetcher, Handler as _, InProcessCoordinator, Inherited, Metrics, Options, Server,
    connection_memory,
};
use http::{HeaderMap, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};

const DAY: u64 = 86_400;

// ---------------------------------------------------------------------------------------------
// The fake upstream.

/// An RFC 3339 time `ago` seconds before now, whole seconds.
fn rfc3339_ago(ago: u64) -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let at = now - ago;
    let (days, seconds) = (at / DAY, at % DAY);
    let mut year = 1970;
    let mut left = days;
    let leap = |y: u64| y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    loop {
        let length = if leap(year) { 366 } else { 365 };
        if left < length {
            break;
        }
        left -= length;
        year += 1;
    }
    let months = [
        31,
        if leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 0;
    while left >= months[month] {
        left -= months[month];
        month += 1;
    }
    format!(
        "{year:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        month + 1,
        left + 1,
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

#[derive(Debug, Default)]
struct Upstream {
    address: Mutex<Option<SocketAddr>>,
    seen: Mutex<Vec<String>>,
}

impl Upstream {
    fn count(&self, target: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| *seen == target)
            .count()
    }
}

fn reply(status: u16, content_type: &str, body: impl Into<Bytes>) -> http::Response<Full<Bytes>> {
    let mut response = http::Response::new(Full::new(body.into()));
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_str(content_type).unwrap(),
    );
    response
}

fn answer(state: &Upstream, request: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let json_page = request.headers().get("accept").is_some_and(|v| {
        v.to_str()
            .unwrap()
            .starts_with("application/vnd.pypi.simple.v1+json")
    });
    state.seen.lock().unwrap().push(target.clone());
    let up = state.address.lock().unwrap().unwrap();
    let (old, new) = (rfc3339_ago(30 * DAY), rfc3339_ago(3600));
    match target.as_str() {
        // npm: a full packument whose `latest` is the new version.
        "/npm/demo" => reply(
            200,
            "application/json",
            format!(
                r#"{{"name":"demo","dist-tags":{{"latest":"1.1.0","beta":"1.1.0"}},"versions":{{"1.0.0":{{"name":"demo","version":"1.0.0","dist":{{"tarball":"http://{up}/npm/demo/-/demo-1.0.0.tgz"}}}},"1.1.0":{{"name":"demo","version":"1.1.0","dist":{{"tarball":"http://{up}/npm/demo/-/demo-1.1.0.tgz"}},"scripts":{{"install":"x"}}}}}},"time":{{"modified":"{new}","1.0.0":"{old}","1.1.0":"{new}"}},"readme":"r"}}"#
            ),
        ),
        "/npm/demo/-/demo-1.0.0.tgz" => reply(200, "application/octet-stream", "old tarball"),
        "/npm/demo/-/demo-1.1.0.tgz" => reply(200, "application/octet-stream", "new tarball"),
        // PyPI: a project page, JSON with upload times or HTML without.
        "/pypi/simple/demo/" if json_page => reply(
            200,
            "application/vnd.pypi.simple.v1+json",
            format!(
                r#"{{"meta":{{"api-version":"1.1"}},"name":"demo","files":[{{"filename":"demo-1.0.tar.gz","url":"http://{up}/pypi/files/demo-1.0.tar.gz","hashes":{{}},"upload-time":"{old}"}},{{"filename":"demo-1.1.tar.gz","url":"http://{up}/pypi/files/demo-1.1.tar.gz","hashes":{{}},"upload-time":"{new}"}}],"versions":["1.0","1.1"]}}"#
            ),
        ),
        "/pypi/simple/demo/" => reply(
            200,
            "text/html",
            format!(
                "<html><body>\n<a href=\"http://{up}/pypi/files/demo-1.0.tar.gz\">demo-1.0.tar.gz</a><br />\n<a href=\"http://{up}/pypi/files/demo-1.1.tar.gz\">demo-1.1.tar.gz</a><br />\n</body></html>"
            ),
        ),
        "/pypi/files/demo-1.0.tar.gz" => reply(200, "application/octet-stream", "old sdist"),
        "/pypi/files/demo-1.1.tar.gz" => reply(200, "application/octet-stream", "new sdist"),
        // crates: an index file with a `pubtime` per line.
        "/index/de/mo/demo" => reply(
            200,
            "text/plain",
            format!(
                "{{\"name\":\"demo\",\"vers\":\"1.0.0\",\"deps\":[],\"cksum\":\"aa\",\"features\":{{}},\"yanked\":false,\"pubtime\":\"{old}\"}}\n{{\"name\":\"demo\",\"vers\":\"1.1.0\",\"deps\":[],\"cksum\":\"bb\",\"features\":{{}},\"yanked\":false,\"pubtime\":\"{new}\"}}\n"
            ),
        ),
        "/dl/demo/1.0.0/download" => reply(200, "application/gzip", "old crate"),
        "/dl/demo/1.1.0/download" => reply(200, "application/gzip", "new crate"),
        // Go: a version list, each version's `.info`, `@latest`, zips.
        "/go/example.com/m/@v/list" => reply(200, "text/plain", "v1.0.0\nv1.1.0\n"),
        "/go/example.com/m/@v/v1.0.0.info" => reply(
            200,
            "application/json",
            format!(r#"{{"Version":"v1.0.0","Time":"{old}"}}"#),
        ),
        "/go/example.com/m/@v/v1.1.0.info" | "/go/example.com/m/@latest" => reply(
            200,
            "application/json",
            format!(r#"{{"Version":"v1.1.0","Time":"{new}"}}"#),
        ),
        "/go/example.com/m/@v/v1.0.0.zip" => reply(200, "application/zip", "old zip"),
        "/go/example.com/m/@v/v1.1.0.zip" => reply(200, "application/zip", "new zip"),
        // Composer: minified metadata, newest version first.
        "/composer/p2/acme/demo.json" => reply(
            200,
            "application/json",
            format!(
                r#"{{"minified":"composer/2.0","packages":{{"acme/demo":[{{"name":"acme/demo","version":"1.1.0","version_normalized":"1.1.0.0","time":"{new}","dist":{{"type":"zip","url":"https://api.github.com/repos/acme/demo/zipball/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","reference":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}}},{{"version":"1.0.0","version_normalized":"1.0.0.0","time":"{old}","dist":{{"type":"zip","url":"https://api.github.com/repos/acme/demo/zipball/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","reference":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}}]}}}}"#
            ),
        ),
        // RubyGems: an info file with a `created_at` per line, and the gems it names.
        "/rubygems/info/demo" => rubygems_info(&old, &new),
        "/rubygems/gems/demo-1.0.0.gem" => reply(200, "application/octet-stream", "old gem"),
        "/rubygems/gems/demo-1.1.0.gem" => reply(200, "application/octet-stream", "new gem"),
        "/rubygems/gems/demo-1.1.0-java.gem" => {
            reply(200, "application/octet-stream", "new java gem")
        }
        _ => reply(404, "text/plain", "not found"),
    }
}

/// Lowercase hex.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

/// A gem's info file as RubyGems.org serves it: one version released `old`, and one with a
/// platform's build released `new`; its `ETag` and digest fields are upstream's.
fn rubygems_info(old: &str, new: &str) -> http::Response<Full<Bytes>> {
    use sha2::Digest as _;
    let checksum = |gem: &[u8]| hex(&sha2::Sha256::digest(gem));
    let body = format!(
        "---\n1.0.0 |checksum:{},created_at:{old}\n1.1.0 |checksum:{},created_at:{new}\n1.1.0-java |checksum:{},created_at:{new}\n",
        checksum(b"old gem"),
        checksum(b"new gem"),
        checksum(b"new java gem"),
    );
    let mut response = reply(200, "text/plain; charset=utf-8", body);
    for (name, value) in [
        ("etag", "\"upstream-md5\""),
        ("repr-digest", "sha-256=\"upstream\""),
        ("digest", "sha-256=\"upstream\""),
    ] {
        response
            .headers_mut()
            .insert(name, http::HeaderValue::from_static(value));
    }
    response
}

async fn start_upstream() -> (SocketAddr, Arc<Upstream>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Arc::new(Upstream::default());
    *state.address.lock().unwrap() = Some(address);
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = Arc::clone(&shared);
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let state = Arc::clone(&state);
                    async move { Ok::<_, Infallible>(answer(&state, &request)) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (address, state)
}

// ---------------------------------------------------------------------------------------------
// The cache.

struct Cache {
    upstream: Arc<Upstream>,
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    _instances: Instances,
    _scratch: tempfile::TempDir,
}

struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.text()))
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }
}

/// A cache of each ecosystem with a minimum release age, on the fake upstream at `up`.
fn caches(up: SocketAddr) -> String {
    format!(
        r#"
        [[cache]]
        name = "npm"
        type = "npm"
        hosts = ["npm.test"]
        upstream = "http://{up}/npm"

        [[cache]]
        name = "pypi"
        type = "pypi"
        hosts = ["pypi.test"]
        upstream = "http://{up}/pypi/simple"
        legacy_files = ["project", "flat"]

        [[cache]]
        name = "crates"
        type = "crates"
        hosts = ["crates.test"]
        index = "http://{up}/index"
        download = "http://{up}/dl"

        [[cache]]
        name = "go"
        type = "go"
        hosts = ["go.test"]
        upstream = "http://{up}/go"
        sumdb = {{}}

        [[cache]]
        name = "composer"
        type = "composer"
        hosts = ["composer.test"]
        upstream = "http://{up}/composer"

        [[cache]]
        name = "rubygems"
        type = "rubygems"
        hosts = ["rubygems.test"]
        upstream = "http://{up}/rubygems"
        "#
    )
}

impl Cache {
    async fn start(mode: &str) -> Self {
        let (up, upstream) = start_upstream().await;
        let scratch = tempfile::tempdir().unwrap();
        let text = format!(
            r#"
            [admin]
            address = "127.0.0.1:0"

            [limits]
            memory = "64MiB"

            [min_age]
            age = "3d"
            mode = "{mode}"

            [[listener]]
            address = "127.0.0.1:0"
            max_connections = 64

            {caches}

            [blob]
            type = "fs"
            path = "{blobs}"

            [metadata]
            type = "redb"
            path = "{metadata}"
            cache_size = "1MiB"

            [spool]
            path = "{spool}"
            "#,
            blobs = scratch.path().join("blobs").display(),
            metadata = scratch.path().join("metadata.redb").display(),
            spool = scratch.path().join("spool").display(),
            caches = caches(up),
        );
        let loaded = config::parse(
            &text,
            Vec::<(OsString, OsString)>::new(),
            &Registry::compiled_in(),
        )
        .unwrap();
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
        .unwrap();
        let address = server.addresses().await[0];
        Self {
            upstream,
            address,
            server: Some(server),
            fetcher,
            _instances: instances,
            _scratch: scratch,
        }
    }

    async fn get(&self, host: &str, target: &str, headers: &[(&str, &str)]) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder().uri(target).header("host", host);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = sender
            .send_request(request.body(Full::new(Bytes::new())).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let body = body.collect().await.unwrap().to_bytes().to_vec();
        self.fetcher.idle().await;
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body,
        }
    }

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        self.fetcher.shutdown().await;
    }
}

fn keys(value: &serde_json::Value) -> Vec<String> {
    value.as_object().unwrap().keys().cloned().collect()
}

// ---------------------------------------------------------------------------------------------
// The tests.

#[tokio::test]
async fn npm_serves_every_shape_from_the_full_packument_without_the_new_version() {
    let cache = Cache::start("enforce").await;
    let corgi = "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*";
    let abbreviated = cache.get("npm.test", "/demo", &[("accept", corgi)]).await;
    assert_eq!(abbreviated.status, 200, "{}", abbreviated.text());
    assert_eq!(
        abbreviated.header("content-type"),
        "application/vnd.npm.install-v1+json"
    );
    let document = abbreviated.json();
    assert_eq!(keys(&document["versions"]), ["1.0.0"]);
    assert_eq!(
        document["dist-tags"],
        serde_json::json!({ "latest": "1.0.0" })
    );
    assert_eq!(document.get("readme"), None);
    assert_eq!(
        document["versions"]["1.0.0"]["dist"]["tarball"],
        "http://npm.test/demo/-/demo-1.0.0.tgz"
    );
    let full = cache.get("npm.test", "/demo", &[]).await.json();
    assert_eq!(keys(&full["versions"]), ["1.0.0"]);
    assert_eq!(full["readme"], "r");
    assert!(full["time"].get("1.1.0").is_none());
    // One full packument upstream for both, and no abbreviated one.
    assert_eq!(cache.upstream.count("/npm/demo"), 1);
    let version = cache.get("npm.test", "/demo/latest", &[]).await.json();
    assert_eq!(version["version"], "1.0.0");
    assert_eq!(cache.get("npm.test", "/demo/1.1.0", &[]).await.status, 404);
    let tags = cache
        .get("npm.test", "/-/package/demo/dist-tags", &[])
        .await
        .json();
    assert_eq!(tags, serde_json::json!({ "latest": "1.0.0" }));
    // Tarballs: the old one served, the new one refused without asking upstream.
    let old = cache.get("npm.test", "/demo/-/demo-1.0.0.tgz", &[]).await;
    assert_eq!(old.text(), "old tarball");
    let new = cache.get("npm.test", "/demo/-/demo-1.1.0.tgz", &[]).await;
    assert_eq!(new.status, 404);
    assert!(new.text().contains("min_age"), "{}", new.text());
    assert_eq!(cache.upstream.count("/npm/demo/-/demo-1.1.0.tgz"), 0);
    cache.stop().await;
}

#[tokio::test]
async fn pypi_leaves_new_files_out_of_both_serialisations_and_refuses_them() {
    let cache = Cache::start("enforce").await;
    let html = cache.get("pypi.test", "/simple/demo/", &[]).await;
    assert_eq!(html.status, 200, "{}", html.text());
    assert!(html.text().contains("demo-1.0.tar.gz"), "{}", html.text());
    assert!(!html.text().contains("demo-1.1.tar.gz"), "{}", html.text());
    let json = cache
        .get(
            "pypi.test",
            "/simple/demo/",
            &[("accept", "application/vnd.pypi.simple.v1+json")],
        )
        .await
        .json();
    assert_eq!(json["files"].as_array().unwrap().len(), 1);
    // The JSON page upstream once: it dated the HTML page and is the JSON one.
    assert_eq!(cache.upstream.count("/pypi/simple/demo/"), 2);
    let file = |name: &str| {
        format!(
            "/files/http/{}/-/-/pypi/files/{name}",
            cache.upstream.address.lock().unwrap().unwrap()
        )
    };
    assert_eq!(
        cache
            .get("pypi.test", &file("demo-1.0.tar.gz"), &[])
            .await
            .text(),
        "old sdist"
    );
    assert_eq!(
        cache
            .get("pypi.test", &file("demo-1.1.tar.gz"), &[])
            .await
            .status,
        404
    );
    assert_eq!(cache.upstream.count("/pypi/files/demo-1.1.tar.gz"), 0);
    cache.stop().await;
}

#[tokio::test]
async fn pypi_refuses_new_files_at_old_proxy_urls_too() {
    let cache = Cache::start("enforce").await;
    for target in ["/simple/demo/demo-1.0.tar.gz", "/simple/demo-1.0.tar.gz"] {
        let reply = cache.get("pypi.test", target, &[]).await;
        assert_eq!(
            (reply.status, reply.text().as_str()),
            (200, "old sdist"),
            "{target}"
        );
    }
    for target in ["/simple/demo/demo-1.1.tar.gz", "/simple/demo-1.1.tar.gz"] {
        let reply = cache.get("pypi.test", target, &[]).await;
        assert_eq!(reply.status, 404, "{target}: {}", reply.text());
        assert!(
            reply.text().contains("min_age"),
            "{target}: {}",
            reply.text()
        );
    }
    assert_eq!(cache.upstream.count("/pypi/files/demo-1.1.tar.gz"), 0);
    cache.stop().await;
}

#[tokio::test]
async fn crates_leaves_new_lines_out_of_the_index_and_refuses_the_crate() {
    let cache = Cache::start("enforce").await;
    let index = cache.get("crates.test", "/index/de/mo/demo", &[]).await;
    assert_eq!(index.status, 200, "{}", index.text());
    assert!(index.text().contains("\"1.0.0\""));
    assert!(!index.text().contains("\"1.1.0\""));
    assert_eq!(
        cache
            .get("crates.test", "/crates/demo/1.0.0/download", &[])
            .await
            .text(),
        "old crate"
    );
    assert_eq!(
        cache
            .get("crates.test", "/crates/demo/1.1.0/download", &[])
            .await
            .status,
        404
    );
    assert_eq!(cache.upstream.count("/dl/demo/1.1.0/download"), 0);
    cache.stop().await;
}

#[tokio::test]
async fn go_lists_and_retargets_without_the_new_version_and_refuses_it_with_403() {
    let cache = Cache::start("enforce").await;
    let list = cache.get("go.test", "/example.com/m/@v/list", &[]).await;
    assert_eq!(list.status, 200, "{}", list.text());
    assert_eq!(list.text(), "v1.0.0\n");
    let latest = cache
        .get("go.test", "/example.com/m/@latest", &[])
        .await
        .json();
    assert_eq!(latest["Version"], "v1.0.0");
    assert_eq!(
        cache
            .get("go.test", "/example.com/m/@v/v1.0.0.zip", &[])
            .await
            .text(),
        "old zip"
    );
    let refused = cache
        .get("go.test", "/example.com/m/@v/v1.1.0.zip", &[])
        .await;
    assert_eq!(refused.status, 403);
    assert_eq!(
        cache
            .get("go.test", "/example.com/m/@v/v1.1.0.info", &[])
            .await
            .status,
        403
    );
    assert_eq!(cache.upstream.count("/go/example.com/m/@v/v1.1.0.zip"), 0);
    // A pseudo-version of an hour ago is judged by its own name, without asking anything.
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let stamp: String = rfc3339_ago(3600)
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    let pseudo = format!("/example.com/m/@v/v0.0.0-{stamp}-abcdefabcdef.zip");
    assert_eq!(
        cache.get("go.test", &pseudo, &[]).await.status,
        403,
        "{now}"
    );
    cache.stop().await;
}

#[tokio::test]
async fn composer_leaves_the_new_version_out_of_the_metadata_and_refuses_its_mirror() {
    let cache = Cache::start("enforce").await;
    let metadata = cache.get("composer.test", "/p2/acme/demo.json", &[]).await;
    assert_eq!(metadata.status, 200, "{}", metadata.text());
    let versions = metadata.json()["packages"]["acme/demo"].clone();
    assert_eq!(versions.as_array().unwrap().len(), 1);
    assert_eq!(versions[0]["version"], "1.0.0");
    assert_eq!(versions[0]["name"], "acme/demo");
    let refused = cache
        .get(
            "composer.test",
            "/dists/acme/demo/1.1.0.0/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.zip",
            &[],
        )
        .await;
    assert_eq!(refused.status, 404);
    assert!(refused.text().contains("min_age"), "{}", refused.text());
    // A client's `If-Modified-Since` with the filtered file's date gets 304.
    let since = metadata.header("last-modified").to_owned();
    let again = cache
        .get(
            "composer.test",
            "/p2/acme/demo.json",
            &[("if-modified-since", &since)],
        )
        .await;
    assert_eq!(again.status, 304);
    cache.stop().await;
}

#[tokio::test]
async fn rubygems_leaves_new_lines_out_of_the_info_file_with_its_own_validators() {
    use base64::Engine as _;
    use md5::Digest as _;
    let cache = Cache::start("enforce").await;
    let info = cache.get("rubygems.test", "/info/demo", &[]).await;
    assert_eq!(info.status, 200, "{}", info.text());
    let text = info.text();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0], "---");
    assert!(lines[1].starts_with("1.0.0 |checksum:"), "{lines:?}");
    // Bundler 2.4 checks an info file against its ETag as its MD5, and Bundler 2.5 and later
    // against its Repr-Digest: both are the file served, not upstream's.
    let etag = format!("\"{}\"", hex(&md5::Md5::digest(&info.body)));
    assert_eq!(info.header("etag"), etag);
    let sha256 = sha2::Sha256::digest(&info.body);
    assert_eq!(
        info.header("repr-digest"),
        format!(
            "sha-256=:{}:",
            base64::engine::general_purpose::STANDARD.encode(sha256)
        )
    );
    assert_eq!(info.header("digest"), "");
    // Bundler 2.4's next run asks with its copy's MD5.
    let again = cache
        .get("rubygems.test", "/info/demo", &[("if-none-match", &etag)])
        .await;
    assert_eq!(again.status, 304);
    assert_eq!(
        cache
            .get("rubygems.test", "/gems/demo-1.0.0.gem", &[])
            .await
            .text(),
        "old gem"
    );
    for path in ["/gems/demo-1.1.0.gem", "/gems/demo-1.1.0-java.gem"] {
        assert_eq!(
            cache.get("rubygems.test", path, &[]).await.status,
            404,
            "{path}"
        );
    }
    assert_eq!(cache.upstream.count("/rubygems/gems/demo-1.1.0.gem"), 0);
    cache.stop().await;
}

#[tokio::test]
async fn report_mode_serves_everything() {
    let cache = Cache::start("report").await;
    let index = cache.get("crates.test", "/index/de/mo/demo", &[]).await;
    assert!(index.text().contains("\"1.1.0\""));
    assert_eq!(
        cache
            .get("crates.test", "/crates/demo/1.1.0/download", &[])
            .await
            .text(),
        "new crate"
    );
    assert_eq!(
        cache
            .get("go.test", "/example.com/m/@v/list", &[])
            .await
            .text(),
        "v1.0.0\nv1.1.0\n"
    );
    cache.stop().await;
}
