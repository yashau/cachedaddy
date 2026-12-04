//! A cache's minimum release age (`min_age`, design.md, *Minimum release age*): listings served
//! without the versions still held, artefacts of held versions refused.
//!
//! - **Listings.** The document the protocol names (the request's own, or another, such as npm's
//!   full packument for an abbreviated request) is served to the fetcher as to any client
//!   (cached, coalesced, revalidated, stale on upstream failure) and read whole within the memory
//!   cap. The protocol reads its release times, asking for further documents when it needs them
//!   (Go's `.info`), and writes it again without the held versions. The result is an entry of its
//!   own, keyed by the document's key, the age and the shape served, and good while the document
//!   it came from is the same and no held version has matured: so a warm request costs two index
//!   lookups, and a client's `If-None-Match` or `If-Modified-Since` gets 304 until it changes.
//! - **Artefacts.** The release time comes from the request (a Go pseudo-version), else from the
//!   artefact's own entry (recorded at its commit), else from its listing. A held version is
//!   refused with the protocol's status.
//! - **Fail closed.** Times that cannot be read answer 502: a listing is never served unfiltered
//!   and an artefact never unjudged. A version of unknown time is held.
//! - **Report mode** judges the same way, logs and counts, and serves everything as without a
//!   policy.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{
    Aged, CacheKey, Class, Digest, Document, EntryKey, Error, Headers, Method, Plan, Request,
    Result, Source,
};
use http::StatusCode;
use opentelemetry::KeyValue;
use tracing::info;

use super::memory::Reservation;
use super::{IMMUTABLE_LEFT, Inner, attributes, plain, with_outcome};
use crate::deny::DenyList;
use crate::handler::{MinAgeNote, Response};
use crate::min_age::Policy;
use crate::route::Route;

mod artefact;
mod filtered;
mod listing;
mod times;

/// The digest (SHA-256 of the decoded bytes) of the document a filtered entry was made from.
pub(super) const FILTERED_OF: &str = "cachedaddy-filtered-of";
/// When that document's entry was fetched, in Unix milliseconds: while it still is, the filtered
/// entry is good without reading the document again.
pub(super) const FILTERED_AT: &str = "cachedaddy-filtered-at";
/// When the first held version matures, in Unix milliseconds; absent when none will.
pub(super) const FILTERED_UNTIL: &str = "cachedaddy-filtered-until";
/// How many versions the filtered entry leaves out.
pub(super) const FILTERED_HELD: &str = "cachedaddy-filtered-held";
/// An artefact's release time, in Unix milliseconds, recorded at its commit.
pub(super) const RELEASED: &str = "cachedaddy-released";

/// The most further documents one listing's times may need: a Go module's `.info` files are
/// asked for from the newest version down, only as far as they matter.
const MAX_SOURCES: usize = 512;
/// The most rounds of further documents.
const MAX_ROUNDS: usize = 32;
/// Further documents fetched at once.
const SOURCES_AT_ONCE: usize = 8;
/// Listings whose report-mode judgement is remembered, so each change is logged once.
const MAX_REPORTED: usize = 4096;

/// Fields of the answer a document was read from that are not the filtered entry's.
const ANSWER_FIELDS: [&str; 11] = [
    "content-length",
    "content-encoding",
    "content-range",
    "transfer-encoding",
    "etag",
    "last-modified",
    "accept-ranges",
    "warning",
    "date",
    "age",
    "connection",
];

/// A listing judged in report mode.
#[derive(Debug, Clone, Copy)]
struct Reported {
    /// The digest of the document's entry, once it is committed: a request finding it unchanged
    /// reads nothing.
    entry: Option<Digest>,
    /// The digest of the document's bytes judged: a document read again and found the same is
    /// not logged or counted again.
    content: Digest,
    /// When the first held version matures.
    until: Option<SystemTime>,
}

/// What comes of a request under a policy.
pub(super) enum Judged {
    /// Served as without a policy; an artefact's release time recorded with its entry.
    Serve(Option<SystemTime>),
    /// Answered here (boxed: a response is far larger than the other variant).
    Answer(Box<Response>),
}

/// The state the policy keeps across requests.
#[derive(Debug, Default)]
pub(super) struct AgedState {
    /// One derivation per filtered entry at a time.
    deriving: Mutex<HashMap<EntryKey, Arc<tokio::sync::Mutex<()>>>>,
    /// Report mode: per listing, what was last judged.
    reported: Mutex<HashMap<EntryKey, Reported>>,
}

fn unix_ms(at: SystemTime) -> u128 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis())
}

fn from_ms(text: &str) -> Option<SystemTime> {
    let ms: u64 = text.parse().ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(ms))
}

/// A GET of `request`'s document for the fetcher itself: no client conditionals, ranges or
/// codings, so the whole decoded body comes back.
fn own_request(request: &Request) -> Request {
    let mut headers = Headers::new();
    for (name, value) in request.headers.iter() {
        if !(name.starts_with("if-") || name == "range" || name == "accept-encoding") {
            headers.append(name, value);
        }
    }
    Request {
        method: Method::Get,
        path: request.path.clone(),
        query: request.query.clone(),
        headers,
        base_url: request.base_url.clone(),
        body: Bytes::new(),
    }
}

