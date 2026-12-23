//! Serving a request: the lookup (hot index, then the metadata store), a fresh entry from the
//! blob store, joining a fetch in flight or leading a new one, and a body streamed from its
//! spool (the docs, *A request, end to end*, steps 5 to 7).

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    ByteRange, ByteStream, CacheKey, Class, Digest, Entry, EntryKey, Error, Method, Plan, Request,
    Result, Secret,
};
use http::{HeaderValue, StatusCode, header};
use opentelemetry::KeyValue;
use tokio::task::JoinHandle;
use tracing::field::Empty;
use tracing::info_span;
use tracing::{Instrument as _, debug};

use super::dependent::Resolution;
use super::flight::{Flight, Settled, State, Streaming};
use super::hot::{Hot, ServedHead, hit_headers};
use super::length;
use super::memory::Cached;
use super::range::Wanted;
use super::spool::Slot;
use super::unmodified_since;
use super::upstream::Failure;
use super::{Counted, Held, Inner, Job, Lookup, aged, attributes};
use super::{header_map, heavy, held_response};
use super::{missing, none_match, plain, range};
use super::{remembered, stale_allowed, stored_headers, streamed_not_modified};
use super::{with_forward, with_outcome, with_served};
use crate::body::Body;
use crate::handler::{Forward, Fwd, Response};
use crate::hashing::HashedKey;
use crate::metrics::Count;
use crate::pins::Pin;
use crate::route::Route;
use crate::telemetry::SPANS;

impl Inner {
    pub(super) async fn serve(
        self: Arc<Self>,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
    ) -> Result<Response> {
        // A cache's minimum release age and denylist judge the request first: a listing is
        // served filtered, a held or denied artefact refused. The paths a hit does not take are
        // boxed, here and below, so a hit's future holds none of their state: a future is copied
        // whole into its box, and theirs made a hit's 8.7 KB.
        let mut released = None;
        if let Some(deny) = &route.deny
            && let Some(refused) = self.denied_artefact(&route, &request, &plan, deny)
        {
            return Ok(refused);
        }
        if route.min_age.is_some() || route.deny.is_some() {
            let (policy, deny) = (route.min_age.clone(), route.deny.clone());
            match Box::pin(self.aged(&route, &request, &plan, policy.as_deref(), deny.as_deref()))
                .await?
            {
                aged::Judged::Answer(response) => return Ok(*response),
                aged::Judged::Serve(at) => released = at,
            }
        }
        let plan = if plan.class == Class::Dependent {
            match Box::pin(self.resolve_any(&route, &request)).await? {
                Ok(Resolution::Plan(plan)) => plan,
                Ok(Resolution::Path(path)) => {
                    return Box::pin(self.serve_as(route, request, path)).await;
                }
                Err(response) => return Ok(response),
            }
        } else {
            plan
        };
        match plan.class {
            // Refused by `resolve`: one dependency, never a chain.
            Class::Dependent => Err(Error::NotFound),
            Class::Synthesised => Self::synthesised(&route, &request),
            Class::PassThrough => {
                Ok(Box::pin(self.pass_through(&route, &request, &plan, None)).await)
            }
            Class::Write => Box::pin(self.write(route, request, None)).await,
            Class::Immutable | Class::Mutable { .. } => {
                self.cached_released(route, request, plan, released, Lookup::Client)
                    .await
            }
        }
    }

    fn synthesised(route: &Route, request: &Request) -> Result<Response> {
        let document = route.protocol.synthesise(request)?;
        let mut headers = header_map(&document.headers);
        headers.insert(header::CONTENT_LENGTH, length(document.body.len() as u64));
        let body = if request.method == Method::Head {
            Body::empty()
        } else {
            Body::full(document.body)
        };
        let mut response = Response::new(body);
        *response.headers_mut() = headers;
        Ok(with_outcome(response, "synthesised", None))
    }

