//! Client writes (`Class::Write`) through the real server: reservations, streamed uploads,
//! blocks joined in order, commits, restore matching by scope, key and prefix, downloads with
//! ranges, and tokens checked by the route's validator.
//!
//! The test protocol speaks a plain format: the call in the path, its fields in the query (the
//! job token in `Authorization: Bearer`), and the outcome's `Debug` form as the answer's body.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{
    BlobStore, BoxFuture, ByteSize, CacheKey, CacheName, Class, Document, EntryKey, Error, Headers,
    JobScope, JobToken, JobTokenValidator, MetadataStore, Method, Plan, Protocol, Record, RefScope,
    Request, Result, Upload, WriteAnswer, WriteCall, WriteOutcome,
};
use cachedaddy_blob_fs::FsBlobStore;
use cachedaddy_meta_redb::RedbMetadataStore;
use http_body_util::StreamBody;
use hyper::body::Frame;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use super::Reply;
use crate::evict::{CacheLimits, Evictor, Limits, built_in};
use crate::fetch::{Fetcher, Options};
use crate::net::{Host, PathPrefix};
use crate::settings::{Admin, Fetch, Listener};
use crate::{InProcessCoordinator, Metrics, Route, RouteTable, Server, Spec, UploadsCap};

/// The most an upload may hold in these tests.
const LIMIT: u64 = 4 << 20;

/// Tokens the test validator knows, by name.
fn scopes() -> HashMap<&'static str, std::result::Result<JobScope, Error>> {
    let scope = |repository: &str, refs: &[(&str, bool, bool)]| {
        Ok(JobScope {
            repository: repository.to_owned(),
            refs: refs
                .iter()
                .map(|(git_ref, read, write)| RefScope {
                    git_ref: (*git_ref).to_owned(),
                    read: *read,
                    write: *write,
                })
                .collect(),
        })
    };
    HashMap::from([
        // A push to main.
        ("main", scope("1", &[("refs/heads/main", true, true)])),
        // A branch: its own ref, then the default branch read-only.
        (
            "feature",
            scope(
                "1",
                &[
                    ("refs/heads/feature", true, true),
                    ("refs/heads/main", true, false),
                ],
            ),
        ),
        // A sibling branch of feature.
        (
            "sibling",
            scope(
                "1",
                &[
                    ("refs/heads/sibling", true, true),
                    ("refs/heads/main", true, false),
                ],
            ),
        ),
        // Another repository's main.
        ("other", scope("2", &[("refs/heads/main", true, true)])),
        // A low-trust trigger: main, read only.
        ("readonly", scope("1", &[("refs/heads/main", true, false)])),
        // `cache-mode: write-only`.
        ("writeonly", scope("1", &[("refs/heads/main", false, true)])),
        (
            "expired",
            Err(Error::Unauthenticated("the token expired".to_owned())),
        ),
        (
            "keysdown",
            Err(Error::Unavailable(
                "the issuer's keys cannot be fetched".to_owned(),
            )),
        ),
    ])
}

#[derive(Debug)]
struct Validator(HashMap<&'static str, std::result::Result<JobScope, Error>>);

impl JobTokenValidator for Validator {
    fn validate(&self, token: String) -> BoxFuture<'_, Result<JobScope>> {
        let answer = match self.0.get(token.as_str()) {
            Some(Ok(scope)) => Ok(scope.clone()),
            Some(Err(Error::Unavailable(reason))) => Err(Error::Unavailable(reason.clone())),
            Some(Err(_)) => Err(Error::Unauthenticated("the token expired".to_owned())),
            None => Err(Error::Unauthenticated("unknown token".to_owned())),
        };
        Box::pin(std::future::ready(answer))
    }
}

/// The plain test protocol.
#[derive(Debug)]
struct WriteProto;

fn query(request: &Request) -> BTreeMap<String, String> {
    request
        .query
        .as_deref()
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(name, value)| (name.to_owned(), value.replace("%2F", "/")))
        .collect()
}

fn field(fields: &BTreeMap<String, String>, name: &str) -> Result<String> {
    fields
        .get(name)
        .cloned()
        .ok_or_else(|| Error::Invalid(format!("no {name}")))
}

