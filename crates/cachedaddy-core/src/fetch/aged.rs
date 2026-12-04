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
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{
    Aged, Artefact, CacheKey, Class, Digest, Document, Entry, EntryKey, Error, Headers, Listing,
    Method, Plan, Released, Request, Result, Source, Sourced, Validators,
};
use http::{HeaderValue, StatusCode, header};
use opentelemetry::KeyValue;
use tracing::{info, warn};

use super::memory::{Cached, Reservation};
use super::{Inner, Lookup, attributes, coded, once, plain, with_outcome, with_served};
use crate::deny::DenyList;
use crate::handler::{MinAgeNote, Response, Served};
use crate::min_age::{self, Mode, Policy};
use crate::route::Route;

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
    /// Answered here.
    Answer(Response),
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
    response
        .extensions_mut()
        .insert(MinAgeNote { decision, held });
    response
}

/// How long ago `at` was, in whole hours, for a message.
fn hours_ago(at: SystemTime, now: SystemTime) -> u64 {
    now.duration_since(at).map_or(0, |ago| ago.as_secs() / 3600)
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
                let age = policy.and_then(|policy| policy.age_for(&listing.package));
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

    /// The document a listing is read from, and its plan.
    fn listing_base(
        route: &Route,
        request: &Request,
        plan: &Plan,
        listing: &Listing,
    ) -> Result<(Request, Plan)> {
        let Some(source) = &listing.source else {
            return Ok((own_request(request), plan.clone()));
        };
        let base = source_request(request, source);
        let base_plan = route.protocol.classify(&base)?;
        cacheable(&base, &base_plan)?;
        Ok((base, base_plan))
    }

    /// Serves a listing without its held and denied versions (or, for the minimum release age in
    /// report mode, as the denylist alone leaves it).
    #[expect(
        clippy::too_many_arguments,
        reason = "the request, its listing and both policies"
    )]
    async fn listing(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        plan: &Plan,
        policy: Option<&Policy>,
        listing: &Listing,
        mut age: Option<Duration>,
        deny: Option<&DenyList>,
    ) -> Result<Judged> {
        let (base, base_plan) = Self::listing_base(route, request, plan, listing)?;
        let base_key = entry_key(route, &base_plan, &base.base_url);
        let view = if listing.view.is_empty() {
            String::new()
        } else {
            format!("#view={}", listing.view)
        };
        let held_by = |age: Option<Duration>| {
            let age = age.map_or_else(String::new, |age| format!("#min_age={}ms", age.as_millis()));
            let deny = deny.map_or_else(String::new, |deny| format!("#deny={}", deny.tag()));
            EntryKey {
                cache: route.name.clone(),
                key: CacheKey::new(format!("{}{age}{deny}{view}", base_key.key)),
            }
        };
        if let (Some(policy), Some(reported)) = (policy, age)
            && policy.mode() == Mode::Report
        {
            let key = EntryKey {
                cache: route.name.clone(),
                key: CacheKey::new(format!(
                    "{}#min_age={}ms{view}",
                    base_key.key,
                    reported.as_millis()
                )),
            };
            self.report_listing(route, &base, &base_plan, &base_key, &key, listing, reported)
                .await?;
            // Reported only; the denylist is always enforced.
            if deny.is_none() {
                return Ok(Judged::Serve(None));
            }
            age = None;
        }
        let key = held_by(age);
        let now = SystemTime::now();
        // Warm: the document is fresh and the filtered entry was made from this fetch of it.
        if let Some((entry, base_entry)) = self
            .filtered_fresh(&base_plan, &base_key, &key, now)
            .await?
        {
            let left = base_left(&base_plan, base_entry.fetched_at, now);
            if let Some(response) = self
                .serve_filtered(route, request, &base_plan, &key, &entry, left, None, now)
                .await?
            {
                return Ok(Judged::Answer(response));
            }
        }
        // One derivation per filtered entry at a time; those waiting find its result.
        let lock = {
            let mut deriving = self
                .aged
                .deriving
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Arc::clone(deriving.entry(key.clone()).or_default())
        };
        let guard = lock.lock().await;
        let answer = self
            .derive_listing(
                route,
                request,
                &base,
                &base_plan,
                &key,
                listing,
                (age, deny),
            )
            .await;
        drop(guard);
        {
            let mut deriving = self
                .aged
                .deriving
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if deriving
                .get(&key)
                .is_some_and(|l| Arc::strong_count(l) <= 2)
            {
                deriving.remove(&key);
            }
        }
        answer.map(Judged::Answer)
    }

    /// The filtered entry and the document's, when the document is fresh, the filtered entry was
    /// made from that very fetch of it, and nothing held has matured since.
    async fn filtered_fresh(
        &self,
        base_plan: &Plan,
        base_key: &EntryKey,
        key: &EntryKey,
        now: SystemTime,
    ) -> Result<Option<(Entry, Entry)>> {
        let Some(Cached::Entry(base_entry)) = self.lookup(base_key).await? else {
            return Ok(None);
        };
        let base_entry = Arc::unwrap_or_clone(base_entry);
        if base_left(base_plan, base_entry.fetched_at, now).is_zero()
            && matches!(base_plan.class, Class::Mutable { .. })
        {
            return Ok(None);
        }
        let Some(Cached::Entry(entry)) = self.lookup(key).await? else {
            return Ok(None);
        };
        let entry = Arc::unwrap_or_clone(entry);
        let made_from = entry.headers.get(FILTERED_AT).and_then(from_ms);
        let good = entry
            .headers
            .get(FILTERED_UNTIL)
            .and_then(from_ms)
            .is_none_or(|until| now < until);
        let same = made_from.is_some_and(|at| unix_ms(at) == unix_ms(base_entry.fetched_at));
        Ok((same && good).then_some((entry, base_entry)))
    }

    /// Reads the listing's document afresh (served to the fetcher, so revalidated if stale),
    /// and serves the filtered entry made from it, made now if there is none for this document.
    #[expect(
        clippy::too_many_arguments,
        reason = "the request, the listing and its keys"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "read, reuse, judge, filter, store and serve, each with its failure"
    )]
    async fn derive_listing(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        base: &Request,
        base_plan: &Plan,
        key: &EntryKey,
        listing: &Listing,
        (age, deny): (Option<Duration>, Option<&DenyList>),
    ) -> Result<Response> {
        let base_key = entry_key(route, base_plan, &base.base_url);
        let now = SystemTime::now();
        // Another request may have made it while this one waited.
        if let Some((entry, base_entry)) =
            self.filtered_fresh(base_plan, &base_key, key, now).await?
        {
            let left = base_left(base_plan, base_entry.fetched_at, now);
            if let Some(response) = self
                .serve_filtered(route, request, base_plan, key, &entry, left, None, now)
                .await?
            {
                return Ok(response);
            }
        }
        // The client's request is answered from this listing alone: it counts as the client's.
        let response = Arc::clone(self)
            .cached(
                Arc::clone(route),
                base.clone(),
                base_plan.clone(),
                Lookup::Client,
            )
            .await?;
        let served = response.extensions().get::<Served>().cloned();
        let warning = response.headers().get(header::WARNING).cloned();
        let path = base.path.clone();
        let read = match self.read(&path, response).await {
            Ok(Ok((document, held))) => Read { document, held },
            Ok(Err(answer)) => return Ok(answer),
            // Upstream has no such document: the client gets the same.
            Err(Error::NotFound) => {
                return Ok(with_outcome(
                    plain(StatusCode::NOT_FOUND, "not found upstream"),
                    "miss",
                    None,
                ));
            }
            Err(error) => return Err(error),
        };
        let made_from = self.document_digest(&read.document.body).await?;
        let fetched_at = match served.and_then(|served| served.fetched_at) {
            Some(at) => Some(at),
            // A miss: its entry is committed by now, or soon.
            None => match self.lookup(&base_key).await? {
                Some(Cached::Entry(entry)) => Some(entry.fetched_at),
                _ => None,
            },
        };
        let left = fetched_at.map_or_else(
            || match base_plan.class {
                Class::Mutable { ttl } => ttl,
                _ => super::IMMUTABLE_LEFT,
            },
            |at| base_left(base_plan, at, now),
        );
        // The filtered entry of this very document, if it is still good, renewed to this fetch.
        if let Some(Cached::Entry(entry)) = self.lookup(key).await?
            && entry.headers.get(FILTERED_OF) == Some(made_from.to_string().as_str())
            && entry
                .headers
                .get(FILTERED_UNTIL)
                .and_then(from_ms)
                .is_none_or(|until| now < until)
        {
            let entry = self
                .renew_filtered(route, key, Arc::unwrap_or_clone(entry), fetched_at)
                .await;
            if let Some(response) = self
                .serve_filtered(
                    route,
                    request,
                    base_plan,
                    key,
                    &entry,
                    left,
                    warning.clone(),
                    now,
                )
                .await?
            {
                return Ok(response);
            }
        }
        let protocol = &route.protocol;
        // Without an age the times matter to no one: a cutoff of now asks for the fewest further
        // documents (Go's `.info`, newest first, stop at the first one older than the cutoff).
        let cutoff = now
            .checked_sub(age.unwrap_or_default())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (releases, sources) = match self
            .release_times(route, base, read.document.clone(), cutoff)
            .await?
        {
            Ok(found) => found,
            Err(answer) => return Ok(answer),
        };
        let mut judgement = age.map_or_else(min_age::Judgement::default, |age| {
            min_age::judge(&releases, age, now)
        });
        let aged_out = judgement.held.len();
        let denied = deny.map_or_else(Vec::new, |deny| {
            deny.denied(
                &listing.package,
                releases.iter().map(|(version, _)| version.as_str()),
                |version| protocol.version_name(version),
            )
        });
        for version in &denied {
            if !judgement.held.contains(version) {
                judgement.held.push(version.clone());
            }
        }
        let held = judgement.held.clone();
        let document = read.document;
        let original = request.clone();
        let filter = Arc::clone(protocol);
        let held_names = held.clone();
        let size = document.body.len() as u64;
        let written = self
            .heavy
            .run(size, move || {
                filter.withhold(&original, document, &sources, &held_names)
            })
            .await;
        drop(read.held);
        let document = match written {
            Ok(Ok(document)) => document,
            Ok(Err(Error::NotFound)) if age.is_none() => {
                self.count_denied(route, "listing", 1);
                info!(cache = %route.name, package = %listing.package, path = %request.path, "deny: what the request names is denied");
                return Ok(with_note(
                    with_outcome(
                        plain(
                            StatusCode::FORBIDDEN,
                            &format!(
                                "forbidden: what {} names is on this cache's denylist",
                                request.path
                            ),
                        ),
                        "denied",
                        None,
                    ),
                    "denied",
                    held.len(),
                ));
            }
            Ok(Err(Error::NotFound)) => {
                self.count_withheld(route, "listing", Mode::Enforce, 1);
                info!(cache = %route.name, package = %listing.package, path = %request.path, "min_age: withheld; what the request names is held");
                return Ok(self.refusal(
                    route,
                    request,
                    &format!(
                        "withheld by min_age or the denylist: what {} names was released less \
                         than {} ago, or is denied",
                        request.path,
                        HumanAge(age.unwrap_or_default())
                    ),
                    held.len(),
                ));
            }
            Ok(Err(error)) => {
                return Ok(bad_times(&path, &error.to_string()));
            }
            Err(error) => {
                return Err(Error::Other(
                    format!("filtering {path} failed: {error}").into(),
                ));
            }
        };
        if aged_out > 0 {
            self.count_withheld(route, "version", Mode::Enforce, aged_out as u64);
            info!(cache = %route.name, package = %listing.package, held = aged_out, versions = %held[..aged_out].join(" "), "min_age: versions left out of a listing");
        }
        if !denied.is_empty() {
            self.count_denied(route, "version", denied.len() as u64);
            info!(cache = %route.name, package = %listing.package, denied = denied.len(), versions = %denied.join(" "), "deny: versions left out of a listing");
        }
        let entry = self
            .store_filtered(
                route, base_plan, key, document, made_from, fetched_at, &judgement,
            )
            .await;
        let Some(entry) = entry else {
            return Ok(with_outcome(
                plain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "service unavailable: the filtered document could not be stored",
                ),
                "error",
                None,
            ));
        };
        match self
            .serve_filtered(route, request, base_plan, key, &entry, left, warning, now)
            .await?
        {
            Some(response) => Ok(response),
            None => Ok(with_outcome(
                plain(
                    StatusCode::BAD_GATEWAY,
                    "bad gateway: the filtered document is gone from storage",
                ),
                "error",
                None,
            )),
        }
    }

    /// The release times in `document` (the document `base` asks for), with the further
    /// documents the protocol asks for fetched as it asks; or the answer the client gets when
    /// they cannot be read.
    async fn release_times(
        self: &Arc<Self>,
        route: &Arc<Route>,
        base: &Request,
        document: Document,
        cutoff: SystemTime,
    ) -> Result<std::result::Result<(Vec<(String, Released)>, Vec<Sourced>), Response>> {
        let mut sources: Vec<Sourced> = Vec::new();
        let mut held_room = Vec::new();
        for _ in 0..MAX_ROUNDS {
            let protocol = Arc::clone(&route.protocol);
            let request = base.clone();
            let doc = document.clone();
            let known = sources.clone();
            let size = doc.body.len() as u64;
            let read = self
                .heavy
                .run(size, move || {
                    protocol.release_times(&request, &doc, &known, cutoff)
                })
                .await
                .map_err(|error| {
                    Error::Other(format!("reading release times failed: {error}").into())
                })?;
            let releases = match read {
                Ok(releases) => releases,
                Err(error) => return Ok(Err(bad_times(&base.path, &error.to_string()))),
            };
            if releases.more.is_empty() {
                return Ok(Ok((releases.versions, sources)));
            }
            if sources.len() + releases.more.len() > MAX_SOURCES {
                return Ok(Err(bad_times(
                    &base.path,
                    &format!("they need more than {MAX_SOURCES} further documents"),
                )));
            }
            for batch in releases.more.chunks(SOURCES_AT_ONCE) {
                let mut tasks = tokio::task::JoinSet::new();
                for (index, source) in batch.iter().enumerate() {
                    let inner = Arc::clone(self);
                    let route = Arc::clone(route);
                    let request = source_request(base, source);
                    tasks.spawn(async move { (index, inner.source(&route, request).await) });
                }
                let mut found: Vec<Option<Result<Option<Read>>>> =
                    (0..batch.len()).map(|_| None).collect();
                while let Some(joined) = tasks.join_next().await {
                    let (index, result) = joined.map_err(|error| {
                        Error::Other(
                            format!("fetching a release time source failed: {error}").into(),
                        )
                    })?;
                    found[index] = Some(result);
                }
                for (source, result) in batch.iter().zip(found) {
                    match result.unwrap_or(Ok(None)) {
                        Ok(Some(read)) => {
                            held_room.extend(read.held);
                            sources.push(Sourced {
                                source: source.clone(),
                                document: Some(read.document),
                            });
                        }
                        Ok(None) => sources.push(Sourced {
                            source: source.clone(),
                            document: None,
                        }),
                        Err(Error::Invalid(why)) => {
                            return Ok(Err(bad_times(&source.path, &why)));
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        Ok(Err(bad_times(
            &base.path,
            &format!("they need more than {MAX_ROUNDS} rounds of further documents"),
        )))
    }

    /// A further document for release times: served to the fetcher, read whole; `None` when
    /// upstream does not have it. [`Error::Invalid`] when it cannot be had otherwise.
    async fn source(self: Arc<Self>, route: &Arc<Route>, request: Request) -> Result<Option<Read>> {
        let plan = route.protocol.classify(&request)?;
        cacheable(&request, &plan)?;
        let path = request.path.clone();
        let response = Arc::clone(&self)
            .cached(
                Arc::clone(route),
                request,
                plan,
                Lookup::For("release_time"),
            )
            .await?;
        match self.read(&path, response).await {
            Ok(Ok((document, held))) => Ok(Some(Read { document, held })),
            Ok(Err(answer)) => Err(Error::Invalid(format!(
                "it was answered {}",
                answer.status()
            ))),
            Err(Error::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Stores a filtered document as the entry `key`, with its codings when its document has
    /// them.
    #[expect(clippy::too_many_arguments, reason = "the entry's parts")]
    async fn store_filtered(
        &self,
        route: &Route,
        base_plan: &Plan,
        key: &EntryKey,
        document: Document,
        made_from: Digest,
        fetched_at: Option<SystemTime>,
        judgement: &min_age::Judgement,
    ) -> Option<Entry> {
        let now = SystemTime::now();
        let digest = self.document_digest(&document.body).await.ok()?;
        // The same filtered bytes as before keep their `Last-Modified`, so a client asking with
        // `If-Modified-Since` (Composer) gets 304; new ones are modified now, whatever the
        // document's own date, since a version maturing changes them while it stays the same.
        let previous = match self.lookup(key).await {
            Ok(Some(Cached::Entry(entry))) => Some(Arc::unwrap_or_clone(entry)),
            _ => None,
        };
        let last_modified = match previous {
            Some(previous) if previous.digest == digest => previous.validators.last_modified,
            _ => Some(httpdate::fmt_http_date(now)),
        };
        // The document's own fields as it was served to the fetcher, but those that describe that
        // answer rather than the document (its length, coding, validators, staleness): the
        // filtered entry has its own.
        let mut headers = Headers::new();
        for (name, value) in document.headers.iter() {
            let answer_only = ANSWER_FIELDS.contains(&name)
                || name.starts_with("cachedaddy-")
                || (name == "vary" && value.trim().eq_ignore_ascii_case("accept-encoding"));
            if !answer_only {
                headers.append(name, value);
            }
        }
        headers.append(FILTERED_OF, made_from.to_string());
        if let Some(at) = fetched_at {
            headers.append(FILTERED_AT, unix_ms(at).to_string());
        }
        if let Some(until) = judgement.until {
            headers.append(FILTERED_UNTIL, unix_ms(until).to_string());
        }
        headers.append(FILTERED_HELD, judgement.held.len().to_string());
        let entry = Entry {
            digest,
            size: document.body.len() as u64,
            headers,
            validators: Validators {
                // The protocol's, for clients that check the bytes against it; else the core's,
                // made of the digest when served.
                etag: route.protocol.written_etag(base_plan, &document.body),
                last_modified,
            },
            fetched_at: now,
            last_used: now,
            group: base_plan.group.clone(),
        };
        if !self
            .commit(route, key, entry.clone(), once(document.body.clone()), None)
            .await
        {
            return None;
        }
        if Self::coded(route, base_plan) {
            self.derive(route, key, &entry, coded::Source::Bytes(document.body))
                .await;
        }
        Some(entry)
    }

    /// The filtered entry, renewed to the document's latest fetch (a revalidation that found it
    /// unchanged): only its fields change.
    async fn renew_filtered(
        &self,
        route: &Route,
        key: &EntryKey,
        entry: Entry,
        fetched_at: Option<SystemTime>,
    ) -> Entry {
        let Some(at) = fetched_at else {
            return entry;
        };
        let stamp = unix_ms(at).to_string();
        if entry.headers.get(FILTERED_AT) == Some(stamp.as_str()) {
            return entry;
        }
        let mut headers = Headers::new();
        for (name, value) in entry.headers.iter() {
            if name != FILTERED_AT {
                headers.append(name, value);
            }
        }
        headers.append(FILTERED_AT, stamp);
        let renewed = Entry { headers, ..entry };
        match self.metadata.put_entry(key.clone(), renewed.clone()).await {
            Ok(()) => {
                self.memory
                    .insert(key.clone(), Cached::Entry(Arc::new(renewed.clone())));
                renewed
            }
            Err(error) => {
                warn!(cache = %route.name, key = %key.key, %error, "cannot renew a filtered entry");
                renewed
            }
        }
    }

    /// Serves a filtered entry: fresh no longer than its document, nor past its first held
    /// version's maturity.
    #[expect(clippy::too_many_arguments, reason = "the entry and how fresh it is")]
    async fn serve_filtered(
        &self,
        route: &Route,
        request: &Request,
        base_plan: &Plan,
        key: &EntryKey,
        entry: &Entry,
        left: Duration,
        warning: Option<HeaderValue>,
        now: SystemTime,
    ) -> Result<Option<Response>> {
        let (pin, _) = self.pins.pin(Some(key), Some(entry.digest)).await;
        let Some(mut response) = self
            .serve_entry(route, request, base_plan, key, entry, None, pin)
            .await?
        else {
            self.memory.remove(key);
            return Ok(None);
        };
        let until = entry
            .headers
            .get(FILTERED_UNTIL)
            .and_then(from_ms)
            .map(|until| until.duration_since(now).unwrap_or_default());
        let left = until.map_or(left, |until| until.min(left));
        if matches!(base_plan.class, Class::Mutable { .. }) {
            let freshness = cachedaddy_api::Freshness::Remaining(left);
            let upstream = entry.headers.get("cache-control");
            match route
                .protocol
                .cache_control(base_plan, freshness, upstream)
                .and_then(|value| HeaderValue::from_str(&value).ok())
            {
                Some(value) => {
                    response.headers_mut().insert(header::CACHE_CONTROL, value);
                }
                None => {
                    response.headers_mut().remove(header::CACHE_CONTROL);
                }
            }
        }
        if let Some(warning) = warning {
            response.headers_mut().insert(header::WARNING, warning);
        }
        let held = entry
            .headers
            .get(FILTERED_HELD)
            .and_then(|held| held.parse().ok())
            .unwrap_or(0);
        let response = with_outcome(response, "filtered", None);
        let response = with_served(response, key, Some(entry.fetched_at), None);
        Ok(Some(with_note(response, "filtered", held)))
    }

    /// Judges a listing in report mode: logged and counted once per change, served as it is.
    #[expect(clippy::too_many_arguments, reason = "the listing and its keys")]
    async fn report_listing(
        self: &Arc<Self>,
        route: &Arc<Route>,
        base: &Request,
        base_plan: &Plan,
        base_key: &EntryKey,
        key: &EntryKey,
        listing: &Listing,
        age: Duration,
    ) -> Result<()> {
        let now = SystemTime::now();
        let known = self
            .aged
            .reported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .copied()
            .filter(|known| known.until.is_none_or(|until| now < until));
        if let Some(Cached::Entry(entry)) = self.lookup(base_key).await?
            && known.is_some_and(|known| known.entry == Some(entry.digest))
        {
            return Ok(());
        }
        let response = Arc::clone(self)
            .cached(
                Arc::clone(route),
                base.clone(),
                base_plan.clone(),
                Lookup::For("release_time"),
            )
            .await?;
        let read = match self.read(&base.path, response).await {
            Ok(Ok((document, held))) => Read { document, held },
            // Nothing to judge: the request is served as it would be.
            Ok(Err(_)) | Err(Error::NotFound) => return Ok(()),
            Err(error) => return Err(error),
        };
        let content = self.document_digest(&read.document.body).await?;
        let entry = match self.lookup(base_key).await? {
            Some(Cached::Entry(entry)) => Some(entry.digest),
            _ => None,
        };
        let remember = |until| {
            let mut reported = self
                .aged
                .reported
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if reported.len() >= MAX_REPORTED {
                reported.clear();
            }
            reported.insert(
                key.clone(),
                Reported {
                    entry,
                    content,
                    until,
                },
            );
        };
        if let Some(known) = known
            && known.content == content
        {
            // The same document, judged already: only its entry is learned.
            remember(known.until);
            return Ok(());
        }
        let cutoff = now.checked_sub(age).unwrap_or(SystemTime::UNIX_EPOCH);
        let releases = match self
            .release_times(route, base, read.document, cutoff)
            .await?
        {
            Ok((releases, _)) => releases,
            Err(answer) => {
                warn!(cache = %route.name, package = %listing.package, status = answer.status().as_u16(), "min_age report: cannot read the release times; enforcing would answer this");
                return Ok(());
            }
        };
        let judgement = min_age::judge(&releases, age, now);
        if !judgement.held.is_empty() {
            self.count_withheld(route, "version", Mode::Report, judgement.held.len() as u64);
            info!(cache = %route.name, package = %listing.package, held = judgement.held.len(), versions = %judgement.held.join(" "), "min_age report: versions enforcing would leave out of a listing");
        }
        remember(judgement.until);
        Ok(())
    }

    /// Judges an artefact: refused while its version is held (logged only, in report mode).
    async fn artefact(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        plan: &Plan,
        policy: &Policy,
        artefact: &Artefact,
        age: Duration,
    ) -> Result<Judged> {
        let now = SystemTime::now();
        let released = match artefact.released {
            Some(at) => Some(Released::At(at)),
            None if plan.class == Class::Dependent => None,
            None => match self
                .lookup(&entry_key(route, plan, &request.base_url))
                .await?
            {
                Some(Cached::Entry(entry)) => entry
                    .headers
                    .get(RELEASED)
                    .and_then(from_ms)
                    .map(Released::At),
                _ => None,
            },
        };
        let released = match released {
            Some(released) => released,
            None => match self
                .artefact_time(route, request, artefact, age, now)
                .await?
            {
                Ok(released) => released,
                Err(answer) => return Ok(Judged::Answer(answer)),
            },
        };
        if !min_age::held(released, age, now) {
            return Ok(Judged::Serve(match released {
                Released::At(at) => Some(at),
                Released::Unknown => None,
            }));
        }
        let when = match released {
            Released::At(at) => format!(
                "was released {} hours ago, less than {}",
                hours_ago(at, now),
                HumanAge(age)
            ),
            Released::Unknown => "has no release time the cache can read".to_owned(),
        };
        if policy.mode() == Mode::Report {
            self.count_withheld(route, "artefact", Mode::Report, 1);
            info!(cache = %route.name, package = %artefact.package, version = %artefact.version, path = %request.path, "min_age report: an artefact enforcing would refuse");
            return Ok(Judged::Serve(None));
        }
        self.count_withheld(route, "artefact", Mode::Enforce, 1);
        info!(cache = %route.name, package = %artefact.package, version = %artefact.version, path = %request.path, "min_age: artefact refused");
        Ok(Judged::Answer(self.refusal(
            route,
            request,
            &format!(
                "withheld by min_age: {} {} {when}",
                artefact.package, artefact.version
            ),
            1,
        )))
    }

    /// An artefact's release time from its listing; a version the listing does not name is of
    /// unknown time.
    async fn artefact_time(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        artefact: &Artefact,
        age: Duration,
        now: SystemTime,
    ) -> Result<std::result::Result<Released, Response>> {
        let base = source_request(request, &artefact.listing);
        let plan = route.protocol.classify(&base)?;
        // A listing whose own path is in another document (a conda package's shard, by the hash
        // its subdir's shard index gives): planned from that one first.
        let plan = if plan.class == Class::Dependent {
            match self.resolve(route, &base).await {
                Ok(Ok(plan)) => plan,
                Ok(Err(answer)) => return Ok(Err(answer)),
                // No listing: no such package, so no such artefact either.
                Err(Error::NotFound) => return Ok(Ok(Released::Unknown)),
                Err(error) => return Err(error),
            }
        } else {
            plan
        };
        cacheable(&base, &plan)?;
        let response = Arc::clone(self)
            .cached(
                Arc::clone(route),
                base.clone(),
                plan,
                Lookup::For("release_time"),
            )
            .await?;
        let read = match self.read(&base.path, response).await {
            Ok(Ok((document, held))) => Read { document, held },
            Ok(Err(answer)) => return Ok(Err(answer)),
            // No listing: no such package, so no such artefact either.
            Err(Error::NotFound) => return Ok(Ok(Released::Unknown)),
            Err(error) => return Err(error),
        };
        let cutoff = now.checked_sub(age).unwrap_or(SystemTime::UNIX_EPOCH);
        let releases = match self
            .release_times(route, &base, read.document, cutoff)
            .await?
        {
            Ok((releases, _)) => releases,
            Err(answer) => return Ok(Err(answer)),
        };
        drop(read.held);
        Ok(Ok(releases
            .into_iter()
            .find(|(version, _)| *version == artefact.version)
            .map_or(Released::Unknown, |(_, released)| released)))
    }

    /// The refusal of something held, with the protocol's status.
    fn refusal(&self, route: &Route, request: &Request, message: &str, held: usize) -> Response {
        let status = StatusCode::from_u16(route.protocol.withheld_status(request))
            .ok()
            .filter(StatusCode::is_client_error)
            .unwrap_or(StatusCode::NOT_FOUND);
        let _ = self;
        with_note(
            with_outcome(plain(status, message), "withheld", None),
            "withheld",
            held,
        )
    }

    /// Counts held versions or refused artefacts.
    fn count_withheld(&self, route: &Route, what: &'static str, mode: Mode, count: u64) {
        let [cache, ecosystem] = attributes(route);
        self.metrics.policy.withheld.add(
            count,
            &[
                cache,
                ecosystem,
                KeyValue::new("what", what),
                KeyValue::new("mode", mode.as_str()),
            ],
        );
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

/// An age for a message: whole days, else hours, else minutes.
struct HumanAge(Duration);

impl std::fmt::Display for HumanAge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seconds = self.0.as_secs();
        if seconds >= 86_400 && seconds.is_multiple_of(86_400) {
            write!(f, "{}d", seconds / 86_400)
        } else if seconds >= 3600 && seconds.is_multiple_of(3600) {
            write!(f, "{}h", seconds / 3600)
        } else {
            write!(f, "{}m", seconds / 60)
        }
    }
}
