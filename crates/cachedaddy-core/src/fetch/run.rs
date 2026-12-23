//! The fetch task: its lease, a revalidation, the plan's upstreams in order, and what a
//! refusal or a failure leaves (a remembered 404, a hold, the stale copy served); with the
//! guards that leave the in-flight map and release the lease however the task ends.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use bytes::{Bytes, BytesMut};
use cachedaddy_api::{
    Acquired, CacheName, Entry, EntryKey, Error, Lease, LeaseKey, Method, UpstreamRequest,
    Validators,
};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use super::flight::{Flight, Guard, Settled};
use super::hot::Hot;
use super::kept_headers;
use super::memory::{Cached, Missing};
use super::stream::next;
use super::upstream::{Answer, Failure};
use super::{
    AbortOnDrop, Counted, FETCH_BUFFER, HELD_POLL, HELD_POLL_MAX, Inner, Job, MAX_MISSING,
    RENEW_FLOOR, Renewal, checksums, coding, waits,
};
use super::{append, upstream_body, validators};
use super::{once, renewed_headers, stale_allowed};
use crate::hashing::HashedKey;
use crate::leases::Holding;
use crate::metrics::Count;

/// The status for an upstream that did not answer: 504 when it gave no response in time, else
/// 502.
fn unreachable_status(message: &str) -> StatusCode {
    if message.contains("no response within") {
        StatusCode::GATEWAY_TIMEOUT
    } else {
        StatusCode::BAD_GATEWAY
    }
}

/// Takes a fetch out of the in-flight map when its task ends, however it ends, and says so.
struct Leave {
    inner: Arc<Inner>,
    key: EntryKey,
    flight: Arc<Flight>,
}

impl Drop for Leave {
    fn drop(&mut self) {
        {
            let mut flights = self
                .inner
                .flights
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if flights
                .get(&self.key)
                .is_some_and(|f| Arc::ptr_eq(f, &self.flight))
            {
                flights.remove(&self.key);
                let number = self
                    .flight
                    .number
                    .load(std::sync::atomic::Ordering::Relaxed);
                self.inner.flying.leave(&self.key, number, flights.len());
            }
        }
        self.inner.left.send_replace(());
    }
}

/// A fetch's lease while the fetch runs. The renewal task keeps `latest` the latest renewal, and
/// that is what is released (the coordinator names a lease by its token, so the grant itself
/// would do too, but nothing relies on it): when the fetch ends, or, when its task is stopped (a
/// shutdown past its grace, a panic) before it released, from a task of its own that the shutdown
/// waits for. So another replica never waits for a stopped fetch's lease to lapse.
struct HeldLease {
    inner: Arc<Inner>,
    latest: Arc<Mutex<Lease>>,
    released: bool,
}

impl HeldLease {
    fn latest(&self) -> Lease {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn release(mut self, cache: &CacheName) {
        let result = self.inner.coordinator.release(self.latest()).await;
        self.released = true;
        if let Err(error) = result {
            warn!(%cache, %error, "cannot release the fetch's lease");
        }
    }
}

impl Drop for HeldLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let lease = self.latest();
        let inner = Arc::clone(&self.inner);
        inner.releasing.send_modify(|n| *n += 1);
        runtime.spawn(async move {
            if let Err(error) = inner.coordinator.release(lease).await {
                warn!(%error, "cannot release a stopped fetch's lease");
            }
            inner.releasing.send_modify(|n| *n -= 1);
        });
    }
}

