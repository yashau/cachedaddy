//! The `actions` protocol end to end, in process, through the binary's own path: the
//! configuration loaded with the compiled-in registry (the `actions` protocol and the `github`
//! job-token validator with a pinned key set), every plugin built (fs and redb on a scratch
//! directory), the fetcher and the server. The requests are the ones `@actions/cache`'s v2
//! client and `BuildKit`'s go-actions-cache send: twirp calls with a runtime token, Azure Blob
//! uploads to the signed URL, downloads with `Range` or `x-ms-range`. Tokens are shaped like
//! GitHub's (decoded from a real run) and signed by a throwaway test key. No network.
#![cfg(all(
    feature = "proto-actions",
    feature = "auth-github",
    feature = "blob-fs",
    feature = "meta-redb"
))]

use std::ffi::OsString;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use bytes::Bytes;
use cachedaddy::config;
use cachedaddy::registry::Registry;
use cachedaddy_core::{
    Fetcher, InProcessCoordinator, Inherited, Metrics, Options, Server, connection_memory,
};
use http::HeaderMap;
use http_body_util::{BodyExt as _, Full};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpStream;

const KEY_PEM: &str = include_str!("../../cachedaddy-jwt/testdata/current.pem");
const OTHER_PEM: &str = include_str!("../../cachedaddy-jwt/testdata/rotated.pem");
const SERVICE: &str = "/twirp/github.actions.results.api.v1.CacheService/";
const HOST: &str = "actions.test";

fn key_pair(pem: &str) -> RsaKeyPair {
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    RsaKeyPair::from_pkcs8(&STANDARD.decode(body).unwrap()).unwrap()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A runtime token for repository `repository` with these `ac` scopes, valid for an hour.
fn token_with(pair: &RsaKeyPair, repository: &str, scopes: &[(&str, u8)], exp: u64) -> String {
    let ac: Vec<Value> = scopes
        .iter()
        .map(|(scope, permission)| json!({"Scope": scope, "Permission": permission}))
        .collect();
    let iat = now();
    let claims = json!({
        "ac": serde_json::to_string(&ac).unwrap(),
        "acsl": "10",
        "aud": "vso:00000000-0000-0000-0000-000000000000",
        "exp": exp,
        "iat": iat,
        "nbf": iat - 300,
        "iss": "https://token.actions.githubusercontent.com",
        "repository_id": repository,
        "repository_owner_id": "2152657",
        "runner_type": "self-hosted",
        "scp": "Actions.Results:a:b Actions.Runner:a:b",
    });
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(json!({"alg": "RS256", "kid": "k1", "typ": "JWT"}).to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let mut signature = vec![0; pair.public_modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .unwrap();
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
}

fn token(repository: &str, scopes: &[(&str, u8)]) -> String {
    token_with(&key_pair(KEY_PEM), repository, scopes, now() + 3600)
}

/// A push to main.
fn main_branch() -> String {
    token("42", &[("refs/heads/main", 3)])
}

/// A pull request: its merge ref writable, main readable.
fn pull_request() -> String {
    token("42", &[("refs/pull/7/merge", 3), ("refs/heads/main", 1)])
}

struct Cache {
    address: SocketAddr,
    server: Option<Server>,
    fetcher: Arc<Fetcher>,
    _scratch: tempfile::TempDir,
}

impl Cache {
    async fn start() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let public: aws_lc_rs::rsa::PublicKeyComponents<Vec<u8>> =
            key_pair(KEY_PEM).public_key().into();
        let jwks = json!({"keys": [{
            "kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256",
            "n": URL_SAFE_NO_PAD.encode(&public.n),
            "e": URL_SAFE_NO_PAD.encode(&public.e),
        }]});
        let jwks_file = scratch.path().join("jwks.json");
        std::fs::write(&jwks_file, jwks.to_string()).unwrap();
        let text = format!(
            r#"
            [admin]
            address = "127.0.0.1:0"

            [limits]
            memory = "64MiB"

            [[listener]]
            address = "127.0.0.1:0"
            max_connections = 64

            [[cache]]
            name = "actions"
            type = "actions"
            hosts = ["{HOST}"]
            max_request_body = "16MiB"
            signing_key = "0123456789abcdef0123456789abcdef"
            max_entry_size = "8MiB"

            [cache.job_token]
            type = "github"
            jwks_file = "{jwks}"
            repository_owner_ids = ["2152657"]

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
            jwks = jwks_file.display(),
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
        Self {
            address,
            server: Some(server),
            fetcher,
            _scratch: scratch,
        }
    }

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(1)).await;
        }
        self.fetcher.shutdown().await;
    }

    async fn send(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .method(method)
            .uri(target)
            .header("host", HOST);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = sender
            .send_request(request.body(Full::new(Bytes::from(body))).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body: body.collect().await.unwrap().to_bytes().to_vec(),
        }
    }

    /// A twirp call with `token`.
    async fn twirp(&self, token: &str, method: &str, body: &Value) -> Reply {
        let bearer = format!("Bearer {token}");
        self.send(
            "POST",
            &format!("{SERVICE}{method}"),
            &[
                ("authorization", &bearer),
                ("content-type", "application/json"),
            ],
            body.to_string().into_bytes(),
        )
        .await
    }

    /// Reserves `key`: the upload URL's path and query.
    async fn reserve(&self, token: &str, key: &str) -> String {
        let reply = self
            .twirp(
                token,
                "CreateCacheEntry",
                &json!({"key": key, "version": VERSION}),
            )
            .await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        let url = reply.json()["signed_upload_url"]
            .as_str()
            .unwrap()
            .to_owned();
        url.strip_prefix(&format!("http://{HOST}"))
            .unwrap()
            .to_owned()
    }

    async fn finalize(&self, token: &str, key: &str, size: usize) -> Reply {
        self.twirp(
            token,
            "FinalizeCacheEntryUpload",
            &json!({"key": key, "version": VERSION, "sizeBytes": size.to_string()}),
        )
        .await
    }

    /// Saves `data` under `key` in one Put Blob, as the toolkit does up to 128 MiB.
    async fn save(&self, token: &str, key: &str, data: &[u8]) {
        let upload = self.reserve(token, key).await;
        let put = self
            .send(
                "PUT",
                &upload,
                &[
                    ("x-ms-blob-type", "BlockBlob"),
                    ("x-ms-version", "2025-01-05"),
                ],
                data.to_vec(),
            )
            .await;
        assert_eq!(put.status, 201, "{}", put.text());
        assert_ne!(put.header("x-ms-request-id"), "");
        let finalized = self.finalize(token, key, data.len()).await;
        assert_eq!(finalized.status, 200, "{}", finalized.text());
        assert_eq!(finalized.json()["ok"], true);
    }

    /// The key matched and the download URL's path, or `None` for a miss.
    async fn lookup(&self, token: &str, key: &str, restore: &[&str]) -> Option<(String, String)> {
        let reply = self
            .twirp(
                token,
                "GetCacheEntryDownloadURL",
                &json!({"key": key, "restoreKeys": restore, "version": VERSION}),
            )
            .await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        let json = reply.json();
        if json["ok"] != true {
            return None;
        }
        let url = json["signed_download_url"].as_str().unwrap();
        Some((
            json["matched_key"].as_str().unwrap().to_owned(),
            url.strip_prefix(&format!("http://{HOST}"))
                .unwrap()
                .to_owned(),
        ))
    }
}

