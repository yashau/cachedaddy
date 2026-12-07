//! The admin listener's endpoints: the health and readiness probes (readiness asks the blob
//! store), the stats API, and the metrics under their Prometheus names.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cachedaddy_api::{BoxFuture, CacheName, Error, Result};

use super::{PlanStub, admin, caches, get, local, prefixes, send, start};
use crate::settings::Listener;
use crate::{Inherited, Metrics, RouteTable, Server, Spec};

#[tokio::test]
async fn health_endpoints() {
    let (server, _) = start(Listener::new(local())).await;
    let admin = server.admin_address();
    for path in ["/livez", "/readyz", "/startupz"] {
        let reply = send(admin, &get("localhost", path)).await;
        assert_eq!(reply.status, 200, "{path}: {reply:?}");
        assert_eq!(reply.body, "ok\n");
    }
    assert_eq!(send(admin, &get("localhost", "/nope")).await.status, 404);
    let post = b"POST /livez HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    assert_eq!(send(admin, post).await.status, 405);
    server.health().set_draining();
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 503);
    assert_eq!(send(admin, &get("localhost", "/livez")).await.status, 200);
}

/// Requests reach the stats history from the router, with their cache, group and named client,
/// and the admin listener serves it as JSON, flushed or not.
#[tokio::test]
async fn the_stats_api_counts_routed_requests() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn cachedaddy_api::MetadataStore> = Arc::new(
        cachedaddy_meta_redb::RedbMetadataStore::open(
            dir.path().join("meta.redb"),
            cachedaddy_api::ByteSize(1 << 20),
        )
        .await
        .unwrap(),
    );
    let metrics = Arc::new(Metrics::new().unwrap());
    let mut settings = crate::settings::Stats::default();
    settings
        .clients
        .insert("local".to_owned(), prefixes(&["127.0.0.0/8"]));
    let stats = crate::Stats::new(
        &metrics,
        Arc::clone(&store),
        settings,
        vec![(CacheName::new("npm").unwrap(), "echo".to_owned())],
        Arc::new(crate::SystemClock),
    );
    let server = Server::start(
        Spec {
            listeners: vec![Listener::new(local())],
            admin: admin(),
            admin_auth: Vec::new(),
            routes: RouteTable::new(caches()).unwrap(),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::clone(&metrics),
        Inherited::default(),
    )
    .unwrap();
    let address = server.addresses().await[0];
    let admin = server.admin_address();
    for path in ["/lodash/-/lodash-4.tgz", "/lodash", "/react"] {
        assert_eq!(
            send(address, &get("npm.example.org", path)).await.status,
            501
        );
    }
    let mut tries = 0;
    let top = loop {
        // The record is written when the response body ends, just after the client has it.
        let reply = send(admin, &get("localhost", "/stats/top?cache=npm")).await;
        assert_eq!(reply.status, 200, "{reply:?}");
        assert!(
            reply.head.contains("content-type: application/json"),
            "{reply:?}"
        );
        let top: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
        tries += 1;
        if top["items"][1]["requests"] == 1 || tries == 50 {
            break top;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(top["items"][0]["name"], "lodash");
    assert_eq!(top["items"][0]["requests"], 2);
    assert_eq!(top["items"][0]["errors"], 2, "the stub answers 501");
    assert_eq!(top["items"][1]["name"], "react");
    stats.flush().await.unwrap();
    let reply = send(admin, &get("localhost", "/stats")).await;
    let summary: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(summary["caches"][0]["cache"], "npm");
    assert_eq!(summary["caches"][0]["24h"]["requests"], 3, "{summary}");
    assert!(
        summary["caches"][0]["24h"]["bytes_served"]
            .as_u64()
            .unwrap()
            > 0
    );
    let reply = send(admin, &get("localhost", "/stats?period=hour&client=local")).await;
    let series: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(series["points"][23]["requests"], 3, "{series}");
    for (path, status) in [
        ("/stats?cache=npm", 400),
        ("/stats/top?bogus=1", 400),
        ("/stats?period=hour&from=%zz", 400),
        ("/stats/top?by=package", 400),
    ] {
        let reply = send(admin, &get("localhost", path)).await;
        assert_eq!(reply.status, status, "{path}: {reply:?}");
        let error: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
        assert!(error["error"].is_string(), "{path}: {reply:?}");
    }
    server.shutdown(Duration::from_secs(1)).await;
}

/// Without a stats history, the stats API says so.
#[tokio::test]
async fn the_stats_api_needs_a_history() {
    let (server, _) = start(Listener::new(local())).await;
    let reply = send(server.admin_address(), &get("localhost", "/stats")).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    assert!(reply.body.contains("not running"), "{reply:?}");
}

/// A blob store whose probe answers as a test sets it: fine, failing, or never.
#[derive(Debug, Default)]
struct Probed {
    /// 0: answers, 1: fails, 2: hangs.
    state: AtomicUsize,
}

impl cachedaddy_api::BlobStore for Probed {
    fn put(
        &self,
        _: cachedaddy_api::Digest,
        _: u64,
        _: cachedaddy_api::ByteStream,
    ) -> BoxFuture<'_, Result<()>> {
        unimplemented!("only the probe is used")
    }

    fn get(
        &self,
        _: cachedaddy_api::Digest,
        _: cachedaddy_api::ByteRange,
    ) -> BoxFuture<'_, Result<cachedaddy_api::ByteStream>> {
        unimplemented!("only the probe is used")
    }

    fn head(&self, _: cachedaddy_api::Digest) -> BoxFuture<'_, Result<Option<u64>>> {
        unimplemented!("only the probe is used")
    }

    fn delete(&self, _: cachedaddy_api::Digest) -> BoxFuture<'_, Result<()>> {
        unimplemented!("only the probe is used")
    }

    fn list(&self, _: String) -> cachedaddy_api::BoxStream<'_, Result<cachedaddy_api::Digest>> {
        unimplemented!("only the probe is used")
    }

    fn probe(&self) -> BoxFuture<'_, Result<()>> {
        let state = self.state.load(Ordering::SeqCst);
        Box::pin(async move {
            match state {
                0 => Ok(()),
                1 => Err(Error::Unavailable("the bucket is gone".to_owned())),
                _ => std::future::pending().await,
            }
        })
    }
}