impl Inner {
    /// The fetch task: lease, fetch, settle, release, and leave the in-flight map (also when
    /// it panics or is stopped at shutdown).
    pub(super) async fn run(self: Arc<Self>, flight: Arc<Flight>, mut job: Job) {
        let _leave = Leave {
            inner: Arc::clone(&self),
            key: job.key.clone(),
            flight: Arc::clone(&flight),
        };
        let guard = Guard(Arc::clone(&flight));
        let lease_key = LeaseKey::fetch(job.key.clone());
        // Another replica holding the lease is fetching the key. With an internal listener this
        // fetch streams that replica's body as it lands (once per owner; the holder commits).
        // Otherwise, or if that fails before a body starts, it waits for that lease to be
        // released (the owner releases only after its commit) or to lapse, then takes it: if
        // the owner committed, the entry is served from the shared stores; if it did not (its
        // fetch failed, or it died), this replica fetches. So a key is fetched once across
        // replicas, and no client gets a 503 for it.
        let mut waited = false;
        let mut pause = HELD_POLL;
        let mut asked: Option<String> = None;
        loop {
            match self.coordinator.acquire(lease_key.clone()).await {
                Ok(Acquired::Granted(lease)) => {
                    // Declared first, so dropped last: a stopped task's renewal stops before
                    // its lease is released.
                    let held = HeldLease {
                        inner: Arc::clone(&self),
                        latest: Arc::new(Mutex::new(lease)),
                        released: false,
                    };
                    if waited && let Some(entry) = self.committed_elsewhere(&job).await {
                        held.release(&job.route.name).await;
                        flight.settle(Settled::Entry {
                            entry,
                            result: "coalesced",
                            stored: true,
                        });
                        break;
                    }
                    let renewing = AbortOnDrop(tokio::spawn({
                        let inner = Arc::clone(&self);
                        let latest = Arc::clone(&held.latest);
                        async move { inner.renew(&latest).await }
                    }));
                    // Read beside the object's own request, so a checksum file fetched from
                    // upstream costs no round trip before it.
                    let documents = if job.stale.is_none()
                        && job.plan.expected_digest.is_none()
                        && job.checksums.is_empty()
                    {
                        job.route
                            .protocol
                            .checksum_documents(&job.request, &job.plan)
                    } else {
                        Vec::new()
                    };
                    if waits::refused(&flight, &job, &documents) {
                        drop(renewing);
                        held.release(&job.route.name).await;
                        break;
                    }
                    if !documents.is_empty() {
                        let object = checksums::Wanted {
                            route: Arc::clone(&job.route),
                            request: job.request.clone(),
                            plan: job.plan.clone(),
                            key: job.key.clone(),
                        };
                        job.later = Mutex::new(Some(tokio::spawn(
                            Arc::clone(&self).document_checksums(object),
                        )));
                    }
                    self.fetch(&flight, &job).await;
                    // Checksum documents the object never needed (it was not found, or its
                    // fetch failed before its body) are still waited for: the fetch leaves only
                    // once nothing it started is running, so an idle fetcher has nothing in
                    // flight, and a shutdown's drain covers them.
                    let unused = job
                        .later
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take();
                    if let Some(unused) = unused {
                        let _ = unused.await;
                    }
                    drop(renewing);
                    held.release(&job.route.name).await;
                    break;
                }
                Ok(Acquired::Held { owner }) => {
                    if let Some(peer) = self.peer.get()
                        && asked.as_deref() != Some(owner.as_str())
                    {
                        asked = Some(owner.clone());
                        match self.stream_from(peer, &flight, &job, &owner).await {
                            Ok(()) => break,
                            Err(fallback) => self.fell_back(&job, &owner, &fallback),
                        }
                    }
                    if !waited {
                        debug!(cache = %job.route.name, key = %job.key.key, %owner, "another replica is fetching this; waiting for its commit");
                    }
                    waited = true;
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(HELD_POLL_MAX);
                }
                Err(error) => {
                    flight.settle(Settled::Status(
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!("service unavailable: no lease: {error}").into(),
                    ));
                    break;
                }
            }
        }
        drop(guard);
    }

    /// The entry another replica committed for the job while this one waited for its lease, if
    /// it did: one the job's plan accepts (its expected digest), newer than the stale entry the
    /// job would have revalidated.
    async fn committed_elsewhere(&self, job: &Job) -> Option<Entry> {
        let entry = match self.metadata.get_entry(job.key.clone()).await {
            Ok(entry) => entry?,
            Err(error) => {
                warn!(cache = %job.route.name, %error, "cannot look up another replica's commit; fetching");
                return None;
            }
        };
        let expected = job
            .plan
            .expected_digest
            .is_none_or(|digest| digest == entry.digest);
        let newer = job
            .stale
            .as_ref()
            .is_none_or(|stale| entry.fetched_at > stale.fetched_at);
        (expected && newer).then_some(entry)
    }