fn token(request: &Request) -> JobToken {
    JobToken(
        request
            .headers
            .get("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or("")
            .to_owned(),
    )
}

fn upload_of(fields: &BTreeMap<String, String>) -> Result<Upload> {
    Ok(Upload {
        record: record_of(fields)?,
        id: field(fields, "id")?,
    })
}

fn record_of(fields: &BTreeMap<String, String>) -> Result<Record> {
    Ok(Record {
        repository: field(fields, "repo")?,
        scope: field(fields, "scope")?,
        version: field(fields, "version")?,
        key: field(fields, "key")?,
    })
}

/// A record's query fields, as the test protocol's URLs carry them.
fn record_query(record: &Record) -> String {
    format!(
        "repo={}&scope={}&version={}&key={}",
        record.repository,
        record.scope.replace('/', "%2F"),
        record.version,
        record.key.replace('/', "%2F")
    )
}

impl Protocol for WriteProto {
    fn classify(&self, _request: &Request) -> Result<Plan> {
        Ok(Plan {
            key: CacheKey::new(""),
            class: Class::Write,
            upstreams: Vec::new(),
            expected_digest: None,
            rewrite: false,
            group: None,
            fresh_after: Vec::new(),
        })
    }

    fn streams_body(&self, request: &Request) -> bool {
        request.method == Method::Put && request.path == "/upload"
    }

    fn write_call(&self, request: &Request) -> Result<WriteCall> {
        let fields = query(request);
        let list = |name: &str| -> Result<Vec<String>> {
            Ok(field(&fields, name)?
                .split(',')
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect())
        };
        Ok(match request.path.as_str() {
            "/reserve" => WriteCall::Reserve {
                token: token(request),
                key: field(&fields, "key")?,
                version: field(&fields, "version")?,
            },
            "/finalize" => WriteCall::Finalize {
                token: token(request),
                key: field(&fields, "key")?,
                version: field(&fields, "version")?,
                size: field(&fields, "size")?
                    .parse()
                    .map_err(|_| Error::Invalid("size".to_owned()))?,
            },
            "/lookup" => WriteCall::Lookup {
                token: token(request),
                keys: list("keys")?,
                version: field(&fields, "version")?,
            },
            "/upload" => WriteCall::Upload {
                upload: upload_of(&fields)?,
                block: fields.get("block").cloned(),
                limit: LIMIT,
            },
            "/assemble" => WriteCall::Assemble {
                upload: upload_of(&fields)?,
                blocks: list("blocks")?,
            },
            "/download" => WriteCall::Download {
                record: record_of(&fields)?,
                range: request.headers.get("x-test-range").map(str::to_owned),
            },
            _ => return Err(Error::NotFound),
        })
    }

    fn write_answer(
        &self,
        _request: &Request,
        _call: &WriteCall,
        outcome: WriteOutcome,
    ) -> Result<WriteAnswer> {
        let status = match &outcome {
            WriteOutcome::Exists => 409,
            WriteOutcome::Denied { .. } => 403,
            WriteOutcome::Unauthenticated(_) => 401,
            WriteOutcome::Unavailable(_) => 503,
            WriteOutcome::Gone(_) => 404,
            WriteOutcome::TooLarge { .. } => 413,
            WriteOutcome::SizeMismatch { .. } | WriteOutcome::MissingBlock(_) => 400,
            _ => 200,
        };
        Ok(WriteAnswer {
            status,
            document: Document {
                headers: Headers::new(),
                body: Bytes::from(format!("{outcome:?}")),
            },
        })
    }
}

struct Write {
    _dir: tempfile::TempDir,
    server: Option<Server>,
    address: SocketAddr,
    blob: Arc<dyn BlobStore>,
    metadata: Arc<dyn MetadataStore>,
    coordinator: Arc<InProcessCoordinator>,
    fetcher: Arc<Fetcher>,
    metrics: Arc<Metrics>,
}

impl Write {
    async fn new() -> Self {
        Self::with_validator(true).await
    }

    async fn with_validator(validator: bool) -> Self {
        Self::built(validator, None).await
    }

    /// One whose uploads in progress may hold `cap`.
    async fn capped(cap: UploadsCap) -> Self {
        Self::built(true, Some(cap)).await
    }

    async fn built(validator: bool, uploads_cap: Option<UploadsCap>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let blob: Arc<dyn BlobStore> =
            Arc::new(FsBlobStore::open(dir.path().join("blobs")).await.unwrap());
        let metadata: Arc<dyn MetadataStore> = Arc::new(
            RedbMetadataStore::open(dir.path().join("meta.redb"), ByteSize(1 << 20))
                .await
                .unwrap(),
        );
        let coordinator = Arc::new(InProcessCoordinator::new());
        Self::on(dir, blob, metadata, coordinator, validator, uploads_cap).await
    }

    /// Another replica of this cache: its own server, fetcher, hot index and spool directory, on
    /// the same blob store, metadata store and coordinator, as replicas share S3 and PostgreSQL.
    async fn replica(&self) -> Self {
        Self::on(
            tempfile::tempdir().unwrap(),
            Arc::clone(&self.blob),
            Arc::clone(&self.metadata),
            Arc::clone(&self.coordinator),
            true,
            None,
        )
        .await
    }

    async fn on(
        dir: tempfile::TempDir,
        blob: Arc<dyn BlobStore>,
        metadata: Arc<dyn MetadataStore>,
        coordinator: Arc<InProcessCoordinator>,
        validator: bool,
        uploads_cap: Option<UploadsCap>,
    ) -> Self {
        let metrics = Arc::new(Metrics::new().unwrap());
        let fetcher = Arc::new(
            Fetcher::new(
                Arc::clone(&blob),
                Arc::clone(&metadata),
                Arc::clone(&coordinator) as _,
                &metrics,
                Options {
                    spool: dir.path().join("spool"),
                    memory: 64 << 20,
                    set_aside: 0,
                    touch_interval: Duration::from_hours(1),
                    upstream_roots: None,
                },
            )
            .unwrap(),
        );
        let route = Route {
            name: CacheName::new("actions").unwrap(),
            ecosystem: "write".to_owned(),
            hosts: vec![Host::try_from("cache.test".to_owned()).unwrap()],
            path_prefix: PathPrefix::default(),
            listeners: None,
            allow: Vec::new(),
            // Smaller than any upload here: uploads are streamed, never read whole.
            max_request_body: 1024,
            protocol: Arc::new(WriteProto),
            auth: Vec::new(),
            anonymous_from: Vec::new(),
            validator: validator.then(|| Arc::new(Validator(scopes())) as _),
            fetch: Fetch::default(),
            min_age: None,
            deny: None,
            uploads_cap,
            labels: crate::route::Labels::default(),
        };
        let server = Server::start(
            Spec {
                listeners: vec![Listener::new(SocketAddr::from(([127, 0, 0, 1], 0)))],
                admin: Admin {
                    address: SocketAddr::from(([127, 0, 0, 1], 0)),
                    ..Admin::default()
                },
                admin_auth: Vec::new(),
                routes: RouteTable::new(vec![route]).unwrap(),
                certificates: crate::Certificates::new(),
            },
            Arc::clone(&fetcher) as _,
            Arc::clone(&metrics),
            crate::Inherited::default(),
        )
        .unwrap();
        let address = server.addresses().await[0];
        Self {
            _dir: dir,
            server: Some(server),
            address,
            blob,
            metadata,
            coordinator,
            fetcher,
            metrics,
        }
    }

    /// An evictor over this replica with the Actions cache's limits: `per_repository` a
    /// repository, entries unused for `max_idle` go, outside the global budget; low water 95%.
    async fn evictor(&self, per_repository: Option<u64>, max_idle: Option<Duration>) -> Evictor {
        let limits = Limits {
            caches: vec![CacheLimits {
                name: CacheName::new("actions").unwrap(),
                ecosystem: "write".to_owned(),
                max_size: None,
                max_idle,
                max_size_per_repository: per_repository,
                outside_budget: true,
                uploads: true,
            }],
            max_size: None,
            low_water: 95,
        };
        Evictor::new(
            &self.fetcher,
            &self.metrics,
            crate::settings::Eviction::default(),
            built_in(&limits).await.unwrap(),
            vec![(CacheName::new("actions").unwrap(), "write".to_owned())],
        )
    }

    async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown(Duration::from_secs(5)).await;
        }
    }

    /// Sends a request with a body given in chunks (streamed, as an upload's).
    async fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        chunks: Vec<Bytes>,
    ) -> Reply {
        let stream = TcpStream::connect(self.address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "cache.test");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = sender
            .send_request(
                request
                    .body(StreamBody::new(Chunks(chunks.into_iter())))
                    .unwrap(),
            )
            .await
            .unwrap();
        Reply::read(response).await
    }

    async fn call(&self, token: &str, path: &str) -> Reply {
        let bearer = format!("Bearer {token}");
        self.send("POST", path, &[("authorization", &bearer)], Vec::new())
            .await
    }

    /// Reserves `key` with `token`: the upload.
    async fn reserve(&self, token: &str, key: &str) -> Upload {
        let reply = self
            .call(
                token,
                &format!("/reserve?version=v1&key={}", key.replace('/', "%2F")),
            )
            .await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        parse_upload(&reply.text())
    }

    async fn upload(&self, upload: &Upload, block: Option<&str>, bytes: &[u8]) -> Reply {
        let block = block.map_or_else(String::new, |b| format!("&block={b}"));
        // In chunks, so the body is streamed across several frames.
        let chunks = bytes.chunks(64 << 10).map(Bytes::copy_from_slice).collect();
        self.send(
            "PUT",
            &format!(
                "/upload?{}&id={}{block}",
                record_query(&upload.record),
                upload.id
            ),
            &[],
            chunks,
        )
        .await
    }

    async fn finalize(&self, token: &str, key: &str, size: usize) -> Reply {
        self.call(
            token,
            &format!(
                "/finalize?version=v1&key={}&size={size}",
                key.replace('/', "%2F")
            ),
        )
        .await
    }

    /// Saves `bytes` under `key` with `token`, whole.
    async fn save(&self, token: &str, key: &str, bytes: &[u8]) {
        let upload = self.reserve(token, key).await;
        let stored = self.upload(&upload, None, bytes).await;
        assert_eq!(stored.text(), "Stored");
        let committed = self.finalize(token, key, bytes.len()).await;
        assert_eq!(committed.status, 200, "{}", committed.text());
    }

    async fn lookup(&self, token: &str, keys: &[&str]) -> Reply {
        self.call(
            token,
            &format!("/lookup?version=v1&keys={}", keys.join(",")),
        )
        .await
    }

    /// The key a lookup found, or the reply's text when it found none.
    async fn found(&self, token: &str, keys: &[&str]) -> String {
        let reply = self.lookup(token, keys).await;
        let text = reply.text();
        match text.split_once("key: \"") {
            Some((_, rest)) => rest.split('"').next().unwrap().to_owned(),
            None => text,
        }
    }

    async fn download(&self, record: &Record, range: Option<&str>) -> Reply {
        let headers: Vec<(&str, &str)> = range.map(|r| ("x-test-range", r)).into_iter().collect();
        self.send(
            "GET",
            &format!("/download?{}", record_query(record)),
            &headers,
            Vec::new(),
        )
        .await
    }

    fn key(key: &str) -> EntryKey {
        EntryKey {
            cache: CacheName::new("actions").unwrap(),
            key: CacheKey::new(key),
        }
    }
}

