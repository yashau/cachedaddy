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

mod cap;
mod expiry;
mod restore;
mod stats;
mod tokens;
mod upload;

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
            stats_type: None,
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
            http_version: None,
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

    async fn assemble(&self, upload: &Upload, blocks: &str) -> Reply {
        let path = format!(
            "/assemble?{}&id={}&blocks={blocks}",
            record_query(&upload.record),
            upload.id
        );
        self.send("PUT", &path, &[], Vec::new()).await
    }
}