    /// Renews a lease well before it lapses, until aborted or the lease is lost, keeping `latest`
    /// the latest renewal.
    async fn renew(&self, latest: &Mutex<Lease>) {
        loop {
            let lease = latest
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            tokio::time::sleep((crate::leases::left(&lease) / 3).max(RENEW_FLOOR)).await;
            match self.coordinator.renew(lease).await {
                Ok(Some(renewed)) => {
                    *latest.lock().unwrap_or_else(PoisonError::into_inner) = renewed;
                }
                Ok(None) => {
                    warn!("a fetch's lease was lost: it lapsed and another replica took it over");
                    return;
                }
                Err(error) => warn!(%error, "cannot renew a fetch's lease"),
            }
        }
    }

    /// Fetches and settles.
    async fn fetch(&self, flight: &Arc<Flight>, job: &Job) {
        let route = &job.route;
        let Some(_buffers) = self.memory.reserve(FETCH_BUFFER).await else {
            flight.settle(Settled::Status(
                StatusCode::SERVICE_UNAVAILABLE,
                "service unavailable: the memory cap leaves no room for a fetch".into(),
            ));
            return;
        };
        let mut stale = job.stale.as_ref();
        if stale.is_some() {
            self.count(route, job.lookup, Counted::Revalidation);
        }
        if let Some(old) = stale
            && let Some(field) = route.protocol.head_validator(&job.plan)
        {
            match self.renewed_by_head(flight, job, old, field).await {
                Renewal::Settled => return,
                Renewal::Changed => {}
                Renewal::Gone => stale = None,
            }
        }
        loop {
            // A 304 for a copy whose bytes turn out to be gone, or a tail that does not append to
            // the copy, asks again without validators.
            if self.fetch_once(flight, job, stale).await {
                return;
            }
            stale = None;
        }
    }

    /// The plan's upstreams asked, with `stale`'s validators; for `appended`, only what follows
    /// it.
    async fn ask(
        &self,
        job: &Job,
        stale: Option<&Entry>,
        appended: Option<&Entry>,
    ) -> Result<Answer, Failure> {
        let route = &job.route;
        if let Some(old) = appended {
            self.client
                .first_range(
                    (route, job.plan.group.as_deref()),
                    &job.plan.upstreams,
                    Some(&old.validators),
                    Self::accept_encoding(route, &job.plan),
                    &append::tail_range(old.size),
                )
                .await
        } else {
            self.client
                .first(
                    (route, job.plan.group.as_deref()),
                    &job.plan.upstreams,
                    stale.map(|entry| &entry.validators),
                    &upstream_body(&job.request),
                    Self::accept_encoding(route, &job.plan),
                )
                .await
        }
    }