/// The chunks as body frames, each from its own poll.
struct Chunks(std::vec::IntoIter<Bytes>);

impl cachedaddy_api::Stream for Chunks {
    type Item = std::result::Result<Frame<Bytes>, std::convert::Infallible>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.next().map(|chunk| Ok(Frame::data(chunk))))
    }
}

/// The upload in a `Reserved(Upload { .. })` answer.
fn parse_upload(text: &str) -> Upload {
    let value = |name: &str| {
        let start = text.find(&format!("{name}: \"")).unwrap() + name.len() + 3;
        text[start..].split('"').next().unwrap().to_owned()
    };
    Upload {
        record: Record {
            repository: value("repository"),
            scope: value("scope"),
            version: value("version"),
            key: value("key"),
        },
        id: value("id"),
    }
}

fn record(scope: &str, key: &str) -> Record {
    Record {
        repository: "1".to_owned(),
        scope: scope.to_owned(),
        version: "v1".to_owned(),
        key: key.to_owned(),
    }
}

/// Distinct bytes of `len`.
fn bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add(u8::try_from(i % 251).unwrap()))
        .collect()
}

#[tokio::test]
async fn a_save_is_restored_by_its_key_and_by_a_prefix_with_ranges() {
    let w = Write::new().await;
    // Larger than the cache's max_request_body: an upload is streamed.
    let data = bytes(1, 300_000);
    w.save("main", "npm-linux/abc", &data).await;
    assert_eq!(w.found("main", &["npm-linux/abc"]).await, "npm-linux/abc");
    assert_eq!(
        w.found("main", &["npm-linux/zzz", "npm-linux/"]).await,
        "npm-linux/abc",
        "a restore key matches by prefix"
    );
    assert_eq!(
        w.found("main", &["npm-lin"]).await,
        "npm-linux/abc",
        "the primary key matches by prefix too"
    );
    assert_eq!(w.lookup("main", &["pip-"]).await.text(), "Miss");

    let whole = w
        .download(&record("refs/heads/main", "npm-linux/abc"), None)
        .await;
    assert_eq!(whole.status, 200);
    assert_eq!(whole.body.as_deref().unwrap(), &data[..]);
    let part = w
        .download(
            &record("refs/heads/main", "npm-linux/abc"),
            Some("bytes=1000-1999"),
        )
        .await;
    assert_eq!(part.status, 206);
    assert_eq!(part.body.as_deref().unwrap(), &data[1000..2000]);
    let tail = w
        .download(
            &record("refs/heads/main", "npm-linux/abc"),
            Some("bytes=299990-"),
        )
        .await;
    assert_eq!(tail.body.as_deref().unwrap(), &data[299_990..]);
    assert_eq!(
        w.download(&record("refs/heads/main", "npm-linux/nope"), None)
            .await
            .status,
        404
    );
    w.stop().await;
}

