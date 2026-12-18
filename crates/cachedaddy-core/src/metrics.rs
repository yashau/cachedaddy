//! Metrics: OpenTelemetry instruments, read by Prometheus on `/metrics` (R35, R36).
//!
//! Instruments are created through one OpenTelemetry meter, so the OTLP exporter can later read
//! the same instruments. `/metrics` is opentelemetry-prometheus's translation of them, which
//! follows the standard OpenTelemetry-to-Prometheus rules: dots become underscores, the unit is
//! suffixed and counters end in `_total` (`http.server.request.duration` in `s` is
//! `http_server_request_duration_seconds`). Process metrics (`process_*`) come from the
//! Prometheus client's process collector in the same registry.

use std::fmt;
use std::sync::Arc;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Gauge, Histogram, Meter, MeterProvider as _};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use prometheus::{Encoder as _, TextEncoder};

use crate::stats::Accumulator;

mod bound;
mod tally;

pub(crate) use bound::{Durations, Point};
pub use tally::TallySlot;
pub(crate) use tally::{Count, Tallies};

/// The bucket boundaries of request durations, in seconds: OpenTelemetry's recommended ones for
/// `http.server.request.duration`, then longer ones for big downloads.
const DURATION_BUCKETS: [f64; 18] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0, 30.0, 60.0,
    300.0, 1800.0,
];

/// The process's metrics.
pub struct Metrics {
    registry: prometheus::Registry,
    provider: SdkMeterProvider,
    meter: Meter,
    request_duration: Durations,
    pub(crate) cache: CacheMetrics,
    pub(crate) eviction: EvictionMetrics,
    /// The stats history's counts (R38), added to where the instruments are (see `stats`).
    pub(crate) stats: Arc<Accumulator>,
}

/// The fetcher's instruments, by area, each recorded with `cache` and `ecosystem` attributes (and
/// the ones each names), plus the stats history's accumulator.
#[derive(Debug, Clone)]
pub(crate) struct CacheMetrics {
    /// How requests were answered: from storage, fetched, revalidated, joined.
    pub(crate) requests: RequestMetrics,
    /// Upstream calls: their durations, bytes, holds and refused bodies.
    pub(crate) upstream: UpstreamMetrics,
    /// What the fetcher writes: full disks, coded variants.
    pub(crate) storage: StorageMetrics,
    /// What a cache's policies held back: its minimum release age and denylist.
    pub(crate) policy: PolicyMetrics,
    /// Streaming between replicas.
    pub(crate) replica: ReplicaMetrics,
    /// `cachedaddy.auth`: requests to a cache with auth schemes, by `result`: `allowed` (with
    /// the `principal`, a name from the configuration), `missing` (no credential; answered with
    /// the challenge), `refused` or `limited` (the address out of refusals).
    pub(crate) auth: Counter<u64>,
    /// The Actions cache's uploads.
    pub(crate) actions: ActionsMetrics,
    /// The stats history's counts: upstream bytes and failed calls.
    pub(crate) stats: Arc<Accumulator>,
}

/// How requests were answered: from storage, fetched, revalidated, joined.
#[derive(Debug, Clone)]
pub(crate) struct RequestMetrics {
    /// A client request's counts, by [`Count`], per thread (see `tally`):
    /// - `cachedaddy.hits`: served from storage while fresh.
    /// - `cachedaddy.misses`: fetched upstream with nothing usable stored.
    /// - `cachedaddy.revalidations`: a stale entry asked upstream again.
    /// - `cachedaddy.not_modified`: revalidations answered 304, the entry renewed.
    /// - `cachedaddy.stale`: a stale copy served because upstream failed (R19).
    /// - `cachedaddy.revalidate_timeouts`: a stale copy served because its revalidation took
    ///   longer than the cache's `revalidate_timeout` (the revalidation goes on).
    /// - `cachedaddy.coalesced`: requests that joined another request's fetch (R25).
    /// - `cachedaddy.negative_hits`: answered from a remembered upstream 404 or 410.
    /// - `cachedaddy.bytes_served`: response body bytes sent to a cache's clients.
    pub(crate) tallies: Arc<Tallies>,
    /// `cachedaddy.lookups`: documents the cache read for another request, by `kind`
    /// (`dependency`, `release_time`, `checksum`) and `result` (`hit`, `miss`, `coalesced`,
    /// `negative`, `stale`, `revalidation`, `not_modified`, `revalidate_timeout`); never in the
    /// counters above, which count clients' requests.
    pub(crate) lookups: Counter<u64>,
}