    /// One `GET` of the plan's upstreams, with `stale`'s validators, settled; `false` only for a
    /// 304 whose stale copy's bytes are gone from the blob store (another replica's sweep
    /// deleted them), or an append-only document's tail that does not append to its copy, so
    /// nothing is settled and the caller asks again without validators.
    async fn fetch_once(&self, flight: &Arc<Flight>, job: &Job, stale: Option<&Entry>) -> bool {
        let route = &job.route;
        // An append-only document is revalidated by what follows its copy.
        let appended = stale.filter(|old| {
            old.size > 0
                && !job.plan.rewrite
                && !Self::coded(route, &job.plan)
                && route.protocol.append_only(&job.plan)
        });
        let answer = self.ask(job, stale, appended).await;
        if let Ok(answer) = &answer {
            let _ = flight.upstream.set(answer.elapsed);
            flight.answer(answer.status);
        }
        match answer {
            // What follows the copy: appended to it, or the whole document asked for when it
            // does not append cleanly (a rewrite).
            Ok(answer) if answer.status == StatusCode::PARTIAL_CONTENT && appended.is_some() => {
                let _ = flight.upstream.set(answer.elapsed);
                if let Some(old) = appended {
                    return self.append(flight, job, old, answer).await;
                }
            }
            // Shorter than the copy: rewritten.
            Ok(answer)
                if answer.status == StatusCode::RANGE_NOT_SATISFIABLE && appended.is_some() =>
            {
                info!(cache = %route.name, key = %job.key.key, "the document is shorter than its copy: it was rewritten; fetching it whole");
                return false;
            }
            // A 204 to a plan that rewrites is a document with no body: the rewrite makes it what
            // clients are served (a module registry's download step names its answer in a field).
            Ok(answer)
                if answer.status == StatusCode::OK
                    || (answer.status == StatusCode::NO_CONTENT && job.plan.rewrite) =>
            {
                if let Some(old) = stale
                    && route.protocol.older(
                        &job.plan,
                        &old.headers,
                        &kept_headers(route, &job.plan, &answer.headers),
                    )
                {
                    // A lagging upstream: the newer entry stays, served as stale, not renewed.
                    info!(cache = %route.name, key = %job.key.key, "upstream answered with an older document than the cached one; keeping the cached one");
                    flight.settle(Settled::Stale(old.clone()));
                    return true;
                }
                self.count(route, job.lookup, Counted::Miss);
                if job.plan.rewrite {
                    self.rewrite(flight, job, answer).await;
                } else {
                    self.stream(flight, job, answer).await;
                }
            }
            Ok(answer) if answer.status == StatusCode::NOT_MODIFIED && stale.is_some() => {
                self.count(route, job.lookup, Counted::NotModified);
                if let Some(old) = stale
                    && self.renew_entry(flight, job, old, &answer.headers).await == Renewal::Gone
                {
                    return false;
                }
            }
            Ok(answer) if matches!(answer.status, StatusCode::NOT_FOUND | StatusCode::GONE) => {
                let status = answer.status;
                let kept = self
                    .missing_answer(answer, job.route.protocol.stored_fields())
                    .await;
                self.remember_missing(flight, job, status, None, kept);
            }
            // Still refused once the token flow ran.
            Ok(answer)
                if matches!(
                    answer.status,
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ) =>
            {
                self.refused(flight, job, answer.status);
            }
            // Any other client error: upstream's answer about the request, passed on.
            Ok(answer)
                if answer.status.is_client_error()
                    && answer.status != StatusCode::TOO_MANY_REQUESTS =>
            {
                self.rejected(flight, job, answer).await;
            }
            // A 5xx, a 429 that held nothing, a redirect not followed, a 304 to no validators.
            Ok(answer) => {
                let failure = format!("upstream answered {}", answer.status);
                self.failed(flight, job, &failure, StatusCode::BAD_GATEWAY);
            }
            Err(Failure::Unreachable(message)) => {
                self.failed(flight, job, &message, unreachable_status(&message));
            }
            Err(Failure::Held { message, until }) => Self::held(flight, job, &message, until),
            Err(Failure::Refused(message)) => {
                flight.settle(Settled::Status(
                    StatusCode::BAD_GATEWAY,
                    format!("bad gateway: {message}").into(),
                ));
            }
        }
        true
    }