#[tokio::test]
async fn a_reservation_is_exclusive_and_an_entry_immutable() {
    let w = Write::new().await;
    let first = w.reserve("main", "k").await;
    let second = w.call("main", "/reserve?version=v1&key=k").await;
    assert_eq!((second.status, second.text()), (409, "Exists".to_owned()));
    // Another version is another record.
    assert_eq!(
        w.call("main", "/reserve?version=v2&key=k").await.status,
        200
    );

    assert_eq!(w.upload(&first, None, b"one").await.text(), "Stored");
    assert_eq!(w.finalize("main", "k", 3).await.status, 200);
    let again = w.call("main", "/reserve?version=v1&key=k").await;
    assert_eq!(again.status, 409, "a committed entry is never replaced");
    assert_eq!(
        w.finalize("main", "k", 3).await.text(),
        "Gone(Committed)",
        "the reservation went with the commit"
    );
    assert_eq!(
        w.upload(&first, None, b"two").await.text(),
        "Gone(Committed)",
        "an upload URL dies with its reservation"
    );
    let found = w.download(&record("refs/heads/main", "k"), None).await;
    assert_eq!(found.body.as_deref().unwrap(), b"one");
    w.stop().await;
}

#[tokio::test]
async fn an_abandoned_reservation_is_taken_over_once_expired() {
    let w = Write::new().await;
    let old = w.reserve("main", "k").await;
    // Age it past its time, as an upload abandoned by a cancelled job would be.
    let reserved = Write::key("r/1/v1/refs%2Fheads%2Fmain/k");
    let mut entry = w
        .metadata
        .get_entry(reserved.clone())
        .await
        .unwrap()
        .unwrap();
    entry.fetched_at = SystemTime::now() - Duration::from_hours(2);
    entry.last_used = entry.fetched_at;
    w.metadata.put_entry(reserved, entry).await.unwrap();

    let new = w.reserve("main", "k").await;
    assert_ne!(new.id, old.id);
    assert_eq!(w.upload(&old, None, b"old").await.text(), "Gone(Replaced)");
    assert_eq!(w.upload(&new, None, b"new").await.text(), "Stored");
    assert_eq!(w.finalize("main", "k", 3).await.status, 200);
    w.stop().await;
}

#[tokio::test]
async fn blocks_are_joined_in_the_order_listed() {
    let w = Write::new().await;
    let upload = w.reserve("main", "blocks").await;
    let (a, b, c) = (bytes(1, 200_000), bytes(2, 70_000), bytes(3, 5));
    // Uploaded at once and out of order, as clients do.
    let (ra, rb, rc) = tokio::join!(
        w.upload(&upload, Some("QQ"), &a),
        w.upload(&upload, Some("Qg"), &b),
        w.upload(&upload, Some("Qw"), &c),
    );
    for reply in [ra, rb, rc] {
        assert_eq!(reply.text(), "Stored");
    }
    let assemble = |blocks: &str| {
        format!(
            "/assemble?{}&id={}&blocks={blocks}",
            record_query(&upload.record),
            upload.id
        )
    };
    let missing = w.send("PUT", &assemble("Qg,QQ,eA"), &[], Vec::new()).await;
    assert_eq!(missing.text(), "MissingBlock(\"eA\")");
    let joined = w
        .send("PUT", &assemble("Qw,QQ,Qg,Qw"), &[], Vec::new())
        .await;
    assert_eq!(joined.text(), "Stored");
    let total = c.len() * 2 + a.len() + b.len();
    assert_eq!(w.finalize("main", "blocks", total).await.status, 200);

    let mut expected = c.clone();
    expected.extend_from_slice(&a);
    expected.extend_from_slice(&b);
    expected.extend_from_slice(&c);
    let got = w.download(&record("refs/heads/main", "blocks"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), &expected[..]);
    // The blocks went with the join; only the committed entry remains of the upload.
    for block in ["QQ", "Qg", "Qw"] {
        let key = Write::key(&format!("p/1/{}/block/{block}", upload.id));
        assert_eq!(w.metadata.get_entry(key).await.unwrap(), None);
    }
    w.stop().await;
}