/// Upstream calls: their durations, bytes, holds and refused bodies.
#[derive(Debug, Clone)]
pub(crate) struct UpstreamMetrics {
    /// `http.client.request.duration`: each upstream call, to its response head, or for a body
    /// that is fetched, to its end.
    pub(crate) client_duration: Histogram<f64>,
    /// `cachedaddy.upstream_bytes`: body bytes received from upstreams.
    pub(crate) upstream_bytes: Counter<u64>,
    /// `cachedaddy.upstream.holds`: holds started on an upstream origin, by `cache`, `origin`,
    /// `status` and `cause`: `status` for a refusal (429, a 503 with `Retry-After`, a 403 that
    /// is a rate limit), `headers` for an answer whose rate-limit fields said nothing was left.
    pub(crate) holds: Counter<u64>,
    /// `cachedaddy.upstream.rate_limit.remaining`: the requests an upstream origin has left, by
    /// `cache`, `origin` and `source`: `headers` as its last answer's rate-limit fields said,
    /// `budget` as the cache's request budget for it counts.
    pub(crate) remaining: Gauge<u64>,
    /// `cachedaddy.upstream.budget_spent`: requests not sent upstream because the request
    /// budget for the origin was spent (by its figures, or by the upstream's own rate-limit
    /// fields while they decide), by `cache` and `origin`; each was answered as if the origin
    /// were held.
    pub(crate) budget_spent: Counter<u64>,
    /// `cachedaddy.held`: requests answered 503 with `Retry-After` because every upstream of
    /// their plan was held and nothing stale could be served.
    pub(crate) held: Counter<u64>,
    /// `cachedaddy.verification_failures`: fetched bodies refused for a wrong digest or size.
    pub(crate) verification_failures: Counter<u64>,
    /// `cachedaddy.upstream.redirects_refused`: upstream redirects refused because their host
    /// is not one the cache may reach (`fetch.redirect_hosts`); the host is in the warning, not
    /// an attribute, since upstream chooses it.
    pub(crate) redirects_refused: Counter<u64>,
    /// `cachedaddy.forwarded`: requests sent upstream with the client's own credential (the
    /// Actions cache's artifact calls), by `cache` and `result`: `answered` (with the upstream's
    /// `status`), `unreachable` (answered 502) or `failed_fast` (answered 503 at once, the
    /// upstream having been unreachable a moment before).
    pub(crate) forwarded: Counter<u64>,
}

/// What the fetcher writes: full disks, coded variants.
#[derive(Debug, Clone)]
pub(crate) struct StorageMetrics {
    /// `cachedaddy.disk_full`: writes that found the disk full, by `stage` (`spool` or
    /// `blob`, each failing its fetch's commit and waking the evictor; or `metadata`, a record
    /// the metadata store refused for want of room, which wakes nothing).
    pub(crate) disk_full: Counter<u64>,
    /// `cachedaddy.writes_refused`: writes refused before they started, for want of room on the
    /// disk above the evictor's free-space mark, by `stage` (`spool` or `blob`); see
    /// `fetch::room`.
    pub(crate) writes_refused: Counter<u64>,
    /// `cachedaddy.writes_abandoned`: writes under way stopped because the disk fell below its
    /// free-space floor (`[eviction] free_space_min`), their partial files removed, by `stage`
    /// (`spool` or `blob`).
    pub(crate) writes_abandoned: Counter<u64>,
    /// `cachedaddy.passed_uncached`: misses passed through to their clients uncached while
    /// admission was closed for want of room, by `cache` and `ecosystem`.
    pub(crate) passed_uncached: Counter<u64>,
    /// `cachedaddy.variants`: coded variants of a compressible document derived and stored, by
    /// `coding` (`zstd`, `br`, `gzip`).
    pub(crate) variants: Counter<u64>,
}