#[tokio::test]
async fn readiness_needs_the_blob_store_to_answer_its_probe() {
    let (server, _) = start(Listener::new(local())).await;
    let admin = server.admin_address();
    let blob = Arc::new(Probed::default());
    server.health().probe_blob(Arc::clone(&blob) as _);
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 200);

    blob.state.store(1, Ordering::SeqCst);
    let reply = send(admin, &get("localhost", "/readyz")).await;
    assert_eq!(reply.status, 503, "{reply:?}");
    assert_eq!(reply.body, "not ready\n");
    // Liveness and startup are the process's own; the store does not change them.
    assert_eq!(send(admin, &get("localhost", "/livez")).await.status, 200);
    assert_eq!(
        send(admin, &get("localhost", "/startupz")).await.status,
        200
    );

    blob.state.store(2, Ordering::SeqCst);
    let started = std::time::Instant::now();
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 503);
    let waited = started.elapsed();
    assert!(
        waited >= crate::admin::PROBE_TIMEOUT && waited < crate::admin::PROBE_TIMEOUT * 3,
        "a hung probe answered after {waited:?}"
    );

    blob.state.store(0, Ordering::SeqCst);
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 200);
}

/// A metadata store on a server, whose probe answers as a test sets it (0: answers, 1: fails,
/// 2: hangs), and whose condition follows its probes, as the PostgreSQL store's does.
#[derive(Debug, Default)]
struct ProbedMetadata {
    state: AtomicUsize,
    out: std::sync::atomic::AtomicBool,
}

macro_rules! only_the_probe {
    ($($name:ident($($arg:ty),*) -> $out:ty;)*) => {
        $(fn $name(&self, $(_: $arg),*) -> $out { unimplemented!("only the probe is used") })*
    };
}

impl cachedaddy_api::EvictionView for ProbedMetadata {
    only_the_probe! {
        cache_size(CacheName) -> BoxFuture<'_, Result<u64>>;
        total_size() -> BoxFuture<'_, Result<u64>>;
        orphaned_size() -> BoxFuture<'_, Result<u64>>;
        entries_by_last_used(CacheName) -> cachedaddy_api::BoxStream<'_, Result<cachedaddy_api::EntrySummary>>;
        blobs_by_last_used() -> cachedaddy_api::BoxStream<'_, Result<cachedaddy_api::BlobSummary>>;
        blob_caches(cachedaddy_api::Digest) -> BoxFuture<'_, Result<Vec<CacheName>>>;
    }
}