/// A GET of another document of the cache, as a [`Source`] names it.
fn source_request(request: &Request, source: &Source) -> Request {
    Request {
        method: Method::Get,
        path: source.path.clone(),
        query: None,
        headers: source.headers.clone(),
        base_url: request.base_url.clone(),
        body: Bytes::new(),
    }
}

/// Names the package of a version of a listing of several packages.
fn package_of(route: &Route) -> impl Fn(&str) -> Option<String> + '_ {
    |version| route.protocol.version_package(version)
}

/// The key a plan's object is stored under: a rewritten document's has the base URL.
fn entry_key(route: &Route, plan: &Plan, base_url: &str) -> EntryKey {
    EntryKey {
        cache: route.name.clone(),
        key: if plan.rewrite {
            CacheKey::new(format!("{}#base={base_url}", plan.key))
        } else {
            plan.key.clone()
        },
    }
}

fn with_note(mut response: Response, decision: &'static str, held: usize) -> Response {
    response.body_mut().note_mut().min_age = Some(MinAgeNote { decision, held });
    response
}

/// A document read whole, with the room it holds.
struct Read {
    document: Document,
    held: Vec<Reservation>,
}

impl Inner {
    /// Applies the cache's minimum release age (`policy`) and denylist (`deny`) to `request`,
    /// classified as `plan`: a listing is served without the versions either holds back; an
    /// artefact is judged by its age (a denied one was refused before, by `denied_artefact`).
    pub(super) async fn aged(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        plan: &Plan,
        policy: Option<&Policy>,
        deny: Option<&DenyList>,
    ) -> Result<Judged> {
        match route.protocol.aged(request, plan) {
            None => Ok(Judged::Serve(None)),
            Some(Aged::Listing(listing)) => {
                let age = policy.and_then(|policy| policy.listing_age(&listing.package));
                let deny = deny.filter(|deny| deny.covers(&listing.package));
                if age.is_none() && deny.is_none() {
                    return Ok(Judged::Serve(None));
                }
                self.listing(route, request, plan, policy, &listing, age, deny)
                    .await
            }
            Some(Aged::Artefact(artefact)) => {
                // A denied version was refused before (`Inner::denied_artefact`).
                match policy.and_then(|policy| Some((policy, policy.age_for(&artefact.package)?))) {
                    None => Ok(Judged::Serve(None)),
                    Some((policy, age)) => {
                        self.artefact(route, request, plan, policy, &artefact, age)
                            .await
                    }
                }
            }
        }
    }

    /// The refusal of `request` when it downloads a version the cache's denylist names
    /// ([`cachedaddy_api::Protocol::artefact_version`]), before anything else is judged: 403,
    /// whatever the protocol refuses a held one with, since a denied version never becomes
    /// available. `None` when it is not such a download.
    pub(super) fn denied_artefact(
        &self,
        route: &Route,
        request: &Request,
        plan: &Plan,
        deny: &DenyList,
    ) -> Option<Response> {
        let protocol = &route.protocol;
        let (package, version) = protocol.artefact_version(request, plan)?;
        if !deny.denies(&package, &version, |v| protocol.version_name(v)) {
            return None;
        }
        Some(self.denied(route, request, &package, &version))
    }

    /// The refusal of a denied version's artefact.
    fn denied(&self, route: &Route, request: &Request, package: &str, version: &str) -> Response {
        self.count_denied(route, "artefact", 1);
        info!(cache = %route.name, %package, %version, path = %request.path, "deny: artefact refused");
        with_note(
            with_outcome(
                plain(
                    StatusCode::FORBIDDEN,
                    &format!("forbidden: {package} {version} is on this cache's denylist"),
                ),
                "denied",
                None,
            ),
            "denied",
            1,
        )
    }

    /// Counts denied versions left out of listings, or denied artefacts refused.
    fn count_denied(&self, route: &Route, what: &'static str, count: u64) {
        let [cache, ecosystem] = attributes(route);
        self.metrics
            .policy
            .denied
            .add(count, &[cache, ecosystem, KeyValue::new("what", what)]);
    }
}

/// How long a document of `plan` fetched at `fetched_at` stays fresh.
fn base_left(plan: &Plan, fetched_at: SystemTime, now: SystemTime) -> Duration {
    match plan.class {
        Class::Mutable { ttl } => fetched_at
            .checked_add(ttl)
            .and_then(|until| until.duration_since(now).ok())
            .unwrap_or_default(),
        _ => super::IMMUTABLE_LEFT,
    }
}

/// A document the policy reads must be a cached one: anything else is a protocol bug (500).
fn cacheable(request: &Request, plan: &Plan) -> Result<()> {
    if matches!(plan.class, Class::Immutable | Class::Mutable { .. }) {
        Ok(())
    } else {
        Err(Error::Other(
            format!(
                "the document {} a release age is read from is classified {:?}: only a cached \
                 document may be",
                request.path, plan.class
            )
            .into(),
        ))
    }
}

/// The 502 for release times that cannot be read: never the document unfiltered.
fn bad_times(path: &str, why: &str) -> Response {
    with_outcome(
        plain(
            StatusCode::BAD_GATEWAY,
            &format!(
                "bad gateway: the release times in {path} cannot be read, so min_age cannot judge it: {why}"
            ),
        ),
        "error",
        None,
    )
}