/// The Actions cache's uploads.
#[derive(Debug, Clone)]
pub(crate) struct ActionsMetrics {
    /// `cachedaddy.actions.uploads_gone`: requests to an upload that was not there, by `cache`
    /// and `reason`: `committed` (finalized already), `replaced` (it expired unused and another
    /// save took its record), `expired` (unused past its time to live, removed, or never
    /// reserved) or `incomplete` (finalized with nothing uploaded). Each is also logged at WARN.
    pub(crate) uploads_gone: Counter<u64>,
    /// `cachedaddy.actions.reservations_refused`: reservations refused while uploads in
    /// progress held their cap, by `cache` and `reason`: `repository` (the repository's) or
    /// `cache` (the cache's). Each is also logged at WARN.
    pub(crate) reservations_refused: Counter<u64>,
    /// `cachedaddy.actions.saves`: saves committed (a finalize that made its entry), by `cache`.
    pub(crate) saves: Counter<u64>,
    /// `cachedaddy.actions.saved_bytes`: the bytes of the entries saves committed, by `cache`.
    pub(crate) saved_bytes: Counter<u64>,
}

impl ActionsMetrics {
    fn new(meter: &Meter) -> Self {
        Self {
            uploads_gone: counter(
                meter,
                "cachedaddy.actions.uploads_gone",
                "Requests to an Actions cache upload that was not there, by reason.",
            ),
            reservations_refused: counter(
                meter,
                "cachedaddy.actions.reservations_refused",
                "Actions cache reservations refused while uploads in progress held their cap.",
            ),
            saves: counter(
                meter,
                "cachedaddy.actions.saves",
                "Actions cache saves committed.",
            ),
            saved_bytes: bytes(
                meter,
                "cachedaddy.actions.saved_bytes",
                "Bytes of the Actions cache entries saves committed.",
            ),
        }
    }

    /// Counts a save `cache` committed, of `size` bytes.
    pub(crate) fn saved(&self, cache: &str, size: u64) {
        let attributes = [KeyValue::new("cache", cache.to_owned())];
        self.saves.add(1, &attributes);
        self.saved_bytes.add(size, &attributes);
    }
}

/// What a cache's policies held back: its minimum release age and denylist.
#[derive(Debug, Clone)]
pub(crate) struct PolicyMetrics {
    /// `cachedaddy.min_age.withheld`: what a minimum release age held back, by `what`
    /// (`version`: left out of a listing, counted when the filtered listing is made; `artefact`:
    /// a download refused; `listing`: a document naming only a held version refused) and `mode`
    /// (`enforce`, or `report` for what it would have held).
    pub(crate) withheld: Counter<u64>,
    /// `cachedaddy.denied`: what a cache's denylist held back, by `what`, as
    /// `cachedaddy.min_age.withheld` counts it.
    pub(crate) denied: Counter<u64>,
}

/// Streaming between replicas.
#[derive(Debug, Clone)]
pub(crate) struct ReplicaMetrics {
    /// `cachedaddy.replica.streams`: fetches another replica led, streamed from its internal
    /// endpoint while in flight, by `result`: `complete` (verified) or `cut` (the stream broke
    /// off or failed verification; the clients' bodies were cut).
    pub(crate) streams: Counter<u64>,
    /// `cachedaddy.replica.fallbacks`: fetches another replica led that waited for its commit
    /// instead of streaming, by `reason`: `no_endpoint`, `unreachable`, `refused`,
    /// `not_in_flight` or `lease_ended`.
    pub(crate) fallbacks: Counter<u64>,
    /// `cachedaddy.replica.refusals`: requests the internal listener refused, by `reason`:
    /// `malformed`, `signature`, `expired`, `replayed` or `busy`.
    pub(crate) refusals: Counter<u64>,
}