const VERSION: &str = "0b1e2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9";

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |v| v.to_str().unwrap_or(""))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

fn data(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add(u8::try_from(i % 253).unwrap()))
        .collect()
}

#[tokio::test]
async fn a_save_is_restored_by_key_and_by_restore_key_with_ranges() {
    let c = Cache::start().await;
    let token = main_branch();
    let archive = data(1, 300_000);
    c.save(&token, "node-cache-Linux-x64-npm-abc", &archive)
        .await;

    let (matched, url) = c
        .lookup(&token, "node-cache-Linux-x64-npm-abc", &[])
        .await
        .unwrap();
    assert_eq!(matched, "node-cache-Linux-x64-npm-abc");
    let whole = c.send("GET", &url, &[], Vec::new()).await;
    assert_eq!(whole.status, 200);
    assert_eq!(whole.header("content-length"), "300000");
    assert_eq!(whole.body, archive);
    // A restore key, by prefix.
    let (matched, _) = c
        .lookup(
            &token,
            "node-cache-Linux-x64-npm-def",
            &["node-cache-Linux-x64-npm-"],
        )
        .await
        .unwrap();
    assert_eq!(matched, "node-cache-Linux-x64-npm-abc");
    assert!(c.lookup(&token, "pip-", &[]).await.is_none(), "a miss");
    // BuildKit resumes with x-ms-range alone.
    let resumed = c
        .send("GET", &url, &[("x-ms-range", "bytes=100000-")], Vec::new())
        .await;
    assert_eq!(resumed.status, 206);
    assert_eq!(resumed.body, &archive[100_000..]);
    let ranged = c
        .send("GET", &url, &[("range", "bytes=0-9")], Vec::new())
        .await;
    assert_eq!(ranged.body, &archive[..10]);
    c.stop().await;
}