    /// Forwards a request upstream and streams the answer back, storing nothing. `uncached`
    /// for a miss passed through because there is no room to store it ([`super::uncached`]):
    /// its body is checked against these digests and every other the plan and the answer name,
    /// as a stored one would be, and it is counted under `uncached` rather than `pass`.
    pub(super) async fn pass_through(
        &self,
        route: &Route,
        request: &Request,
        plan: &Plan,
        uncached: Option<super::uncached::Checks>,
    ) -> Response {
        let (result, reason) = if uncached.is_some() {
            ("uncached", Fwd::UriMiss)
        } else {
            ("pass", Fwd::Bypass)
        };
        // Client credentials never go upstream (R22), but for a protocol that must forward them
        // to its own upstream (the Actions cache's artifact calls), and then only to its origin;
        // never on a cache with auth schemes, whose `Authorization` is a credential of this cache.
        let forwarded = (route.auth.is_empty()
            && route.protocol.forwards_authorization(request, plan))
        .then(|| request.headers.get("authorization").map(Secret::new))
        .flatten();
        let answer = self
            .client
            .first_as(
                (route, plan.group.as_deref()),
                &plan.upstreams,
                None,
                &request.body,
                "identity",
                forwarded.as_ref(),
            )
            .await;
        if forwarded.is_some() {
            let (result, status) = match &answer {
                Ok(answer) => ("answered", Some(answer.status.as_u16())),
                Err(Failure::Held { .. }) => ("failed_fast", None),
                Err(_) => ("unreachable", None),
            };
            let mut labels = vec![
                KeyValue::new("cache", route.name.as_str().to_owned()),
                KeyValue::new("result", result),
            ];
            if let Some(status) = status {
                labels.push(KeyValue::new("status", i64::from(status)));
            }
            self.metrics.upstream.forwarded.add(1, &labels);
        }
        let answer = match answer {
            Ok(answer) => answer,
            Err(Failure::Held { message, until }) => {
                self.metrics.upstream.held.add(1, &attributes(route));
                return with_outcome(
                    held_response(
                        until,
                        &format!("service unavailable: {message}; try again later"),
                    ),
                    result,
                    None,
                );
            }
            Err(failure) => {
                let upstream = plan.upstreams.last().map_or("", |u| u.url.as_str());
                self.unanswered(route, upstream, failure.message(), StatusCode::BAD_GATEWAY);
                return with_outcome(
                    plain(
                        StatusCode::BAD_GATEWAY,
                        &format!("bad gateway: {}", failure.message()),
                    ),
                    result,
                    None,
                );
            }
        };
        let upstream = Some(answer.elapsed);
        let status = answer.status;
        let mut headers = header_map(&stored_headers(
            &answer.headers,
            route.protocol.stored_fields(),
        ));
        // `Retry-After` too: a 429 or a 503 passed back tells its client when to come again.
        for name in [
            header::CONTENT_LENGTH,
            header::ETAG,
            header::LAST_MODIFIED,
            header::RETRY_AFTER,
        ] {
            if let Some(value) = answer.headers.get(&name) {
                headers.insert(name, value.clone());
            }
        }
        let checks = uncached
            .filter(|_| status.is_success())
            .map(|checks| checks.with_answer(route, plan, &answer.headers));
        let body = if request.method == Method::Head {
            Body::empty()
        } else {
            let body = ByteStream::new(answer.into_stream(&self.metrics));
            Body::stream(match checks {
                Some(checks) => checks.verified(body),
                None => body,
            })
        };
        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        with_forward(
            with_outcome(response, result, upstream),
            Forward::unstored(reason, status),
        )
    }

    /// The index's value for `key`, falling through to the metadata store. An entry read from
    /// the store joins the index only if no eviction ran meanwhile, so an entry read just before
    /// its eviction never outlives it in the index. One the index has held for longer than
    /// [`Inner::recheck`] is read from the store again: another replica may have evicted it.
    pub(super) async fn lookup(&self, key: &HashedKey) -> Result<Option<Cached>> {
        if let Some(cached) = self.memory.get_within(key, self.recheck()) {
            return Ok(Some(cached));
        }
        let epoch = self.pins.epoch();
        let entry = self.metadata.get_entry(EntryKey::clone(key)).await?;
        Ok(entry.map(|entry| {
            let cached = Cached::Entry(Hot::new(entry));
            self.pins.unchanged(epoch, || {
                self.memory.insert(key.clone(), cached.clone());
            });
            cached
        }))
    }