/// The evictor's instruments.
#[derive(Debug, Clone)]
pub(crate) struct EvictionMetrics {
    /// `cachedaddy.evictions`: entries dropped, by `cache`, `ecosystem` and `reason` (the
    /// policy: `idle-age`, `max-size`, `repository-size`, `budget`; or `disk-full`,
    /// `missing-blob`, `purge`).
    pub(crate) evictions: Counter<u64>,
    /// `cachedaddy.storage.used`: bytes stored, per `cache` (each blob it refers to once, in
    /// full even when shared) and, without a `cache` attribute, in total (each blob once,
    /// orphans included until deleted).
    pub(crate) storage_used: Gauge<u64>,
    /// `cachedaddy.orphans.pending`: bytes of blobs no entry refers to, waiting out the grace
    /// period before the sweep deletes them.
    pub(crate) orphans_pending: Gauge<u64>,
    /// `cachedaddy.orphans.deleted`: blobs the sweep deleted.
    pub(crate) orphans_deleted: Counter<u64>,
    /// `cachedaddy.orphans.early_sweeps`: sweeps that deleted orphans before their full grace,
    /// the blob store being short of room, by `trigger`: `free-space` (below
    /// `free_space_low`) or `disk-full` (a write found the disk full).
    pub(crate) early_sweeps: Counter<u64>,
    /// `cachedaddy.orphans.deleted_early`: bytes of orphans deleted before their full grace.
    pub(crate) deleted_early: Counter<u64>,
    /// `cachedaddy.admission.closed`: times admission closed for want of room on the blob
    /// store's disk (each an episode: no write starts and misses pass through uncached until
    /// the room is back above `free_space_low`).
    pub(crate) admission_closed: Counter<u64>,
    /// `cachedaddy.orphans.grace`: the grace in effect at the last sweep, in seconds: the
    /// configured one, or, after an early sweep, the age of the youngest orphan it deleted
    /// (never under `orphan_grace_min`).
    pub(crate) orphan_grace: Gauge<f64>,
    /// `cachedaddy.reconciled`: what startup reconciliation found, by `result`:
    /// `stray-blob` (an object no record names, adopted as an orphan) or `missing-blob` (a
    /// record whose object is gone; its entries are dropped).
    pub(crate) reconciled: Counter<u64>,
    /// The stats history's counts: evictions.
    pub(crate) stats: Arc<Accumulator>,
}

impl EvictionMetrics {
    fn new(meter: &Meter, stats: Arc<Accumulator>) -> Self {
        Self {
            stats,
            evictions: meter
                .u64_counter("cachedaddy.evictions")
                .with_description("Entries evicted.")
                .build(),
            storage_used: meter
                .u64_gauge("cachedaddy.storage.used")
                .with_unit("By")
                .with_description("Bytes stored, per cache and in total.")
                .build(),
            orphans_pending: meter
                .u64_gauge("cachedaddy.orphans.pending")
                .with_unit("By")
                .with_description("Bytes of unreferenced blobs waiting to be deleted.")
                .build(),
            orphans_deleted: meter
                .u64_counter("cachedaddy.orphans.deleted")
                .with_description("Unreferenced blobs deleted after the grace period.")
                .build(),
            early_sweeps: counter(
                meter,
                "cachedaddy.orphans.early_sweeps",
                "Sweeps that deleted unreferenced blobs early, the blob store being short of room.",
            ),
            deleted_early: bytes(
                meter,
                "cachedaddy.orphans.deleted_early",
                "Bytes of unreferenced blobs deleted before their full grace period.",
            ),
            admission_closed: counter(
                meter,
                "cachedaddy.admission.closed",
                "Times admission closed for want of room on the blob store's disk.",
            ),
            orphan_grace: meter
                .f64_gauge("cachedaddy.orphans.grace")
                .with_unit("s")
                .with_description("The orphan grace period in effect at the last sweep.")
                .build(),
            reconciled: meter
                .u64_counter("cachedaddy.reconciled")
                .with_description("Blobs startup reconciliation adopted or found missing.")
                .build(),
        }
    }
}

/// A counter of `name`.
fn counter(meter: &Meter, name: &'static str, description: &'static str) -> Counter<u64> {
    meter
        .u64_counter(name)
        .with_description(description)
        .build()
}

/// A counter of `name`, in bytes.
fn bytes(meter: &Meter, name: &'static str, description: &'static str) -> Counter<u64> {
    meter
        .u64_counter(name)
        .with_unit("By")
        .with_description(description)
        .build()
}

impl CacheMetrics {
    fn new(meter: &Meter, stats: Arc<Accumulator>) -> Self {
        Self {
            requests: RequestMetrics::new(meter),
            upstream: UpstreamMetrics::new(meter),
            storage: StorageMetrics::new(meter),
            policy: PolicyMetrics::new(meter),
            replica: ReplicaMetrics::new(meter),
            actions: ActionsMetrics::new(meter),
            auth: counter(
                meter,
                "cachedaddy.auth",
                "Requests to caches that need credentials, by result and principal.",
            ),
            stats,
        }
    }
}

impl RequestMetrics {
    fn new(meter: &Meter) -> Self {
        Self {
            tallies: Tallies::new(meter),
            lookups: counter(
                meter,
                "cachedaddy.lookups",
                "Documents read for other requests (dependencies, release times, checksums).",
            ),
        }
    }
}