#[tokio::test]
async fn blocks_are_joined_in_the_listed_order() {
    let c = Arc::new(Cache::start().await);
    let token = main_branch();
    let upload = c.reserve(&token, "buildkit-blob-1-sha256:abc").await;
    let blocks: Vec<(String, Vec<u8>)> = (0..4u8)
        .map(|i| {
            (
                STANDARD.encode(format!("block-{i:04}")),
                data(10 + i, 70_000 + usize::from(i)),
            )
        })
        .collect();
    // Staged at once, out of order, block ids percent-encoded as the SDKs send them.
    let puts: Vec<_> = blocks
        .iter()
        .rev()
        .map(|(id, bytes)| {
            let target = format!("{upload}&comp=block&blockid={}", id.replace('=', "%3D"));
            let (c, bytes) = (Arc::clone(&c), bytes.clone());
            tokio::spawn(async move { c.send("PUT", &target, &[], bytes).await })
        })
        .collect();
    for put in puts {
        let put = put.await.unwrap();
        assert_eq!(put.status, 201, "{}", put.text());
    }
    let list = blocks.iter().fold(String::new(), |mut list, (id, _)| {
        let _ = write!(list, "<Latest>{id}</Latest>");
        list
    });
    let committed = c
        .send(
            "PUT",
            &format!("{upload}&comp=blocklist"),
            &[],
            format!("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>{list}</BlockList>")
                .into_bytes(),
        )
        .await;
    assert_eq!(committed.status, 201, "{}", committed.text());
    let joined: Vec<u8> = blocks.iter().flat_map(|(_, bytes)| bytes.clone()).collect();
    assert_eq!(
        c.finalize(&token, "buildkit-blob-1-sha256:abc", joined.len())
            .await
            .status,
        200
    );
    let (_, url) = c
        .lookup(&token, "buildkit-blob-1-sha256:abc", &[])
        .await
        .unwrap();
    assert_eq!(c.send("GET", &url, &[], Vec::new()).await.body, joined);
    Arc::try_unwrap(c).ok().unwrap().stop().await;
}

#[tokio::test]
async fn a_second_reservation_is_already_exists_as_on_github() {
    let c = Cache::start().await;
    let token = main_branch();
    c.reserve(&token, "k").await;
    let again = c
        .twirp(
            &token,
            "CreateCacheEntry",
            &json!({"key": "k", "version": VERSION}),
        )
        .await;
    assert_eq!(again.status, 409);
    assert_eq!(again.json()["code"], "already_exists");
    c.stop().await;
}

#[tokio::test]
async fn caches_are_scoped_by_branch_and_repository() {
    let c = Cache::start().await;
    c.save(&main_branch(), "deps-main", b"main").await;
    c.save(&pull_request(), "deps-pr", b"pr").await;
    // The pull request reads main's; main never reads the pull request's.
    assert_eq!(
        c.lookup(&pull_request(), "deps-main", &[]).await.unwrap().0,
        "deps-main"
    );
    assert!(c.lookup(&main_branch(), "deps-pr", &[]).await.is_none());
    // Another repository sees neither.
    let other = token("43", &[("refs/heads/main", 3)]);
    assert!(c.lookup(&other, "deps-main", &[]).await.is_none());
    // A low-trust trigger reads main but cannot write it.
    let read_only = token("42", &[("refs/heads/main", 1)]);
    assert!(c.lookup(&read_only, "deps-", &[]).await.is_some());
    let denied = c
        .twirp(
            &read_only,
            "CreateCacheEntry",
            &json!({"key": "x", "version": VERSION}),
        )
        .await;
    assert_eq!(denied.status, 403);
    assert!(
        denied.json()["msg"]
            .as_str()
            .unwrap()
            .starts_with("cache write denied:")
    );
    c.stop().await;
}

#[tokio::test]
async fn bad_or_expired_tokens_and_urls_are_refused() {
    let c = Cache::start().await;
    let lookup = json!({"key": "k", "version": VERSION});
    let expired = token_with(
        &key_pair(KEY_PEM),
        "42",
        &[("refs/heads/main", 3)],
        now() - 120,
    );
    let impostor = token_with(
        &key_pair(OTHER_PEM),
        "42",
        &[("refs/heads/main", 3)],
        now() + 3600,
    );
    for bad in [expired.as_str(), impostor.as_str(), "not-a-token", ""] {
        let reply = c.twirp(bad, "GetCacheEntryDownloadURL", &lookup).await;
        assert_eq!(reply.status, 401, "{}", reply.text());
        assert_eq!(reply.json()["code"], "unauthenticated");
    }
    // A forged upload URL.
    let upload = c.reserve(&main_branch(), "k").await;
    let forged = upload.replace("sig=", "sig=AAAA");
    let put = c.send("PUT", &forged, &[], b"x".to_vec()).await;
    assert_eq!(put.status, 401);
    assert_eq!(put.header("x-ms-error-code"), "AuthenticationFailed");
    c.stop().await;
}