#[tokio::test]
async fn an_upload_spread_over_replicas_is_joined_and_committed_on_any_of_them() {
    // Replicas behind a load balancer that sends each request anywhere: every step of one
    // upload on a different replica than the step before.
    let a = Write::new().await;
    let b = a.replica().await;
    let upload = a.reserve("main", "spread").await;
    let (one, two, three) = (bytes(4, 300_000), bytes(5, 120_000), bytes(6, 70_000));
    let (r1, r2, r3) = tokio::join!(
        a.upload(&upload, Some("AQ"), &one),
        b.upload(&upload, Some("Ag"), &two),
        a.upload(&upload, Some("Aw"), &three),
    );
    for reply in [r1, r2, r3] {
        assert_eq!(reply.text(), "Stored");
    }
    // The block list on B names blocks A stored, and the upload is committed on A.
    let path = format!(
        "/assemble?{}&id={}&blocks=Aw,AQ,Ag",
        record_query(&upload.record),
        upload.id
    );
    assert_eq!(b.send("PUT", &path, &[], Vec::new()).await.text(), "Stored");
    let total = one.len() + two.len() + three.len();
    let committed = a.finalize("main", "spread", total).await;
    assert_eq!(committed.status, 200, "{}", committed.text());
    // Found and read whole on B, and a second save of it refused on B.
    assert_eq!(b.found("main", &["spread"]).await, "spread");
    let mut expected = three.clone();
    expected.extend_from_slice(&one);
    expected.extend_from_slice(&two);
    let got = b.download(&record("refs/heads/main", "spread"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), &expected[..]);
    let again = b
        .call("main", "/reserve?version=v1&key=spread")
        .await
        .text();
    assert_eq!(again, "Exists");
    // A whole upload stored on B is committed on A too.
    let whole = b.reserve("main", "whole").await;
    assert_eq!(b.upload(&whole, None, &one).await.text(), "Stored");
    assert_eq!(a.finalize("main", "whole", one.len()).await.status, 200);
    assert_eq!(a.found("main", &["whole"]).await, "whole");
    b.stop().await;
    a.stop().await;
}

#[tokio::test]
async fn a_single_block_is_the_whole_upload() {
    let w = Write::new().await;
    let upload = w.reserve("main", "one").await;
    let data = bytes(9, 1000);
    assert_eq!(w.upload(&upload, Some("AA"), &data).await.text(), "Stored");
    let path = format!(
        "/assemble?{}&id={}&blocks=AA",
        record_query(&upload.record),
        upload.id
    );
    assert_eq!(w.send("PUT", &path, &[], Vec::new()).await.text(), "Stored");
    assert_eq!(w.finalize("main", "one", 1000).await.status, 200);
    let got = w.download(&record("refs/heads/main", "one"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), &data[..]);
    w.stop().await;
}

#[tokio::test]
async fn restores_follow_the_token_scopes_in_order() {
    let w = Write::new().await;
    w.save("main", "deps-main", b"from main").await;
    w.save("feature", "deps-feature", b"from feature").await;
    // The same key in both: the branch's own wins for the branch.
    w.save("main", "both", b"main").await;
    w.save("feature", "both", b"feature").await;

    assert_eq!(w.found("feature", &["deps-main"]).await, "deps-main");
    assert_eq!(
        w.lookup("main", &["deps-feature"]).await.text(),
        "Miss",
        "a parent never sees a child branch's caches"
    );
    assert_eq!(
        w.lookup("sibling", &["deps-feature"]).await.text(),
        "Miss",
        "nor a sibling"
    );
    assert_eq!(
        w.lookup("other", &["deps-main"]).await.text(),
        "Miss",
        "nor another repository"
    );
    let both = w.lookup("feature", &["both"]).await.text();
    assert!(both.contains("refs/heads/feature"), "{both}");
    // Scopes are searched in order: the branch's prefix match comes before anything of main.
    let prefix = w.lookup("feature", &["deps-"]).await.text();
    assert!(prefix.contains("deps-feature"), "{prefix}");
    w.stop().await;
}

#[tokio::test]
async fn an_exact_match_beats_a_newer_prefix_match_and_the_newest_prefix_match_wins() {
    let w = Write::new().await;
    w.save("main", "node-1", b"1").await;
    w.save("main", "node-2", b"2").await;
    w.save("main", "node", b"exact").await;
    w.save("main", "node-3", b"3").await;
    assert_eq!(w.found("main", &["node"]).await, "node");
    assert_eq!(w.found("main", &["node-"]).await, "node-3");
    assert_eq!(w.found("main", &["nope", "node-"]).await, "node-3");
    w.stop().await;
}

#[tokio::test]
async fn tokens_are_checked_and_their_permissions_kept() {
    let w = Write::new().await;
    w.save("main", "k", b"bytes").await;
    let refused = w.call("expired", "/reserve?version=v1&key=x").await;
    assert_eq!(refused.status, 401, "{}", refused.text());
    assert_eq!(w.lookup("nobody", &["k"]).await.status, 401);
    assert_eq!(w.lookup("", &["k"]).await.status, 401);
    assert_eq!(w.lookup("keysdown", &["k"]).await.status, 503);
    // A read-only token restores but cannot save.
    assert_eq!(w.found("readonly", &["k"]).await, "k");
    let denied = w.call("readonly", "/reserve?version=v1&key=x").await;
    assert_eq!(
        (denied.status, denied.text()),
        (403, "Denied { write: true }".to_owned())
    );
    // A write-only one saves but cannot restore.
    assert_eq!(
        w.lookup("writeonly", &["k"]).await.text(),
        "Denied { write: false }"
    );
    w.save("writeonly", "w", b"w").await;
    assert_eq!(w.found("main", &["w"]).await, "w");
    w.stop().await;
}