impl UpstreamMetrics {
    fn new(meter: &Meter) -> Self {
        Self {
            client_duration: meter
                .f64_histogram("http.client.request.duration")
                .with_unit("s")
                .with_description("Duration of HTTP client requests.")
                .with_boundaries(DURATION_BUCKETS.to_vec())
                .build(),
            upstream_bytes: bytes(
                meter,
                "cachedaddy.upstream_bytes",
                "Body bytes received from upstreams.",
            ),
            holds: counter(
                meter,
                "cachedaddy.upstream.holds",
                "Holds started on upstream origins that asked the cache to slow down or said \
                 their rate limit was spent.",
            ),
            remaining: meter
                .u64_gauge("cachedaddy.upstream.rate_limit.remaining")
                .with_description(
                    "Requests an upstream origin has left, by its rate-limit fields or the \
                     cache's budget.",
                )
                .build(),
            budget_spent: counter(
                meter,
                "cachedaddy.upstream.budget_spent",
                "Requests not sent upstream because the request budget was spent.",
            ),
            held: counter(
                meter,
                "cachedaddy.held",
                "Requests answered 503 because their upstreams were held.",
            ),
            verification_failures: counter(
                meter,
                "cachedaddy.verification_failures",
                "Fetched bodies refused for a wrong digest or size.",
            ),
            redirects_refused: counter(
                meter,
                "cachedaddy.upstream.redirects_refused",
                "Upstream redirects refused for a host not in fetch.redirect_hosts.",
            ),
            forwarded: counter(
                meter,
                "cachedaddy.forwarded",
                "Requests forwarded upstream with the client's own credential, by result.",
            ),
        }
    }
}

impl StorageMetrics {
    fn new(meter: &Meter) -> Self {
        Self {
            disk_full: counter(
                meter,
                "cachedaddy.disk_full",
                "Writes that found the disk full.",
            ),
            writes_refused: counter(
                meter,
                "cachedaddy.writes_refused",
                "Writes refused before they started, for want of room on the disk.",
            ),
            writes_abandoned: counter(
                meter,
                "cachedaddy.writes_abandoned",
                "Writes under way stopped at the disk's free-space floor.",
            ),
            passed_uncached: counter(
                meter,
                "cachedaddy.passed_uncached",
                "Misses passed through uncached while admission was closed for want of room.",
            ),
            variants: counter(
                meter,
                "cachedaddy.variants",
                "Coded variants of compressible documents derived and stored.",
            ),
        }
    }
}

impl PolicyMetrics {
    fn new(meter: &Meter) -> Self {
        Self {
            withheld: counter(
                meter,
                "cachedaddy.min_age.withheld",
                "Versions and artefacts a minimum release age held back.",
            ),
            denied: counter(meter, "cachedaddy.denied", "What a denylist held back."),
        }
    }
}

impl ReplicaMetrics {
    fn new(meter: &Meter) -> Self {
        Self {
            streams: counter(
                meter,
                "cachedaddy.replica.streams",
                "Fetches another replica led, streamed from it while in flight, by result.",
            ),
            fallbacks: counter(
                meter,
                "cachedaddy.replica.fallbacks",
                "Fetches another replica led that waited for its commit instead of streaming, by reason.",
            ),
            refusals: counter(
                meter,
                "cachedaddy.replica.refusals",
                "Requests the internal listener refused, by reason.",
            ),
        }
    }
}

impl fmt::Debug for Metrics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

impl Metrics {
    /// A fresh set of instruments and its Prometheus registry.
    ///
    /// # Errors
    ///
    /// If the Prometheus exporter or the process collector cannot be registered.
    pub fn new() -> Result<Self, String> {
        Self::with_telemetry(&crate::Telemetry::new())
    }