impl cachedaddy_api::MetadataStore for ProbedMetadata {
    only_the_probe! {
        get_entry(cachedaddy_api::EntryKey) -> BoxFuture<'_, Result<Option<cachedaddy_api::Entry>>>;
        put_entry(cachedaddy_api::EntryKey, cachedaddy_api::Entry) -> BoxFuture<'_, Result<()>>;
        insert_entry(cachedaddy_api::EntryKey, cachedaddy_api::Entry) -> BoxFuture<'_, Result<bool>>;
        entries_with_prefix(CacheName, String) -> cachedaddy_api::BoxStream<'_, Result<(cachedaddy_api::CacheKey, cachedaddy_api::Entry)>>;
        touch(Vec<cachedaddy_api::Touch>) -> BoxFuture<'_, Result<()>>;
        evict(cachedaddy_api::Victims, std::time::SystemTime) -> BoxFuture<'_, Result<Vec<cachedaddy_api::EntryKey>>>;
        orphans(std::time::SystemTime) -> cachedaddy_api::BoxStream<'_, Result<cachedaddy_api::Orphan>>;
        forget_orphan(cachedaddy_api::Digest) -> BoxFuture<'_, Result<bool>>;
        known_blobs(Vec<cachedaddy_api::Digest>) -> BoxFuture<'_, Result<Vec<bool>>>;
        adopt_orphans(Vec<(cachedaddy_api::Digest, u64)>, std::time::SystemTime) -> BoxFuture<'_, Result<u64>>;
        state(String) -> BoxFuture<'_, Result<Option<cachedaddy_api::Bytes>>>;
        put_state(String, cachedaddy_api::Bytes) -> BoxFuture<'_, Result<()>>;
        add_stats(cachedaddy_api::StatsFlush) -> BoxFuture<'_, Result<()>>;
        stats(cachedaddy_api::StatsQuery) -> BoxFuture<'_, Result<Vec<cachedaddy_api::StatsRow>>>;
        prune_stats(std::time::SystemTime, std::time::SystemTime) -> BoxFuture<'_, Result<u64>>;
        cache_objects(CacheName) -> BoxFuture<'_, Result<u64>>;
        top_groups(Option<CacheName>, cachedaddy_api::UsageOrder, usize) -> BoxFuture<'_, Result<Vec<cachedaddy_api::GroupUsage>>>;
        group_usage(Vec<(CacheName, String)>) -> BoxFuture<'_, Result<Vec<cachedaddy_api::GroupUsage>>>;
    }

    fn probe(&self) -> BoxFuture<'_, Result<()>> {
        let state = self.state.load(Ordering::SeqCst);
        Box::pin(async move {
            match state {
                0 => {
                    self.out.store(false, Ordering::SeqCst);
                    Ok(())
                }
                1 => {
                    self.out.store(true, Ordering::SeqCst);
                    Err(Error::Unavailable("the server is gone".to_owned()))
                }
                _ => std::future::pending().await,
            }
        })
    }

    fn condition(&self) -> cachedaddy_api::MetadataCondition {
        cachedaddy_api::MetadataCondition {
            in_service: !self.out.load(Ordering::SeqCst),
            ..cachedaddy_api::MetadataCondition::default()
        }
    }
}

/// A metadata store on a server that cannot be reached is not ready, whether its probe fails
/// or hangs, and is ready again on its own once the server answers: no failed write needed.
#[tokio::test]
async fn readiness_needs_the_metadata_store_to_answer_its_probe() {
    let (server, _) = start(Listener::new(local())).await;
    let admin = server.admin_address();
    let metadata = Arc::new(ProbedMetadata::default());
    server.health().probe_metadata(Arc::clone(&metadata) as _);
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 200);

    metadata.state.store(1, Ordering::SeqCst);
    let reply = send(admin, &get("localhost", "/readyz")).await;
    assert_eq!(reply.status, 503, "{reply:?}");
    assert_eq!(send(admin, &get("localhost", "/livez")).await.status, 200);

    metadata.state.store(2, Ordering::SeqCst);
    let started = std::time::Instant::now();
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 503);
    assert!(started.elapsed() < crate::admin::PROBE_TIMEOUT * 3);

    metadata.state.store(0, Ordering::SeqCst);
    assert_eq!(send(admin, &get("localhost", "/readyz")).await.status, 200);
}

#[tokio::test]
async fn metrics_use_the_prometheus_names() {
    let (server, address) = start(Listener::new(local())).await;
    assert_eq!(
        send(address, &get("npm.example.org", "/x")).await.status,
        501
    );
    assert_eq!(
        send(address, &get("unknown.example.org", "/x"))
            .await
            .status,
        404
    );
    let admin = server.admin_address();
    let mut text = String::new();
    // The point is recorded when the response body ends, just after the client has it.
    for _ in 0..50 {
        text = send(admin, &get("localhost", "/metrics")).await.body;
        if text.contains("http_response_status_code=\"404\"") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        text.contains("# TYPE http_server_request_duration_seconds histogram"),
        "{text}"
    );
    let routed = text
        .lines()
        .find(|line| {
            line.starts_with("http_server_request_duration_seconds_count{")
                && line.contains("http_response_status_code=\"501\"")
        })
        .unwrap_or_else(|| panic!("no routed request in {text}"));
    for attribute in [
        "cache=\"npm\"",
        "ecosystem=\"echo\"",
        "http_request_method=\"GET\"",
        "network_protocol_version=\"1.1\"",
        "server_address=\"npm.example.org\"",
        "url_scheme=\"http\"",
        "error_type=\"501\"",
    ] {
        assert!(
            routed.contains(attribute),
            "{attribute} missing from {routed}"
        );
    }
    let unrouted = text
        .lines()
        .find(|line| {
            line.starts_with("http_server_request_duration_seconds_count{")
                && line.contains("http_response_status_code=\"404\"")
        })
        .unwrap_or_else(|| panic!("no 404 in {text}"));
    assert!(!unrouted.contains("server_address"), "{unrouted}");
    assert!(text.contains("le=\"0.005\""), "{text}");
    #[cfg(target_os = "linux")]
    assert!(text.contains("process_resident_memory_bytes"), "{text}");
}