#[tokio::test]
async fn without_a_validator_every_token_is_refused() {
    let w = Write::with_validator(false).await;
    let reply = w.call("main", "/reserve?version=v1&key=k").await;
    assert_eq!(reply.status, 401);
    assert!(
        reply.text().contains("no job-token validator"),
        "{}",
        reply.text()
    );
    w.stop().await;
}

#[tokio::test]
async fn an_upload_is_checked_for_size_and_its_upload() {
    let w = Write::new().await;
    let upload = w.reserve("main", "k").await;
    let too_large = w
        .upload(
            &upload,
            None,
            &bytes(0, usize::try_from(LIMIT).unwrap() + 1),
        )
        .await;
    assert_eq!(too_large.status, 413);
    let forged = Upload {
        id: "0".repeat(32),
        ..upload.clone()
    };
    assert_eq!(w.upload(&forged, None, b"x").await.text(), "Gone(Replaced)");
    assert_eq!(
        w.finalize("main", "k", 3).await.text(),
        "Gone(Incomplete)",
        "nothing uploaded yet"
    );
    assert_eq!(w.upload(&upload, None, b"abc").await.text(), "Stored");
    assert_eq!(
        w.finalize("main", "k", 4).await.text(),
        "SizeMismatch { claimed: 4, stored: 3 }"
    );
    assert_eq!(w.finalize("main", "k", 3).await.status, 200);
    w.stop().await;
}

#[tokio::test]
async fn an_entry_whose_blob_is_gone_is_dropped_and_the_search_goes_on() {
    let w = Write::new().await;
    w.save("main", "gone-old", b"older").await;
    w.save("main", "gone-new", b"newer").await;
    let digest = w
        .metadata
        .get_entry(Write::key("e/1/v1/refs%2Fheads%2Fmain/gone-new"))
        .await
        .unwrap()
        .unwrap()
        .digest;
    w.blob.delete(digest).await.unwrap();
    assert_eq!(w.found("main", &["gone-"]).await, "gone-old");
    assert_eq!(
        w.metadata
            .get_entry(Write::key("e/1/v1/refs%2Fheads%2Fmain/gone-new"))
            .await
            .unwrap(),
        None
    );
    w.stop().await;
}

#[tokio::test]
async fn a_slow_upload_survives_eviction_under_its_repositorys_limit() {
    // As under load: one save's blocks spaced out while the same repository's other jobs save
    // and the evictor keeps the repository under its limit, its least recently used first.
    let w = Write::new().await;
    let evictor = w.evictor(Some(300_000), None).await;
    let upload = w.reserve("main", "slow").await;
    let blocks = ["AA", "AQ", "Ag", "Aw"];
    let mut expected = Vec::new();
    for (i, block) in blocks.iter().enumerate() {
        let n = u8::try_from(i).unwrap();
        w.save("main", &format!("other-{i}"), &bytes(10 + n, 100_000))
            .await;
        let data = bytes(n, 50_000);
        let stored = w.upload(&upload, Some(block), &data).await;
        assert_eq!(stored.text(), "Stored", "block {i}");
        expected.extend_from_slice(&data);
        evictor.pass().await.unwrap();
    }
    let path = format!(
        "/assemble?{}&id={}&blocks={}",
        record_query(&upload.record),
        upload.id,
        blocks.join(",")
    );
    assert_eq!(w.send("PUT", &path, &[], Vec::new()).await.text(), "Stored");
    evictor.pass().await.unwrap();
    let committed = w.finalize("main", "slow", expected.len()).await;
    assert_eq!(committed.status, 200, "{}", committed.text());
    let got = w.download(&record("refs/heads/main", "slow"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), &expected[..]);
    assert_eq!(
        w.lookup("main", &["other-0"]).await.text(),
        "Miss",
        "the limit was kept: the repository's least recently used entry went"
    );
    w.stop().await;
}

impl Write {
    /// The entry at `key`, which must be there.
    async fn entry(&self, key: &str) -> cachedaddy_api::Entry {
        self.metadata
            .get_entry(Self::key(key))
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("no entry {key}"))
    }

    /// Makes the entry at `key` made and last used `ago`, as time passing would.
    async fn age(&self, key: &str, ago: Duration) {
        let mut entry = self.entry(key).await;
        entry.fetched_at = SystemTime::now() - ago;
        entry.last_used = entry.fetched_at;
        self.metadata
            .put_entry(Self::key(key), entry)
            .await
            .unwrap();
    }

    /// `cachedaddy.actions.uploads_gone` for `reason`.
    fn gone(&self, reason: &str) -> u64 {
        let label = format!("reason=\"{reason}\"");
        self.metrics
            .render()
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("cachedaddy_actions_uploads_gone_total"))
            .filter(|line| line.contains(&label))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }

    /// `cachedaddy.actions.reservations_refused` for `reason`.
    fn refused(&self, reason: &str) -> u64 {
        let label = format!("reason=\"{reason}\"");
        self.metrics
            .render()
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("cachedaddy_actions_reservations_refused_total"))
            .filter(|line| line.contains(&label))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }

    async fn assemble(&self, upload: &Upload, blocks: &str) -> Reply {
        let path = format!(
            "/assemble?{}&id={}&blocks={blocks}",
            record_query(&upload.record),
            upload.id
        );
        self.send("PUT", &path, &[], Vec::new()).await
    }
}