    /// [`Metrics::new`], with the exporters of `telemetry` (started) reading the same instruments
    /// too, each at its own interval, and counting what they export and drop.
    ///
    /// # Errors
    ///
    /// As [`Metrics::new`].
    pub fn with_telemetry(telemetry: &crate::Telemetry) -> Result<Self, String> {
        let registry = prometheus::Registry::new();
        let exporter = opentelemetry_prometheus::exporter()
            .with_registry(registry.clone())
            .build()
            .map_err(|error| format!("cannot start the Prometheus exporter: {error}"))?;
        #[cfg(target_os = "linux")]
        registry
            .register(Box::new(
                prometheus::process_collector::ProcessCollector::for_self(),
            ))
            .map_err(|error| format!("cannot collect process metrics: {error}"))?;
        let mut builder = SdkMeterProvider::builder();
        for reader in telemetry.readers() {
            builder = builder.with_reader(reader);
        }
        let provider = builder
            .with_resource(
                Resource::builder()
                    .with_service_name("cachedaddy")
                    .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
                    .build(),
            )
            .with_reader(exporter)
            .build();
        let meter = provider.meter("cachedaddy");
        let request_duration = Durations::new(
            meter
                .f64_histogram("http.server.request.duration")
                .with_unit("s")
                .with_description("Duration of HTTP server requests.")
                .with_boundaries(DURATION_BUCKETS.to_vec())
                .build(),
        );
        telemetry.instrument(&meter);
        tls(&meter);
        let stats = Arc::new(Accumulator::default());
        let cache = CacheMetrics::new(&meter, Arc::clone(&stats));
        let eviction = EvictionMetrics::new(&meter, Arc::clone(&stats));
        Ok(Self {
            registry,
            provider,
            meter,
            request_duration,
            cache,
            eviction,
            stats,
        })
    }

    /// The meter every other instrument is created from.
    #[must_use]
    pub fn meter(&self) -> &Meter {
        &self.meter
    }

    /// Collects every instrument for the exporters that take metrics now, as at shutdown, and
    /// waits until each collection is queued (at most a few seconds).
    pub async fn flush(&self) {
        let provider = self.provider.clone();
        let _ = tokio::task::spawn_blocking(move || provider.force_flush()).await;
    }

    /// The stats history started on these metrics ([`crate::Stats::new`]), if it still runs.
    #[must_use]
    pub fn stats(&self) -> Option<Arc<crate::Stats>> {
        self.stats.history()
    }

    /// Records one finished request.
    pub(crate) fn request(&self, seconds: f64, point: &Point<'_>) {
        self.request_duration.record(seconds, point);
    }

    /// Reads `metadata`'s condition when the metrics are collected: whether it is in service,
    /// the writes its disk refused, and the times it went out of service.
    pub fn observe_metadata(&self, metadata: Arc<dyn cachedaddy_api::MetadataStore>) {
        let store = Arc::clone(&metadata);
        self.meter
            .u64_observable_gauge("cachedaddy.metadata.in_service")
            .with_description(
                "1 while the metadata store answers calls, 0 while it is out of service after a \
                 failed write, being opened again.",
            )
            .with_callback(move |observer| {
                observer.observe(u64::from(store.condition().in_service), &[]);
            })
            .build();
        let store = Arc::clone(&metadata);
        self.meter
            .u64_observable_counter("cachedaddy.metadata.writes_refused")
            .with_description(
                "Metadata writes refused for want of room on the store's disk, each failing \
                 alone while the store stayed in service.",
            )
            .with_callback(move |observer| {
                observer.observe(store.condition().writes_refused, &[]);
            })
            .build();
        self.meter
            .u64_observable_counter("cachedaddy.metadata.outages")
            .with_description(
                "Times the metadata store went out of service after a write failed, until it was \
                 opened again.",
            )
            .with_callback(move |observer| {
                observer.observe(metadata.condition().outages, &[]);
            })
            .build();
    }

    /// Reads `dropped`, the log lines stdout's writer dropped because its reader fell behind,
    /// when the metrics are collected.
    pub fn observe_log_dropped(&self, dropped: impl Fn() -> u64 + Send + Sync + 'static) {
        self.meter
            .u64_observable_counter("cachedaddy.log.dropped")
            .with_description(
                "Log lines dropped, never written, because standard output's reader fell behind.",
            )
            .with_callback(move |observer| observer.observe(dropped(), &[]))
            .build();
    }

    /// Everything, in the Prometheus text format.
    ///
    /// # Errors
    ///
    /// If encoding fails, which would be a bug.
    pub fn render(&self) -> Result<String, String> {
        let mut text = Vec::new();
        TextEncoder::new()
            .encode(&self.registry.gather(), &mut text)
            .map_err(|error| error.to_string())?;
        String::from_utf8(text).map_err(|error| error.to_string())
    }
}

