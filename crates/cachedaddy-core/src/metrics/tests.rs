//! The per-thread counts and bound durations export exactly what the synchronous instruments
//! recorded with the attributes built per request did: the reference below is that code.

use std::sync::Arc;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram, MeterProvider as _};
use opentelemetry_sdk::metrics::SdkMeterProvider;
use prometheus::{Encoder as _, TextEncoder};

use super::{Count, DURATION_BUCKETS, Metrics, Point};
use crate::route::Route;

/// The instruments as they were: synchronous, the attributes built for each request.
struct Reference {
    registry: prometheus::Registry,
    _provider: SdkMeterProvider,
    counters: Vec<(Count, Counter<u64>)>,
    durations: Histogram<f64>,
    uploads_gone: Counter<u64>,
    reservations_refused: Counter<u64>,
}

impl Reference {
    fn new() -> Self {
        let registry = prometheus::Registry::new();
        let exporter = opentelemetry_prometheus::exporter()
            .with_registry(registry.clone())
            .build()
            .unwrap();
        let provider = SdkMeterProvider::builder().with_reader(exporter).build();
        let meter = provider.meter("cachedaddy");
        let counters = [
            Count::Hit,
            Count::Miss,
            Count::Revalidation,
            Count::NotModified,
            Count::Stale,
            Count::RevalidateTimeout,
            Count::Coalesced,
            Count::Negative,
            Count::BytesServed,
        ]
        .into_iter()
        .map(|count| {
            let (name, unit, description) = count.instrument();
            let builder = meter.u64_counter(name).with_description(description);
            let builder = match unit {
                Some(unit) => builder.with_unit(unit),
                None => builder,
            };
            (count, builder.build())
        })
        .collect();
        let uploads_gone = meter
            .u64_counter("cachedaddy.actions.uploads_gone")
            .with_description("Requests to an Actions cache upload that was not there, by reason.")
            .build();
        let reservations_refused = meter
            .u64_counter("cachedaddy.actions.reservations_refused")
            .with_description(
                "Actions cache reservations refused while uploads in progress held their cap.",
            )
            .build();
        let durations = meter
            .f64_histogram("http.server.request.duration")
            .with_unit("s")
            .with_description("Duration of HTTP server requests.")
            .with_boundaries(DURATION_BUCKETS.to_vec())
            .build();
        Self {
            registry,
            _provider: provider,
            counters,
            durations,
            uploads_gone,
            reservations_refused,
        }
    }

    fn add(&self, route: &Route, count: Count, n: u64) {
        let (_, counter) = self.counters.iter().find(|(c, _)| *c == count).unwrap();
        counter.add(n, route.labels());
    }

    /// The point as the router recorded it before: the vector built per request.
    fn request(&self, seconds: f64, point: &Point<'_>) {
        let mut attributes = vec![
            KeyValue::new("http.request.method", point.method),
            KeyValue::new("url.scheme", point.scheme),
            KeyValue::new("network.protocol.version", point.version),
        ];
        match point.status {
            Some(status) => {
                attributes.push(KeyValue::new(
                    "http.response.status_code",
                    i64::from(status),
                ));
                if status >= 500 {
                    attributes.push(KeyValue::new("error.type", status.to_string()));
                }
            }
            None => attributes.push(KeyValue::new("error.type", "client_gone")),
        }
        if let Some((route, host)) = point.routed {
            attributes.push(KeyValue::new("server.address", host.to_owned()));
            attributes.extend(route.labels().iter().cloned());
        }
        self.durations.record(seconds, &attributes);
    }

    fn render(&self) -> String {
        render(&self.registry)
    }
}

fn render(registry: &prometheus::Registry) -> String {
    let mut text = Vec::new();
    TextEncoder::new()
        .encode(&registry.gather(), &mut text)
        .unwrap();
    String::from_utf8(text).unwrap()
}

/// The lines of the families both export, sorted.
fn families(text: &str) -> Vec<String> {
    const NAMES: [&str; 12] = [
        "cachedaddy_actions_reservations_refused_total",
        "cachedaddy_actions_uploads_gone_total",
        "http_server_request_duration_seconds",
        "cachedaddy_hits_total",
        "cachedaddy_misses_total",
        "cachedaddy_revalidations_total",
        "cachedaddy_not_modified_total",
        "cachedaddy_stale_total",
        "cachedaddy_revalidate_timeouts_total",
        "cachedaddy_coalesced_total",
        "cachedaddy_negative_hits_total",
        "cachedaddy_bytes_served_bytes_total",
    ];
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| {
            let name = line
                .trim_start_matches("# HELP ")
                .trim_start_matches("# TYPE ");
            NAMES.iter().any(|family| {
                name.strip_prefix(family).is_some_and(|rest| {
                    rest.starts_with([' ', '{'])
                        || ["_bucket", "_sum", "_count"]
                            .iter()
                            .any(|suffix| rest.starts_with(suffix))
                })
            })
        })
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
}