#[tokio::test]
async fn each_request_of_an_upload_renews_it_and_eviction_leaves_it_until_it_expires() {
    let w = Write::new().await;
    // Entries unused for ten minutes go: far less than an upload's time to live.
    let evictor = w.evictor(None, Some(Duration::from_mins(10))).await;
    let upload = w.reserve("main", "slow").await;
    let reserved = "r/1/v1/refs%2Fheads%2Fmain/slow";
    let first = format!("p/1/{}/block/AA", upload.id);
    let second = format!("p/1/{}/block/Ag", upload.id);
    assert_eq!(
        w.upload(&upload, Some("AA"), b"first").await.text(),
        "Stored"
    );
    // Fifty minutes pass before the next block.
    w.age(reserved, Duration::from_mins(50)).await;
    w.age(&first, Duration::from_mins(50)).await;
    assert_eq!(
        evictor.pass().await.unwrap().evicted,
        0,
        "an upload within its time to live is never evicted"
    );
    assert_eq!(
        w.upload(&upload, Some("Ag"), b"second").await.text(),
        "Stored"
    );
    let renewed = w.entry(reserved).await;
    let a_minute_ago = SystemTime::now() - Duration::from_mins(1);
    assert!(
        renewed.last_used > a_minute_ago,
        "a block renews its upload's reservation"
    );
    assert_eq!(
        w.entry(&second).await.last_used,
        renewed.last_used,
        "and the part it stored, at the same time"
    );
    // Reserved two hours ago but used a moment ago: still the record's upload, and the first
    // block, older than the time to live, is held with the upload's newest part.
    let mut entry = renewed;
    entry.fetched_at = SystemTime::now() - Duration::from_hours(2);
    w.metadata
        .put_entry(Write::key(reserved), entry)
        .await
        .unwrap();
    w.age(&first, Duration::from_mins(70)).await;
    assert_eq!(
        w.call("main", "/reserve?version=v1&key=slow").await.text(),
        "Exists"
    );
    assert_eq!(evictor.pass().await.unwrap().evicted, 0);
    assert_eq!(w.assemble(&upload, "AA,Ag").await.text(), "Stored");
    assert_eq!(w.finalize("main", "slow", 11).await.status, 200);
    let got = w.download(&record("refs/heads/main", "slow"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), b"firstsecond");
    w.stop().await;
}

#[tokio::test]
async fn an_expired_upload_is_refused_with_its_reason_logged_at_warn_and_counted() {
    let captured = crate::tests::Captured::default();
    let writer = captured.clone();
    // As in the router's access-line test: a second dispatcher keeps callsite interest from
    // being decided by a parallel test with no subscriber.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let w = Write::new().await;
    let evictor = w.evictor(None, Some(Duration::from_mins(10))).await;
    let upload = w.reserve("main", "late").await;
    assert_eq!(
        w.upload(&upload, Some("AA"), b"first").await.text(),
        "Stored"
    );
    // The job went away for longer than the upload's time to live.
    w.age("r/1/v1/refs%2Fheads%2Fmain/late", Duration::from_mins(61))
        .await;
    w.age(
        &format!("p/1/{}/block/AA", upload.id),
        Duration::from_mins(61),
    )
    .await;
    // Expired, though its entries are still there: refused, so it never comes back.
    let late = w.upload(&upload, Some("Ag"), b"second").await;
    assert_eq!(
        (late.status, late.text()),
        (404, "Gone(Expired)".to_owned())
    );
    assert_eq!(
        evictor.pass().await.unwrap().evicted,
        2,
        "past its time to live, eviction takes the reservation and the block"
    );
    let finalize = w.finalize("main", "late", 11).await;
    assert_eq!(
        (finalize.status, finalize.text()),
        (404, "Gone(Expired)".to_owned())
    );
    assert_eq!(w.gone("expired"), 2);
    // A new save takes the record; the old upload is told it was replaced.
    let new = w.reserve("main", "late").await;
    assert_eq!(
        w.upload(&upload, Some("Ag"), b"x").await.text(),
        "Gone(Replaced)"
    );
    assert_eq!(w.upload(&new, None, b"new").await.text(), "Stored");
    assert_eq!(w.finalize("main", "late", 3).await.status, 200);
    assert_eq!(
        w.upload(&new, None, b"again").await.text(),
        "Gone(Committed)"
    );
    assert_eq!((w.gone("replaced"), w.gone("committed")), (1, 1));

    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let warnings: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("an Actions cache upload is gone"))
        .collect();
    assert_eq!(warnings.len(), 4, "one a refused request: {warnings:#?}");
    let id = format!("\"upload\":\"{}\"", upload.id);
    for field in [
        "\"level\":\"WARN\"",
        "\"cache\":\"actions\"",
        "\"repository\":\"1\"",
        "\"key\":\"late\"",
        "\"call\":\"block\"",
        "\"reason\":\"expired\"",
        "expired unused",
        id.as_str(),
    ] {
        assert!(warnings[0].contains(field), "{field} in {}", warnings[0]);
    }
    assert!(
        warnings[1].contains("\"call\":\"finalize\""),
        "{}",
        warnings[1]
    );
    w.stop().await;
}

#[tokio::test]
async fn concurrent_saves_of_one_key_reserve_and_finalize_it_once() {
    let w = Write::new().await;
    let reserve = || w.call("main", "/reserve?version=v1&key=race");
    let all = tokio::join!(
        reserve(),
        reserve(),
        reserve(),
        reserve(),
        reserve(),
        reserve()
    );
    let replies = [all.0, all.1, all.2, all.3, all.4, all.5];
    let texts: Vec<String> = replies.iter().map(Reply::text).collect();
    let won: Vec<&Reply> = replies.iter().filter(|r| r.status == 200).collect();
    assert_eq!(won.len(), 1, "one reservation: {texts:?}");
    for lost in replies.iter().filter(|r| r.status != 200) {
        assert_eq!((lost.status, lost.text()), (409, "Exists".to_owned()));
    }
    let upload = parse_upload(&won[0].text());
    assert_eq!(w.upload(&upload, None, b"bytes").await.text(), "Stored");
    // Finalizes racing each other: one commits, the others are told it was committed.
    let finalize = || w.finalize("main", "race", 5);
    let all = tokio::join!(finalize(), finalize(), finalize());
    let answers: Vec<String> = [all.0, all.1, all.2].iter().map(Reply::text).collect();
    assert_eq!(
        answers
            .iter()
            .filter(|t| t.starts_with("Committed"))
            .count(),
        1,
        "{answers:?}"
    );
    for answer in answers.iter().filter(|t| !t.starts_with("Committed")) {
        assert!(
            ["Exists", "Gone(Committed)"].contains(&answer.as_str()),
            "{answers:?}"
        );
    }
    let got = w.download(&record("refs/heads/main", "race"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), b"bytes");
    w.stop().await;
}