/// The TLS handshakes cachedaddy-tls counts, read when the metrics are collected: by listener
/// and group, those listeners refused, and the outbound ones by client, host and group (a
/// classical group being a fallback) and those refused under `pq-only`.
fn tls(meter: &Meter) {
    meter
        .u64_observable_counter("cachedaddy.tls.handshakes")
        .with_description("TLS handshakes a listener completed, by key exchange group.")
        .with_callback(|observer| {
            for (listener, group, n) in cachedaddy_tls::counts().server {
                observer.observe(
                    n,
                    &[
                        KeyValue::new("listener", listener),
                        KeyValue::new("group", group),
                    ],
                );
            }
        })
        .build();
    meter
        .u64_observable_counter("cachedaddy.tls.refused")
        .with_description(
            "TLS handshakes a listener refused for want of a shared key exchange group: under \
             pq-only, clients without X25519MLKEM768.",
        )
        .with_callback(|observer| {
            for (listener, n) in cachedaddy_tls::counts().server_refused {
                observer.observe(n, &[KeyValue::new("listener", listener)]);
            }
        })
        .build();
    meter
        .u64_observable_counter("cachedaddy.tls.client.handshakes")
        .with_description(
            "Outbound TLS handshakes, by client, host and key exchange group; a classical group \
             is a fallback from X25519MLKEM768.",
        )
        .with_callback(|observer| {
            for (client, host, group, n) in cachedaddy_tls::counts().client {
                observer.observe(
                    n,
                    &[
                        KeyValue::new("client", client),
                        KeyValue::new("host", host),
                        KeyValue::new("group", group),
                    ],
                );
            }
        })
        .build();
    meter
        .u64_observable_counter("cachedaddy.tls.client.refused")
        .with_description(
            "Outbound TLS handshakes refused for want of a shared group: the server offers no \
             X25519MLKEM768 (pq-only), or none of X25519MLKEM768, X25519 and P-256 (pq-first).",
        )
        .with_callback(|observer| {
            for (client, host, n) in cachedaddy_tls::counts().client_refused {
                observer.observe(
                    n,
                    &[KeyValue::new("client", client), KeyValue::new("host", host)],
                );
            }
        })
        .build();
    kernel_tls(meter);
}

/// Kernel TLS's counters, by listener: connections moved into the kernel, those left in rustls
/// by reason, and those closed because the kernel cannot follow (the docs, *Kernel TLS*).
fn kernel_tls(meter: &Meter) {
    use cachedaddy_tls::kernel::{Close, Fallback, counts};
    meter
        .u64_observable_counter("cachedaddy.tls.kernel.connections")
        .with_description(
            "TLS connections a listener moved into the kernel's TLS after the handshake.",
        )
        .with_callback(|observer| {
            for listener in counts() {
                observer.observe(
                    listener.connections(),
                    &[KeyValue::new("listener", listener.listener().to_owned())],
                );
            }
        })
        .build();
    meter
        .u64_observable_counter("cachedaddy.tls.kernel.fallbacks")
        .with_description(
            "TLS connections a listener kept in user space, by reason: unavailable, cipher, \
             version, http2; failed when the kernel refused the keys and the connection closed.",
        )
        .with_callback(|observer| {
            for listener in counts() {
                for reason in Fallback::ALL {
                    observer.observe(
                        listener.fallbacks(reason),
                        &[
                            KeyValue::new("listener", listener.listener().to_owned()),
                            KeyValue::new("reason", reason.as_str()),
                        ],
                    );
                }
            }
        })
        .build();
    meter
        .u64_observable_counter("cachedaddy.tls.kernel.closes")
        .with_description(
            "Kernel TLS connections cachedaddy closed because the kernel cannot follow, by \
             reason: key-update (the client updated its keys) or limit (its keys carried enough).",
        )
        .with_callback(|observer| {
            for listener in counts() {
                for reason in Close::ALL {
                    observer.observe(
                        listener.closes(reason),
                        &[
                            KeyValue::new("listener", listener.listener().to_owned()),
                            KeyValue::new("reason", reason.as_str()),
                        ],
                    );
                }
            }
        })
        .build();
}

#[cfg(test)]
mod tests;

impl Drop for Metrics {
    fn drop(&mut self) {
        // Releases the readers; an exporter's reader queues one last collection, which nothing
        // sends once the exporters have stopped.
        let _ = self.provider.shutdown();
    }
}