#[tokio::test]
async fn sixteen_parallel_restores_get_the_same_bytes() {
    let c = Arc::new(Cache::start().await);
    let token = main_branch();
    let archive = data(7, 500_000);
    c.save(&token, "warm", &archive).await;
    let tasks: Vec<_> = (0..16)
        .map(|_| {
            let (c, token) = (Arc::clone(&c), token.clone());
            tokio::spawn(async move {
                let (_, url) = c.lookup(&token, "warm", &[]).await.unwrap();
                c.send("GET", &url, &[], Vec::new()).await.body
            })
        })
        .collect();
    for task in tasks {
        assert_eq!(task.await.unwrap(), archive);
    }
    Arc::try_unwrap(c).ok().unwrap().stop().await;
}

#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/actions.toml"
    );
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_cachedaddy"))
        .args(["check-config", "--config", example])
        .env_clear()
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for printed in [
        r#"type = "actions""#,
        r#"max_size_per_repository = "40GiB""#,
        r#"max_size = "550GiB""#,
        "repository_owner_ids = [",
        r#"upload_url_ttl = "6h""#,
        r#"results_upstream = "https://results-receiver.actions.githubusercontent.com""#,
        "[cache.job_token]",
        r#"issuer = "https://token.actions.githubusercontent.com""#,
        r#"leeway = "1m""#,
    ] {
        assert!(
            stdout.contains(printed),
            "{printed} missing from:\n{stdout}"
        );
    }
    assert!(
        !stdout.contains("replace-me"),
        "the signing key is redacted"
    );
}

/// `check-config` on the example changed by `edit`: whether it was accepted, and what it said.
fn check_example(edit: impl Fn(String) -> String) -> (bool, String) {
    let example = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/actions.toml"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("actions.toml");
    std::fs::write(&path, edit(example)).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_cachedaddy"))
        .args(["check-config", "--config"])
        .arg(&path)
        .env_clear()
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn unlisted(text: &str) -> String {
    text.replace("repository_owner_ids = [1234567]\n", "")
}

/// The example without its owner list, the cache's `allow` set to `allow`.
fn unlisted_allowing(allow: &str) -> impl Fn(String) -> String + '_ {
    move |text| {
        unlisted(&text).replace(
            "hosts = [\"actions-cache.example.org\"]\n",
            &format!("hosts = [\"actions-cache.example.org\"]\nallow = {allow}\n"),
        )
    }
}

#[test]
fn a_cache_reachable_from_anywhere_must_name_whose_job_tokens_it_takes() {
    // A public listener and no list: refused, saying how to fix it.
    let (accepted, said) = check_example(|text| unlisted(&text));
    assert!(!accepted);
    assert!(
        said.contains("cache.actions.job_token.repository_owner_ids")
            && said.contains("repository_ids")
            && said.contains("allow"),
        "{said}"
    );
    // A list of repositories alone is enough.
    let (accepted, said) = check_example(|text| {
        unlisted(&text).replace(
            "# repository_ids = [123456789]",
            "repository_ids = [\"123456789\"]",
        )
    });
    assert!(accepted, "{said}");
    // Reachable from private ranges only: the cache's own allow...
    let (accepted, said) = check_example(unlisted_allowing(
        r#"["10.0.0.0/8", "fd00::/8", "100.64.0.0/10"]"#,
    ));
    assert!(accepted, "{said}");
    // ... or its listener's.
    let (accepted, said) = check_example(|text| {
        unlisted(&text).replace(
            "address = \"[::]:443\"\n",
            "address = \"[::]:443\"\nallow = [\"192.168.0.0/16\", \"127.0.0.1\"]\n",
        )
    });
    assert!(accepted, "{said}");
    // One public prefix among private ones makes it reachable from there.
    let (accepted, said) = check_example(unlisted_allowing(r#"["10.0.0.0/8", "203.0.113.0/24"]"#));
    assert!(!accepted);
    assert!(said.contains("repository_owner_ids"), "{said}");
}