    /// [`Inner::lookup`] in a `lookup` span saying what it found.
    async fn traced_lookup(&self, route: &Route, key: &HashedKey) -> Result<Option<Cached>> {
        let span = info_span!(
            target: SPANS,
            "lookup",
            cachedaddy.cache = route.name.as_str(),
            cachedaddy.found = Empty,
        );
        let found = self.lookup(key).instrument(span.clone()).await?;
        span.record(
            "cachedaddy.found",
            match &found {
                Some(Cached::Entry(_)) => "entry",
                Some(Cached::Negative { .. }) => "negative",
                None => "none",
            },
        );
        Ok(found)
    }

    /// Whether an entry fetched at `fetched_at` is no older than every entry of `keys` that is
    /// cached ([`Plan::fresh_after`]): true for no keys, false when none of them is cached, and
    /// false while one of them is being fetched: its new copy reaches the index only once it is
    /// committed, after its clients already have it, and a client that has the new release may
    /// ask for its index before that.
    async fn after(
        &self,
        route: &Route,
        keys: &[CacheKey],
        fetched_at: SystemTime,
    ) -> Result<bool> {
        let mut any = keys.is_empty();
        for key in keys {
            let key = EntryKey {
                cache: route.name.clone(),
                key: key.clone(),
            };
            if self
                .flights
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(&key)
            {
                return Ok(false);
            }
            if let Some(Cached::Entry(other)) = self.lookup(&HashedKey::new(key.clone())).await? {
                if other.fetched_at > fetched_at {
                    return Ok(false);
                }
                any = true;
            }
        }
        Ok(any)
    }

    /// Counts what a lookup came to: in the request counters for a client's request, in
    /// `cachedaddy.lookups` (by `kind` and `result`) for a document read for another request.
    pub(super) fn count(&self, route: &Route, lookup: Lookup, outcome: Counted) {
        let requests = &self.metrics.requests;
        match lookup {
            Lookup::Client => {
                let count = match outcome {
                    Counted::Hit => Count::Hit,
                    Counted::Miss => Count::Miss,
                    Counted::Coalesced => Count::Coalesced,
                    Counted::Negative => Count::Negative,
                    Counted::Stale => Count::Stale,
                    Counted::Revalidation => Count::Revalidation,
                    Counted::NotModified => Count::NotModified,
                    Counted::RevalidateTimeout => Count::RevalidateTimeout,
                };
                requests.tallies.add(route, count, 1);
            }
            Lookup::For(kind) => {
                let [cache, ecosystem] = attributes(route);
                requests.lookups.add(
                    1,
                    &[
                        cache,
                        ecosystem,
                        KeyValue::new("kind", kind),
                        KeyValue::new("result", outcome.name()),
                    ],
                );
            }
        }
    }

    /// Serves a document the cache reads for another request (a dependency, release times, a
    /// checksum document, or the listing a filtered one is made from) as it serves a client:
    /// looked up, coalesced, revalidated, stale on upstream failure; counted as `lookup` says.
    pub(super) async fn cached(
        self: Arc<Self>,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
        lookup: Lookup,
    ) -> Result<Response> {
        self.cached_released(route, request, plan, None, lookup)
            .await
    }