    /// Asks the plan's upstreams with `HEAD` whether a stale entry still holds, for a protocol
    /// whose upstream counts `GET`s ([`cachedaddy_api::Protocol::head_validator`]): a `304`, or
    /// a `200` whose `field` equals the entry's, renews it; an unreachable upstream or a 5xx
    /// fails it as a `GET` would (the stale copy is served). Either way the flight is settled.
    /// Otherwise (it changed, a 404, a refused token flow) the usual `GET` follows; and if the
    /// stale copy's bytes are gone, a `GET` without its validators.
    async fn renewed_by_head(
        &self,
        flight: &Flight,
        job: &Job,
        old: &Entry,
        field: &str,
    ) -> Renewal {
        let route = &job.route;
        let heads: Vec<UpstreamRequest> = job
            .plan
            .upstreams
            .iter()
            .map(|upstream| UpstreamRequest {
                method: Method::Head,
                ..upstream.clone()
            })
            .collect();
        let answer = match self
            .client
            .first(
                (route, job.plan.group.as_deref()),
                &heads,
                Some(&old.validators),
                &Bytes::new(),
                Self::accept_encoding(route, &job.plan),
            )
            .await
        {
            Ok(answer) if answer.status.is_server_error() => {
                let failure = format!("upstream answered {}", answer.status);
                self.failed(flight, job, &failure, StatusCode::BAD_GATEWAY);
                return Renewal::Settled;
            }
            Ok(answer) => answer,
            // Unreachable: a GET would fare no better, so the stale copy is served now.
            Err(Failure::Unreachable(message)) => {
                self.failed(flight, job, &message, unreachable_status(&message));
                return Renewal::Settled;
            }
            Err(Failure::Held { message, until }) => {
                Self::held(flight, job, &message, until);
                return Renewal::Settled;
            }
            Err(Failure::Refused(_)) => return Renewal::Changed,
        };
        let unchanged = answer.status == StatusCode::NOT_MODIFIED
            || (answer.status == StatusCode::OK
                && answer
                    .headers
                    .get(field)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|value| old.headers.get(field) == Some(value)));
        if !unchanged {
            return Renewal::Changed;
        }
        let _ = flight.upstream.set(answer.elapsed);
        flight.answer(answer.status);
        let headers = answer.headers.clone();
        // A HEAD has no body; reading its end records the call's duration.
        let _ = answer.read_whole(0, &self.metrics).await;
        self.metrics
            .requests
            .tallies
            .add(route, Count::NotModified, 1);
        self.renew_entry(flight, job, old, &headers).await
    }

    /// A 304: the stale entry is fresh again, with any validators the answer brought; or, if its
    /// bytes are gone from the blob store, [`Renewal::Gone`] and nothing settled. The renewal
    /// refers to the bytes again, so it is recorded under the blob's lease once they are seen to
    /// be there, as a commit is: another replica may have evicted the stale entry, and its sweep
    /// may be deleting them.
    async fn renew_entry(
        &self,
        flight: &Flight,
        job: &Job,
        old: &Entry,
        headers: &HeaderMap,
    ) -> Renewal {
        let fresh = validators(headers);
        let now = SystemTime::now();
        // A rewritten document's fields came out of `Protocol::rewrite` with its body (an API
        // listing's `Link` pointed at the cache), so they stay as stored.
        let renewed: &[&str] = if job.plan.rewrite {
            &[]
        } else {
            job.route.protocol.stored_fields()
        };
        let entry = Entry {
            headers: renewed_headers(&old.headers, headers, renewed),
            validators: Validators {
                etag: fresh.etag.or_else(|| old.validators.etag.clone()),
                last_modified: fresh
                    .last_modified
                    .or_else(|| old.validators.last_modified.clone()),
            },
            fetched_at: now,
            last_used: now,
            ..old.clone()
        };
        let recorded = async {
            let blob = Holding::acquire(&self.coordinator, LeaseKey::Blob(entry.digest)).await?;
            if self.blob.head(entry.digest).await?.is_none() {
                return Ok(false);
            }
            self.metadata
                .put_entry(job.key.clone(), entry.clone())
                .await?;
            blob.release().await;
            Ok::<_, Error>(true)
        }
        .await;
        let stored = match recorded {
            Ok(true) => true,
            Ok(false) => {
                info!(cache = %job.route.name, key = %job.key.key, "the copy upstream confirmed is gone from the blob store; fetching it whole");
                self.memory.remove(&HashedKey::new(job.key.clone()));
                return Renewal::Gone;
            }
            Err(error) => {
                error!(cache = %job.route.name, key = %job.key.key, %error, "cannot renew an entry");
                false
            }
        };
        self.memory.insert(
            HashedKey::new(job.key.clone()),
            Cached::Entry(Hot::new(entry.clone())),
        );
        flight.settle(Settled::Entry {
            entry,
            result: "revalidated",
            stored,
        });
        Renewal::Settled
    }

    /// A 401 or 403 that remains after the token flow: the protocol says what the client is
    /// told ([`cachedaddy_api::Protocol::upstream_refused`]), remembered like a 404; by default
    /// a 502. Never the upstream's challenge, which would send the client to log in to the cache.
    fn refused(&self, flight: &Flight, job: &Job, upstream: StatusCode) {
        let refusal = job
            .route
            .protocol
            .upstream_refused(&job.plan, upstream.as_u16())
            .and_then(|refusal| {
                StatusCode::from_u16(refusal.status)
                    .ok()
                    .filter(StatusCode::is_client_error)
                    .map(|status| (status, refusal.message))
            });
        if let Some((status, message)) = refusal {
            self.remember_missing(flight, job, status, Some(message), None);
            return;
        }
        let failure = format!("upstream answered {upstream}");
        let url = job.plan.upstreams.last().map_or("", |u| u.url.as_str());
        self.unanswered(&job.route, url, &failure, StatusCode::BAD_GATEWAY);
        flight.settle(Settled::Status(
            StatusCode::BAD_GATEWAY,
            format!("bad gateway: {failure}").into(),
        ));
    }

    /// Upstream's answer to a request it rejects, a 4xx other than those the fetch handles
    /// itself (401, 403, 404, 410, 429): a 400 for a path it does not serve, a 405, a 406, a
    /// 422. Passed on with upstream's own body when that is small and says something, else
    /// worded by the core; never remembered, and never a 502, which would blame upstream for an
    /// answer it gave (the docs, *Other upstream answers*).
    async fn rejected(&self, flight: &Flight, job: &Job, answer: Answer) {
        let status = answer.status;
        debug!(cache = %job.route.name, key = %job.key.key, status = status.as_u16(), "upstream rejected the request; passing its answer on");
        match self
            .missing_answer(answer, job.route.protocol.stored_fields())
            .await
        {
            Some(kept) => flight.settle(Settled::Missing(status, kept)),
            None => flight.settle(Settled::Status(
                status,
                format!(
                    "{}: upstream answered {status}",
                    status
                        .canonical_reason()
                        .unwrap_or("rejected")
                        .to_lowercase()
                )
                .into(),
            )),
        }
    }

    /// Upstream's body for a 404, a 410 or another 4xx it rejects a request with
    /// ([`Inner::rejected`]), kept to answer with when it is small (at most
    /// [`MAX_MISSING`] once decoded, coded or not) and says something; else `None`, and the core
    /// words the answer. It costs no more than the round trip already made, and it is what the
    /// ecosystem's clients show: Go prints a `text/plain` answer's first lines (`unknown
    /// revision`), npm and cargo a JSON error's message, OCI clients `{"errors":[...]}`. The
    /// protocol's stored fields (`extra`) it carries are kept with it, for clients that read the
    /// reason from them (the Hugging Face Hub's `X-Error-Code`), also when its body is empty.
    async fn missing_answer(&self, answer: Answer, extra: &[&str]) -> Option<Arc<Missing>> {
        let content_type = answer.headers.get(header::CONTENT_TYPE).cloned();
        let fields: Vec<(HeaderName, HeaderValue)> = extra
            .iter()
            .filter_map(|name| HeaderName::from_bytes(name.as_bytes()).ok())
            .flat_map(|name| {
                answer
                    .headers
                    .get_all(&name)
                    .iter()
                    .map(|value| (name.clone(), value.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let value = answer
            .headers
            .get(header::CONTENT_ENCODING)
            .map(|v| v.to_str().unwrap_or("?"));
        let coding = match coding::Form::of(value) {
            coding::Form::Identity => None,
            coding::Form::Coded(coding) => Some(coding),
            // A coding the cache does not decode: not kept.
            coding::Form::Other => return None,
        };
        let body = answer.read_whole(MAX_MISSING, &self.metrics).await.ok()?;
        let body = match coding {
            None => body,
            Some(coding) => {
                let _decoder = self.memory.try_reserve(coding.decoder_memory())?;
                let mut decoded = coding::decode(coding, once(body));
                let mut all = BytesMut::new();
                while let Some(chunk) = next(&mut decoded).await {
                    all.extend_from_slice(&chunk.ok()?);
                    if all.len() > MAX_MISSING {
                        return None;
                    }
                }
                all.freeze()
            }
        };
        if body.iter().all(u8::is_ascii_whitespace) && fields.is_empty() {
            return None;
        }
        Some(Arc::new(Missing {
            content_type,
            body,
            fields,
        }))
    }

    /// A 404 or 410 (with upstream's own `answer` if it was kept), or a protocol's answer to a
    /// final 401 or 403 (with its `message`): remembered for the negative TTL (R5), and
    /// answered.
    fn remember_missing(
        &self,
        flight: &Flight,
        job: &Job,
        status: StatusCode,
        message: Option<String>,
        answer: Option<Arc<Missing>>,
    ) {
        let route = &job.route;
        let ttl = route
            .fetch
            .negative_ttl
            .map_or_else(|| route.protocol.negative_ttl(), |ttl| ttl.0);
        if !ttl.is_zero()
            && let Some(until) = Instant::now().checked_add(ttl)
        {
            self.memory.insert(
                HashedKey::new(job.key.clone()),
                Cached::Negative {
                    status: status.as_u16(),
                    message: message.as_deref().map(Arc::from),
                    answer: answer.clone(),
                    until,
                },
            );
        }
        if let Some(answer) = answer {
            flight.settle(Settled::Missing(status, answer));
            return;
        }
        let message = message.unwrap_or_else(|| {
            format!(
                "{}: upstream has no such object",
                status.canonical_reason().unwrap_or("not found")
            )
            .to_lowercase()
        });
        flight.settle(Settled::Status(status, message.into()));
    }

    /// Every upstream of the plan is held until `until` ([`hold`]): serve the stale copy if
    /// there is one still allowed, else 503 with a `Retry-After` of what is left of the hold.
    fn held(flight: &Flight, job: &Job, failure: &str, until: SystemTime) {
        if let Some(entry) = job
            .stale
            .as_ref()
            .filter(|entry| stale_allowed(&job.route, &job.plan, entry, SystemTime::now()))
        {
            debug!(cache = %job.route.name, key = %job.key.key, error = failure, "the upstream is held; serving the stale copy");
            flight.settle(Settled::Stale(entry.clone()));
            return;
        }
        debug!(cache = %job.route.name, key = %job.key.key, error = failure, "the upstream is held; answering 503");
        flight.settle(Settled::Held(
            until,
            format!("service unavailable: {failure}; try again later").into(),
        ));
    }

    /// Every upstream failed: serve the stale copy if there is one still allowed (R19), else
    /// `status`.
    fn failed(&self, flight: &Flight, job: &Job, failure: &str, status: StatusCode) {
        let allowed = job
            .stale
            .as_ref()
            .is_some_and(|entry| stale_allowed(&job.route, &job.plan, entry, SystemTime::now()));
        if allowed && let Some(entry) = &job.stale {
            warn!(cache = %job.route.name, key = %job.key.key, error = failure, "upstream failed; serving the stale copy");
            flight.settle(Settled::Stale(entry.clone()));
        } else {
            let upstream = job.plan.upstreams.last().map_or("", |u| u.url.as_str());
            self.unanswered(&job.route, upstream, failure, status);
            flight.settle(Settled::Status(
                status,
                format!(
                    "{}: {failure}",
                    status.canonical_reason().unwrap_or("error")
                )
                .to_lowercase()
                .into(),
            ));
        }
    }
}