#[test]
fn counts_and_durations_export_as_the_synchronous_instruments_did() {
    let metrics = Arc::new(Metrics::new().unwrap());
    let reference = Arc::new(Reference::new());
    let npm = Arc::new(crate::tests::route(
        "npm",
        &["npm.example.org", "registry.example.org"],
        "/",
    ));
    let pypi = Arc::new(crate::tests::route("pypi", &["pypi.example.org"], "/"));
    // A reload: another route of the same cache, counting on in the same series.
    let npm_again = Arc::new(crate::tests::route("npm", &["npm.example.org"], "/"));
    let threads: Vec<_> = (0..6u16)
        .map(|thread| {
            let (metrics, reference) = (Arc::clone(&metrics), Arc::clone(&reference));
            let routes = [Arc::clone(&npm), Arc::clone(&pypi), Arc::clone(&npm_again)];
            std::thread::spawn(move || {
                for n in 0..300u16 {
                    let route = &routes[usize::from((n + thread) % 3)];
                    let count = [Count::Hit, Count::Miss, Count::Coalesced, Count::Stale]
                        [usize::from(n % 4)];
                    metrics.cache.requests.tallies.add(route, count, 1);
                    reference.add(route, count, 1);
                    // Bytes of 0 too: a series added nothing to is still exported.
                    let bytes = u64::from(n % 5) * 1000;
                    metrics
                        .cache
                        .requests
                        .tallies
                        .add(route, Count::BytesServed, bytes);
                    reference.add(route, Count::BytesServed, bytes);
                    let host = route.hosts[usize::from(n) % route.hosts.len()].as_str();
                    let point = Point {
                        method: ["GET", "HEAD", "_OTHER"][usize::from(n % 3)],
                        scheme: ["http", "https"][usize::from(n % 2)],
                        version: ["1.1", "2"][usize::from(n / 7 % 2)],
                        status: [Some(200), Some(304), Some(502), None][usize::from(n % 4)],
                        // Some unrouted: no host or cache.
                        routed: (n % 11 != 0).then_some((route.as_ref(), host)),
                    };
                    // Powers of two across the buckets, so the sums are exact in any order the
                    // threads add them in.
                    let seconds = 2f64.powi(i32::from(n % 13) - 8);
                    metrics.request(seconds, &point);
                    reference.request(seconds, &point);
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    // The rare paths' counters (an upload gone, a reservation refused, each counted beside its
    // WARN line) stay synchronous:
    // it is exported beside the observable ones as it was.
    for (reason, n) in [("committed", 2), ("expired", 1), ("incomplete", 3)] {
        let attributes = [
            KeyValue::new("cache", "actions".to_owned()),
            KeyValue::new("reason", reason),
        ];
        metrics.cache.actions.uploads_gone.add(n, &attributes);
        reference.uploads_gone.add(n, &attributes);
    }
    for (reason, n) in [("repository", 4), ("cache", 1)] {
        let attributes = [
            KeyValue::new("cache", "actions".to_owned()),
            KeyValue::new("reason", reason),
        ];
        metrics
            .cache
            .actions
            .reservations_refused
            .add(n, &attributes);
        reference.reservations_refused.add(n, &attributes);
    }
    let ours = families(&metrics.render().unwrap());
    let theirs = families(&reference.render());
    assert!(
        theirs
            .iter()
            .any(|line| line.starts_with("cachedaddy_stale_total{")),
        "{theirs:#?}"
    );
    assert!(
        theirs
            .iter()
            .any(|line| line.starts_with("cachedaddy_actions_uploads_gone_total{")),
        "{theirs:#?}"
    );
    assert!(
        theirs
            .iter()
            .any(|line| line.starts_with("cachedaddy_actions_reservations_refused_total{")),
        "{theirs:#?}"
    );
    assert!(
        !theirs
            .iter()
            .any(|line| line.starts_with("cachedaddy_negative_hits_total{")),
        "nothing negative was counted"
    );
    assert_eq!(ours, theirs);
}

#[test]
fn a_route_counts_into_each_metrics_it_is_used_with() {
    let route = crate::tests::route("npm", &["npm.example.org"], "/");
    let (one, two) = (Metrics::new().unwrap(), Metrics::new().unwrap());
    one.cache.requests.tallies.add(&route, Count::Hit, 2);
    two.cache.requests.tallies.add(&route, Count::Hit, 5);
    one.cache.requests.tallies.add(&route, Count::Hit, 1);
    let hits = |metrics: &Metrics| {
        families(&metrics.render().unwrap())
            .into_iter()
            .find(|line| line.starts_with("cachedaddy_hits_total{"))
            .and_then(|line| line.rsplit(' ').next().map(str::to_owned))
    };
    assert_eq!(hits(&one).as_deref(), Some("3"));
    assert_eq!(hits(&two).as_deref(), Some("5"));
}

#[test]
fn the_log_lines_dropped_are_read_when_collected() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let metrics = Metrics::new().unwrap();
    let dropped = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&dropped);
    metrics.observe_log_dropped(move || count.load(Ordering::Relaxed));
    let value = || {
        metrics
            .render()
            .unwrap()
            .lines()
            .find(|line| line.starts_with("cachedaddy_log_dropped_total{"))
            .and_then(|line| line.rsplit(' ').next().map(str::to_owned))
    };
    assert_eq!(value().as_deref(), Some("0"));
    dropped.store(42, Ordering::Relaxed);
    assert_eq!(value().as_deref(), Some("42"));
}