    /// [`Inner::cached`], recording `released` (an artefact's release time, see [`aged`]) with
    /// the entry a fetch it leads commits.
    #[expect(
        clippy::too_many_lines,
        reason = "a request's way from lookup to a fetch, every turn of it read in one place"
    )]
    async fn cached_released(
        self: Arc<Self>,
        route: Arc<Route>,
        request: Request,
        plan: Plan,
        released: Option<SystemTime>,
        lookup: Lookup,
    ) -> Result<Response> {
        // A rewritten document names the cache as the client reached it, so each base URL (each
        // alias) has its own entry. Hashed once, here, for every map the request looks it up in.
        let key = HashedKey::new(EntryKey {
            cache: route.name.clone(),
            key: if plan.rewrite {
                CacheKey::new(format!("{}#base={}", plan.key, request.base_url))
            } else {
                plan.key.clone()
            },
        });
        // Whatever is found is pinned before it is used; a pin that had to wait for an eviction
        // of it looks again, since what was found may be gone. A miss joins the key's fetch in
        // flight, or leads one.
        let (flight, leader, stale, pin) = loop {
            // A fetch leaves only after its commit: see `join_or_lead`.
            let seen = self.flying.now();
            let was_in_flight = self.in_flight_seen(&key, seen).is_some();
            let found = self.traced_lookup(&route, &key).await?;
            let mut stale = None;
            let mut current = None;
            match found {
                Some(negative @ Cached::Negative { .. }) => {
                    self.count(&route, lookup, Counted::Negative);
                    let response = with_outcome(remembered(&negative), "negative", None);
                    return Ok(with_served(response, &key, None, None));
                }
                Some(Cached::Entry(entry))
                    if plan
                        .expected_digest
                        .is_none_or(|digest| digest == entry.digest) =>
                {
                    let fresh = match plan.class {
                        Class::Mutable { ttl } => {
                            entry
                                .fetched_at
                                .checked_add(ttl)
                                .is_some_and(|until| SystemTime::now() < until)
                                && self
                                    .after(&route, &plan.fresh_after, entry.fetched_at)
                                    .await?
                        }
                        _ => true,
                    };
                    if fresh {
                        let (pin, waited) = self.pins.pin(Some(&key), Some(entry.digest)).await;
                        if waited {
                            continue;
                        }
                        if let Some(response) = self
                            .serve_entry(
                                &route,
                                &request,
                                &plan,
                                &key,
                                (&entry, Some(&entry)),
                                None,
                                pin,
                            )
                            .await?
                        {
                            self.count(&route, lookup, Counted::Hit);
                            let response = with_outcome(response, "hit", None);
                            return Ok(with_served(response, &key, Some(entry.fetched_at), None));
                        }
                        // Its blob is gone: fetch again.
                        self.memory.remove(&key);
                    } else {
                        current = Some(entry.digest);
                        stale = Some(Hot::into_entry(entry));
                    }
                }
                // An entry of another digest than the plan expects: replaced by the fetch.
                Some(Cached::Entry(entry)) => current = Some(entry.digest),
                None => {}
            }
            // No room to store a miss, and the sweep cannot make it in time: served uncached,
            // straight from upstream (`fetch/uncached.rs`), unless a fetch is in flight to join.
            if !was_in_flight
                && let Some(response) = self.while_closed(&route, &request, &plan, lookup)
            {
                return Ok(with_served(response.await, &key, None, None));
            }
            #[cfg(test)]
            self.held_after_lookup().await;
            // The fetch, if this request leads it, holds this pin for its life: its key, and the
            // stale entry it may renew.
            let (pin, waited) = self.pins.pin(Some(&key), current).await;
            if waited {
                continue;
            }
            if let Some((flight, leader)) =
                self.join_or_lead(&key, stale.as_ref(), was_in_flight, seen)
            {
                break (flight, leader, stale, pin);
            }
        };
        let stale_copy = stale.clone();
        if leader {
            let job = Job {
                route: Arc::clone(&route),
                request: request.clone(),
                plan: plan.clone(),
                lookup,
                key: EntryKey::clone(&key),
                checksums: route.protocol.request_checksums(&request, &plan),
                later: Mutex::new(None),
                released,
                stale,
                _pin: pin,
            };
            let task = Arc::clone(&self).spawn_fetch(Arc::clone(&flight), job);
            let _ = flight.task.set(task.abort_handle());
        } else {
            self.count(&route, lookup, Counted::Coalesced);
        }
        Box::pin(self.serve_flight(
            &route, &request, &plan, &key, &flight, leader, lookup, stale_copy,
        ))
        .await
    }

    /// The fetch in flight for `key` to join, or a new one this request leads (renewing `stale`,
    /// if any), and whether it leads; `None` if a fetch that `was_in_flight` before the lookup
    /// has left since, or one of the key's stripe that started after the fetches were `seen`
    /// (`fetch/flying.rs`): it committed (or failed) after the lookup began, so the request looks
    /// again rather than fetch the key a second time.
    fn join_or_lead(
        &self,
        key: &EntryKey,
        stale: Option<&Entry>,
        was_in_flight: bool,
        seen: super::flying::Seen,
    ) -> Option<(Arc<Flight>, bool)> {
        let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(flight) = flights.get(key) {
            return Some((Arc::clone(flight), false));
        }
        if was_in_flight || self.flying.left_since(key, seen) {
            return None;
        }
        let flight = Flight::new();
        if let Some(stale) = stale {
            let _ = flight.stale_fetched_at.set(stale.fetched_at);
        }
        flights.insert(key.clone(), Arc::clone(&flight));
        let number = self.flying.start(flights.len());
        flight
            .number
            .store(number, std::sync::atomic::Ordering::Relaxed);
        Some((flight, true))
    }

    /// What the fetch has got to, once it has started; or, when the fetch revalidates `stale`
    /// and takes longer than the cache's `revalidate_timeout`, the stale copy's response
    /// ([`Inner::revalidation_late`]), while `stale_if_error` allows one.
    async fn started_or_late(
        &self,
        route: &Route,
        request: &Request,
        plan: &Plan,
        key: &EntryKey,
        (flight, lookup): (&Flight, Lookup),
        stale: Option<Entry>,
    ) -> Result<std::result::Result<State, Response>> {
        let late = route
            .fetch
            .revalidate_timeout
            .zip(stale)
            .filter(|(_, entry)| stale_allowed(route, plan, entry, SystemTime::now()));
        let Some((limit, entry)) = late else {
            return Ok(Ok(flight.started().await));
        };
        if let Ok(started) = tokio::time::timeout(limit.0, flight.started()).await {
            return Ok(Ok(started));
        }
        if let Some(response) = self
            .revalidation_late(
                route,
                request,
                plan,
                &HashedKey::new(key.clone()),
                &entry,
                (limit.0, lookup),
            )
            .await?
        {
            return Ok(Err(response));
        }
        Ok(Ok(flight.started().await))
    }

    /// A revalidation has taken longer than `limit` (the cache's `revalidate_timeout`): the
    /// stale `entry` is served now, marked stale, while the revalidation goes on and renews or
    /// replaces it for later requests. `None` if its bytes are gone, and the request waits for
    /// the revalidation after all.
    async fn revalidation_late(
        &self,
        route: &Route,
        request: &Request,
        plan: &Plan,
        key: &HashedKey,
        entry: &Entry,
        (limit, lookup): (Duration, Lookup),
    ) -> Result<Option<Response>> {
        let (pin, _) = self.pins.pin(Some(key), Some(entry.digest)).await;
        let Some(response) = self
            .serve_entry(
                route,
                request,
                plan,
                key,
                (entry, None),
                Some("110 cachedaddy \"Response is Stale\""),
                pin,
            )
            .await?
        else {
            return Ok(None);
        };
        debug!(cache = %route.name, key = %key.key, ?limit, "the revalidation is taking longer than revalidate_timeout; serving the stale copy");
        self.count(route, lookup, Counted::RevalidateTimeout);
        self.count(route, lookup, Counted::Stale);
        let response = with_outcome(response, "stale", None);
        Ok(Some(with_served(
            response,
            key,
            Some(entry.fetched_at),
            None,
        )))
    }

    /// Starts the fetch `job` leads, in a `fetch` span, a child of the request's.
    fn spawn_fetch(self: Arc<Self>, flight: Arc<Flight>, job: Job) -> JoinHandle<()> {
        let span = info_span!(
            target: SPANS,
            "fetch",
            cachedaddy.cache = job.route.name.as_str(),
            cachedaddy.key = job.key.key.as_str(),
            cachedaddy.revalidation = job.stale.is_some(),
        );
        let run = Arc::clone(&self).run(flight, job);
        self.runtime
            .spawn(heavy::timed(&self, run).instrument(span))
    }

    /// Serves a request from the fetch it started or joined; a revalidation of `stale` slower
    /// than the cache's `revalidate_timeout` serves the stale copy.
    #[expect(
        clippy::too_many_arguments,
        reason = "the request, its key and plan, and the fetch it is served from"
    )]
    async fn serve_flight(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        plan: &Plan,
        key: &HashedKey,
        flight: &Arc<Flight>,
        leader: bool,
        lookup: Lookup,
        stale: Option<Entry>,
    ) -> Result<Response> {
        let progress = match self
            .started_or_late(route, request, plan, key, (flight, lookup), stale)
            .await?
        {
            Ok(progress) => progress,
            Err(response) => return Ok(response),
        };
        let upstream = flight.upstream.get().copied();
        let result = |own: &'static str| if leader { own } else { "coalesced" };
        let replaced = flight.stale_fetched_at.get().copied();
        let served = |response, fetched_at| with_served(response, key, fetched_at, replaced);
        // How it went upstream, for its `Cache-Status`.
        let forward = forwarded(flight, leader);
        let response = match progress {
            State::Pending => plain(StatusCode::BAD_GATEWAY, "bad gateway: the fetch stopped"),
            State::Streaming(streaming) => {
                // Joined too late to read a body passed on through memory: fetched uncached.
                let Some(slot) = streaming.spool.join() else {
                    let response = self.uncached(route, request, plan).await;
                    return Ok(served(response, None));
                };
                let response = if streaming.head.coded {
                    self.coded_spool_response(request, flight, streaming, slot)
                        .await
                } else if let Some(response) =
                    Self::spool_response(request, flight, streaming, slot).await
                {
                    response
                } else {
                    let response = self.uncached(route, request, plan).await;
                    return Ok(served(response, None));
                };
                let response = with_outcome(response, result("miss"), upstream);
                // Not `stored`: the head goes out before the body is verified and committed.
                return Ok(served(with_forward(response, forward), None));
            }
            State::Settled(Settled::Entry {
                entry,
                result: own,
                stored,
            }) => {
                let (pin, _) = self.pins.pin(Some(key), Some(entry.digest)).await;
                match self
                    .serve_entry(route, request, plan, key, (&entry, None), None, pin)
                    .await?
                {
                    Some(response) => {
                        let response = with_outcome(response, result(own), upstream);
                        // Committed by another replica's fetch this one waited for.
                        let forward = forward.stored(stored).collapsed(own == "coalesced");
                        let response = with_forward(response, forward);
                        return Ok(served(response, Some(entry.fetched_at)));
                    }
                    None => plain(
                        StatusCode::BAD_GATEWAY,
                        "bad gateway: the fetched object is gone from storage",
                    ),
                }
            }
            State::Settled(Settled::Stale(entry)) => {
                self.count(route, lookup, Counted::Stale);
                let (pin, _) = self.pins.pin(Some(key), Some(entry.digest)).await;
                match self
                    .serve_entry(
                        route,
                        request,
                        plan,
                        key,
                        (&entry, None),
                        Some("110 cachedaddy \"Response is Stale\", 111 cachedaddy \"Revalidation Failed\""),
                        pin,
                    )
                    .await?
                {
                    Some(response) => {
                        let response = with_outcome(response, "stale", upstream);
                        return Ok(served(response, Some(entry.fetched_at)));
                    }
                    None => plain(
                        StatusCode::BAD_GATEWAY,
                        "bad gateway: upstream failed and the stale copy is gone from storage",
                    ),
                }
            }
            State::Settled(Settled::Status(status, message)) => plain(status, &message),
            State::Settled(Settled::Missing(status, answer)) => missing(status, &answer),
            State::Settled(Settled::Held(until, message)) => {
                self.metrics.upstream.held.add(1, &attributes(route));
                held_response(until, &message)
            }
            // No room to spool it: each client fetches it uncached.
            State::Settled(Settled::PassThrough) => {
                let response = self.uncached(route, request, plan).await;
                return Ok(served(response, None));
            }
            // A rewritten document with no room to store it: served from memory.
            State::Settled(Settled::Document(document)) => document.response(route, request, plan),
        };
        // Upstream's answer, worded by the cache, or the cache's own when upstream gave none.
        let response = with_outcome(response, result("miss"), upstream);
        let response = match forward.status {
            Some(_) => with_forward(response, forward),
            None => response,
        };
        Ok(served(response, None))
    }

    /// A response streamed from a fetch's spool, for the whole body or one range of it; `None`
    /// when the range needs the whole body first and what it would read was dropped from memory
    /// meanwhile ([`super::tail`]).
    async fn spool_response(
        request: &Request,
        flight: &Arc<Flight>,
        streaming: Streaming,
        slot: Slot,
    ) -> Option<Response> {
        let head = Arc::clone(&streaming.head);
        if let Some(response) = streamed_not_modified(request, &head.headers) {
            return Some(response);
        }
        let mut headers = head.headers.clone();
        let if_range_holds = request.headers.get("if-range").is_none_or(|value| {
            [header::ETAG, header::LAST_MODIFIED]
                .iter()
                .any(|name| headers.get(name).is_some_and(|v| v == value))
        });
        let range = (request.method == Method::Get && if_range_holds)
            .then(|| request.headers.get("range").and_then(range::parse))
            .flatten();
        let Some(spec) = range else {
            if let Some(len) = head.length {
                headers.insert(header::CONTENT_LENGTH, length(len));
            }
            let body = if request.method == Method::Head {
                Body::empty()
            } else {
                Body::stream(flight.reader(slot, 0, None))
            };
            let mut response = Response::new(body);
            *response.headers_mut() = headers;
            return Some(response);
        };
        // A range needs the total: upstream's length, or the whole body once it has arrived,
        // waited for without holding a place in a tail in memory.
        let (total, slot) = if let Some(len) = head.length {
            (len, slot)
        } else {
            drop(slot);
            let len = match flight.finished().await {
                Ok(len) => len,
                Err(reason) => {
                    let message = format!("bad gateway: {reason}");
                    return Some(plain(StatusCode::BAD_GATEWAY, &message));
                }
            };
            // Its start was dropped from memory: fetched uncached instead.
            (len, streaming.spool.join()?)
        };
        Some(match spec.resolve(total) {
            Wanted::Unsatisfiable | Wanted::Full => {
                let mut response =
                    plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
                if let Ok(value) = HeaderValue::from_str(&format!("bytes */{total}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, value);
                }
                response
            }
            Wanted::Part { start, end } => {
                headers.insert(header::CONTENT_LENGTH, length(end - start + 1));
                if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")) {
                    headers.insert(header::CONTENT_RANGE, value);
                }
                headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                let mut response =
                    Response::new(Body::stream(flight.reader(slot, start, Some(end + 1))));
                *response.status_mut() = StatusCode::PARTIAL_CONTENT;
                *response.headers_mut() = headers;
                response
            }
        })
    }

    /// A response for a stored entry, from the blob store; `None` if its blob is gone. `pin`
    /// (the entry and its blob) is held until the body is sent or the client leaves.
    #[expect(
        clippy::too_many_arguments,
        reason = "the request, its plan and the entry, each needed"
    )]
    pub(super) async fn serve_entry(
        &self,
        route: &Route,
        request: &Request,
        plan: &Plan,
        key: &HashedKey,
        (entry, hot): (&Entry, Option<&Hot>),
        warning: Option<&'static str>,
        pin: Pin,
    ) -> Result<Option<Response>> {
        if Self::coded(route, plan) {
            return Box::pin(self.serve_coded(route, request, plan, key, entry, warning, pin))
                .await;
        }
        // The entry's head, made on its first hit; this hit sets its `Cache-Control`.
        let made;
        let head = if let Some(hot) = hot {
            hot.head(plan.rewrite)
        } else {
            made = ServedHead::new(entry, plan.rewrite);
            &made
        };
        let etag = head.etag.as_str();
        let mut headers = hit_headers(route, plan, entry, head, warning);
        self.memory.touch(key, SystemTime::now());

        let not_modified = match request.headers.get("if-none-match") {
            Some(value) => none_match(value, etag),
            // Only without `If-None-Match`, which takes precedence (RFC 9110 13.2.2).
            None => {
                matches!(request.method, Method::Get | Method::Head)
                    && request
                        .headers
                        .get("if-modified-since")
                        .is_some_and(|since| {
                            unmodified_since(entry.validators.last_modified.as_deref(), since)
                        })
            }
        };
        if not_modified {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            headers.remove(header::CONTENT_LENGTH);
            headers.remove(header::ACCEPT_RANGES);
            *response.headers_mut() = headers;
            response.body_mut().note_mut().hit_field = true;
            return Ok(Some(response));
        }

        let size = entry.size;
        let if_range_holds = request.headers.get("if-range").is_none_or(|value| {
            value == etag || entry.validators.last_modified.as_deref() == Some(value)
        });
        let wanted = match request.headers.get("range").and_then(range::parse) {
            Some(spec) if request.method == Method::Get && if_range_holds => spec.resolve(size),
            _ => Wanted::Full,
        };
        let (status, byte_range) = match wanted {
            // The head has the full length.
            Wanted::Full => (StatusCode::OK, ByteRange::FULL),
            Wanted::Part { start, end } => {
                headers.insert(header::CONTENT_LENGTH, length(end - start + 1));
                if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{size}")) {
                    headers.insert(header::CONTENT_RANGE, value);
                }
                (
                    StatusCode::PARTIAL_CONTENT,
                    ByteRange {
                        start,
                        end: Some(end + 1),
                    },
                )
            }
            Wanted::Unsatisfiable => {
                let mut response =
                    plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
                if let Ok(value) = HeaderValue::from_str(&format!("bytes */{size}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, value);
                }
                return Ok(Some(response));
            }
        };
        let body = if request.method == Method::Head {
            match self.blob.head(entry.digest).await? {
                Some(_) => Body::empty(),
                None => return Ok(None),
            }
        } else {
            match self.entry_body(entry.digest, size, byte_range, pin).await? {
                Some(body) => body,
                None => return Ok(None),
            }
        };
        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        // The entry's head carries a hit's `Cache-Status` (`crate::cache_status`).
        response.body_mut().note_mut().hit_field = true;
        Ok(Some(response))
    }

    /// The body of `range` of a stored object of `size` bytes, holding `pin` and a read mark
    /// while it is sent; `None` if the blob is gone. From the object's local file when the store
    /// keeps one (see `Body::file`), else streamed from the store.
    async fn entry_body(
        &self,
        digest: Digest,
        size: u64,
        range: ByteRange,
        pin: Pin,
    ) -> Result<Option<Body>> {
        match self.blob.open_local(digest).await {
            Ok(Some(blob)) if blob.size == size => {
                let end = range.end.unwrap_or(size);
                let guard = (pin, self.read_mark(digest));
                Ok(Some(Body::file(
                    blob.file,
                    range.start,
                    end - range.start,
                    Box::new(guard),
                )))
            }
            // Not the object the entry names: as if it were gone, so it is fetched again.
            Ok(Some(_)) | Err(Error::NotFound) => Ok(None),
            Err(error) => Err(error),
            Ok(None) => match self.blob.get(digest, range).await {
                Ok(stream) => Ok(Some(Body::stream(ByteStream::new(Held {
                    stream,
                    _pin: pin,
                    _read: Some(self.read_mark(digest)),
                })))),
                Err(Error::NotFound) => Ok(None),
                Err(error) => Err(error),
            },
        }
    }
}

/// How a request served from `flight` went upstream, for its `Cache-Status`: to renew a stale
/// entry or for one not stored, with what upstream (or the replica fetching it) last answered;
/// collapsed when the request joined the fetch, or the fetch streams another replica's. Not
/// stored until a branch says it is.
fn forwarded(flight: &Flight, leader: bool) -> Forward {
    Forward {
        reason: if flight.stale_fetched_at.get().is_some() {
            Fwd::Stale
        } else {
            Fwd::UriMiss
        },
        status: flight.answered(),
        stored: false,
        collapsed: !leader || flight.relayed.load(std::sync::atomic::Ordering::Relaxed),
    }
}
