//! `http.server.request.duration`, recorded through handles bound to each attribute set.
//!
//! OpenTelemetry has no observable histogram, so the durations cannot be tallied per thread and
//! read at collection like the counts ([`super::tally`]). A plain `record` builds the attributes,
//! hashes them, takes the histogram's shared read lock and looks the set up, on each request.
//! A bound handle (opentelemetry's `experimental_metrics_bound_instruments`, design.md, *Metrics
//! on the hot path*) has done all of that once; each thread keeps the handles it has used, found
//! by a key of small values the request already has. Everything bound-specific is in this module,
//! so a fallback to plain `record` with a cached attribute set changes only it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};

use opentelemetry::KeyValue;
use opentelemetry::metrics::{BoundHistogram, Histogram};

use crate::route::Route;

/// One finished request, as its duration's attributes describe it.
pub(crate) struct Point<'a> {
    /// `http.request.method`: a known method, or `_OTHER`.
    pub(crate) method: &'static str,
    /// `url.scheme`.
    pub(crate) scheme: &'static str,
    /// `network.protocol.version`.
    pub(crate) version: &'static str,
    /// `http.response.status_code`; `None` when the client left before the response.
    pub(crate) status: Option<u16>,
    /// The cache, and the host it was reached at (`server.address`), for a routed request.
    pub(crate) routed: Option<(&'a Route, &'a str)>,
}

/// The `error.type` of a request whose client left before the response head.
const CLIENT_GONE: &str = "client_gone";

impl Point<'_> {
    /// The attributes, in the order they have always been recorded in.
    fn attributes(&self) -> Vec<KeyValue> {
        let mut attributes = Vec::with_capacity(8);
        attributes.extend([
            KeyValue::new("http.request.method", self.method),
            KeyValue::new("url.scheme", self.scheme),
            KeyValue::new("network.protocol.version", self.version),
        ]);
        match self.status {
            Some(status) => {
                attributes.push(KeyValue::new(
                    "http.response.status_code",
                    i64::from(status),
                ));
                if status >= 500 {
                    attributes.push(KeyValue::new("error.type", status.to_string()));
                }
            }
            None => attributes.push(KeyValue::new("error.type", CLIENT_GONE)),
        }
        if let Some((route, host)) = self.routed {
            attributes.push(KeyValue::new("server.address", host.to_owned()));
            attributes.extend(route.labels().iter().cloned());
        }
        attributes
    }

    /// Its key in a thread's handles; `None` for one not worth keeping (a host its route does
    /// not name, which routing never gives).
    fn key(&self, durations: usize) -> Option<Key> {
        let (cache, ecosystem, host) = match self.routed {
            Some((route, host)) => {
                let at = route.hosts.iter().position(|name| name.as_str() == host)?;
                let (cache, ecosystem) = route.label_names();
                (
                    cache.as_ptr() as usize,
                    ecosystem.as_ptr() as usize,
                    u16::try_from(at).ok()?,
                )
            }
            None => (0, 0, u16::MAX),
        };
        Some(Key {
            durations,
            cache,
            ecosystem,
            host,
            method: self.method,
            scheme: self.scheme,
            version: self.version,
            status: self.status.unwrap_or(0),
        })
    }
}

/// What tells a thread's handles apart. The cache and ecosystem are interned strings' addresses:
/// one per distinct name for the life of the process, so a reloaded route with the same names
/// finds the same handles and no other name can. The host is its index in the route's hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    durations: usize,
    cache: usize,
    ecosystem: usize,
    host: u16,
    method: &'static str,
    scheme: &'static str,
    version: &'static str,
    status: u16,
}

/// A multiply-rotate hash for [`Key`]: every part is the server's own or bounded (a configured
/// host, a status code), so a client cannot choose collisions.
#[derive(Default)]
struct Mix(u64);

impl Hasher for Mix {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_u16(&mut self, n: u16) {
        self.write_u64(u64::from(n));
    }

    fn write_u8(&mut self, n: u8) {
        self.write_u64(u64::from(n));
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

/// Handles a thread keeps at most; past them, a request records the plain way.
const KEPT: usize = 1024;

thread_local! {
    static HANDLES: RefCell<HashMap<Key, BoundHistogram<f64>, BuildHasherDefault<Mix>>> =
        RefCell::new(HashMap::default());
}

/// `http.server.request.duration`.
#[derive(Debug)]
pub(crate) struct Durations {
    /// Tells these apart from another instance's (tests make many) in a thread's handles.
    id: usize,
    histogram: Histogram<f64>,
}

impl Durations {
    pub(crate) fn new(histogram: Histogram<f64>) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            histogram,
        }
    }

    /// Records one request of `seconds`.
    pub(crate) fn record(&self, seconds: f64, point: &Point<'_>) {
        let Some(key) = point.key(self.id) else {
            self.histogram.record(seconds, &point.attributes());
            return;
        };
        let kept = HANDLES.try_with(|handles| {
            let mut handles = handles.borrow_mut();
            if let Some(handle) = handles.get(&key) {
                handle.record(seconds);
                true
            } else if handles.len() < KEPT {
                let handle = self.histogram.bind(&point.attributes());
                handle.record(seconds);
                handles.insert(key, handle);
                true
            } else {
                false
            }
        });
        // Past the limit, or a thread on its way out.
        if kept != Ok(true) {
            self.histogram.record(seconds, &point.attributes());
        }
    }
}