#[tokio::test]
async fn a_reservation_is_refused_while_uploads_in_progress_hold_their_cap() {
    let captured = crate::tests::Captured::default();
    let writer = captured.clone();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let w = Write::capped(UploadsCap {
        cache: Some(150),
        repository: Some(100),
    })
    .await;
    // Repository 1's upload in progress holds its cap: its next save is refused, with a 200
    // and the reason (the Actions protocol's `ok: false`), never a retryable status.
    let first = w.reserve("main", "first").await;
    assert_eq!(
        w.upload(&first, Some("AA"), &bytes(1, 100)).await.text(),
        "Stored"
    );
    let refused = w.call("main", "/reserve?version=v1&key=second").await;
    assert_eq!(refused.status, 200);
    assert!(
        refused.text().starts_with(
            "Refused(\"this repository's uploads in progress hold 100 bytes, at their cap of 100"
        ),
        "{}",
        refused.text()
    );
    // Another repository is under its own cap, until the cache's is reached.
    let other = w.reserve("other", "third").await;
    assert_eq!(w.upload(&other, None, &bytes(2, 60)).await.text(), "Stored");
    let over = w.call("other", "/reserve?version=v1&key=fourth").await;
    assert!(
        over.text().starts_with(
            "Refused(\"this cache's uploads in progress hold 160 bytes, at their cap of 150"
        ),
        "{}",
        over.text()
    );
    assert_eq!((w.refused("repository"), w.refused("cache")), (1, 1));
    // A finished upload holds nothing, and an abandoned one nothing once it expires.
    assert_eq!(w.assemble(&first, "AA").await.text(), "Stored");
    assert_eq!(w.finalize("main", "first", 100).await.status, 200);
    w.age(&format!("p/2/{}/whole", other.id), Duration::from_mins(61))
        .await;
    w.reserve("main", "second").await;
    w.reserve("other", "fourth").await;

    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let warnings: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("an Actions cache reservation is refused"))
        .collect();
    assert_eq!(warnings.len(), 2, "{warnings:#?}");
    for field in [
        "\"level\":\"WARN\"",
        "\"cache\":\"actions\"",
        "\"repository\":\"1\"",
        "\"key\":\"second\"",
        "\"over\":\"repository\"",
        "\"held\":100",
        "\"limit\":100",
    ] {
        assert!(warnings[0].contains(field), "{field} in {}", warnings[0]);
    }
    assert!(
        warnings[1].contains("\"over\":\"cache\""),
        "{}",
        warnings[1]
    );
    w.stop().await;
}

#[tokio::test]
async fn a_block_to_a_gone_upload_is_read_whole_before_its_404_on_a_connection_kept() {
    let w = Write::new().await;
    let upload = w.reserve("main", "late").await;
    assert_eq!(
        w.upload(&upload, Some("AA"), b"first").await.text(),
        "Stored"
    );
    w.age("r/1/v1/refs%2Fheads%2Fmain/late", Duration::from_mins(61))
        .await;
    // One connection: a block as large as the limit allows, in many frames, to an upload that
    // expired; then another request on the same connection.
    let stream = TcpStream::connect(w.address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let path = format!(
        "/upload?{}&id={}&block=Ag",
        record_query(&upload.record),
        upload.id
    );
    let block = bytes(3, usize::try_from(LIMIT).unwrap());
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&sent);
    let chunks: Vec<Bytes> = block.chunks(16 << 10).map(Bytes::copy_from_slice).collect();
    let frames = chunks.into_iter().inspect(move |chunk| {
        counted.fetch_add(chunk.len(), std::sync::atomic::Ordering::Relaxed);
    });
    let response = sender
        .send_request(
            http::Request::builder()
                .method("PUT")
                .uri(&path)
                .header("host", "cache.test")
                .body(StreamBody::new(Counted(Box::new(frames))))
                .unwrap(),
        )
        .await
        .expect("the 404, not a connection closed while the block was sent");
    let reply = Reply::read(response).await;
    assert_eq!(
        (reply.status, reply.text()),
        (404, "Gone(Expired)".to_owned())
    );
    assert_eq!(
        sent.load(std::sync::atomic::Ordering::Relaxed),
        block.len(),
        "the whole block was taken before the answer"
    );
    sender.ready().await.expect("the connection is kept");
    let again = sender
        .send_request(
            http::Request::builder()
                .method("PUT")
                .uri(&path)
                .header("host", "cache.test")
                .body(StreamBody::new(Counted(Box::new(std::iter::once(
                    Bytes::from_static(b"x"),
                )))))
                .unwrap(),
        )
        .await
        .expect("a second request on the connection");
    assert_eq!(Reply::read(again).await.status, 404);
    w.stop().await;
}

/// Chunks from an iterator as body frames, each from its own poll.
struct Counted(Box<dyn Iterator<Item = Bytes> + Send>);

impl cachedaddy_api::Stream for Counted {
    type Item = std::result::Result<Frame<Bytes>, std::convert::Infallible>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.next().map(|chunk| Ok(Frame::data(chunk))))
    }
}
