//! Both sides of streaming a fetch in flight between replicas ([`crate::replica`]): the holder's
//! internal endpoint, serving the spool of a fetch it leads, and the waiting replica's fetch fed
//! from it instead of from upstream.

use std::sync::Arc;
use std::time::SystemTime;

use bytes::{Bytes, BytesMut};
use cachedaddy_api::{BoxFuture, EntryKey};
use http::{HeaderValue, Method, StatusCode, header};
use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use opentelemetry::KeyValue;
use sha2::{Digest as _, Sha256};
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use super::flight::{End, Flight, Settled, State, Streaming};
use super::spool::{Slot, Spool};
use super::stream::{next, unfold};
use super::{
    FETCH_BUFFER, Hashes, Inner, Job, attributes, expected_checksums, length, plain, streaming_head,
};
use crate::body::{Body, RequestBody};
use crate::handler::Response;
use crate::listener::{Conn, Service};
use crate::net::allowed;
use crate::replica::sign::{Keys, Verifier};
use crate::replica::{self, CHECKSUMS, Fallback, LENGTH, Peer, SUFFIX};
use crate::settings;

/// The holder's internal endpoint: other replicas stream the fetches this one leads from it.
/// Made by [`crate::Fetcher::stream_between_replicas`]; served by
/// [`crate::Server::start_internal`].
pub struct Endpoint {
    inner: Arc<Inner>,
    verifier: Arc<Verifier>,
    pub(crate) settings: settings::Internal,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("address", &self.settings.address)
            .finish_non_exhaustive()
    }
}

impl Endpoint {
    pub(super) fn new(inner: Arc<Inner>, internal: &settings::Internal) -> Result<Self, String> {
        let authority = internal
            .advertised()
            .ok_or_else(|| "[internal] needs an address other replicas can dial".to_owned())?;
        Ok(Self {
            inner,
            verifier: Arc::new(Verifier::new(
                Keys::new(&internal.secret, internal.rotating_secret.as_ref()),
                internal.window.0,
                authority,
            )),
            settings: internal.clone(),
        })
    }

    fn refuse(&self, conn: &Conn, refusal: replica::sign::Refusal) -> Response {
        self.inner
            .metrics
            .replica
            .refusals
            .add(1, &[KeyValue::new("reason", refusal.reason())]);
        warn!(peer = %conn.peer, reason = refusal.reason(), "refused a request on the internal listener");
        plain(StatusCode::UNAUTHORIZED, "unauthorized")
    }
}

impl Service for Endpoint {
    fn call(
        &self,
        conn: &Conn,
        request: http::Request<RequestBody>,
    ) -> BoxFuture<'static, Response> {
        let answer = |response| -> BoxFuture<'static, Response> { Box::pin(async { response }) };
        if !allowed(&conn.settings.allow, conn.peer.ip()) {
            return answer(plain(StatusCode::FORBIDDEN, "forbidden"));
        }
        if request.method() != Method::GET {
            let mut response = plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET"));
            return answer(response);
        }
        let path = request.uri().path();
        let Some((cache, key)) = replica::parse(path) else {
            return answer(plain(StatusCode::NOT_FOUND, "not an internal path"));
        };
        if let Err(refusal) = self.verifier.verify(
            "GET",
            path,
            cache.as_str(),
            key.as_str(),
            request.headers(),
            SystemTime::now(),
        ) {
            return answer(self.refuse(conn, refusal));
        }
        let entry = EntryKey { cache, key };
        let flight = self.inner.in_flight(&entry);
        let peer = conn.peer;
        Box::pin(async move {
            let Some(flight) = flight else {
                debug!(%peer, cache = %entry.cache, key = %entry.key, "a replica asked for a fetch not in flight here");
                return plain(StatusCode::NOT_FOUND, "not in flight");
            };
            match flight.started().await {
                State::Streaming(streaming) => match streaming.spool.join() {
                    Some(slot) => {
                        debug!(%peer, cache = %entry.cache, key = %entry.key, "streaming a fetch in flight to another replica");
                        stream_to_peer(&flight, &streaming, slot)
                    }
                    // Passed on through memory, and its start is gone.
                    None => plain(StatusCode::NOT_FOUND, "no body in flight"),
                },
                _ => plain(StatusCode::NOT_FOUND, "no body in flight"),
            }
        })
    }
}

/// The answer to a replica streaming `streaming`: the head it needs, the spool from byte 0 as
/// it lands, then the SHA-256 of what was sent.
fn stream_to_peer(flight: &Arc<Flight>, streaming: &Streaming, slot: Slot) -> Response {
    let head = Arc::clone(&streaming.head);
    let mut headers = head.forward.clone();
    if let Some(len) = head.length {
        headers.insert(LENGTH, length(len));
    }
    if let Ok(value) = HeaderValue::from_str(&replica::checksums_value(&head.checksums)) {
        headers.insert(CHECKSUMS, value);
    }
    let reader = flight.reader(slot, 0, None);
    let body = unfold(
        (reader, Some(Sha256::new())),
        |(mut reader, mut hasher)| async move {
            let current = hasher.as_mut()?;
            match next(&mut reader).await {
                Some(Ok(chunk)) => {
                    current.update(&chunk);
                    Some((Ok(chunk), (reader, hasher)))
                }
                Some(Err(error)) => Some((Err(error), (reader, None))),
                // The reader ends only once the body is verified: then the digest follows.
                None => {
                    let digest = hasher.take()?.finalize();
                    Some((Ok(Bytes::copy_from_slice(&digest)), (reader, None)))
                }
            }
        },
    );
    let mut response = Response::new(Body::stream(body));
    *response.headers_mut() = headers;
    response
}

impl Inner {
    /// The fetch in flight for `key`, if any. With none in flight at all, the answer comes
    /// without the lock: as if it had been taken just before the next fetch joined.
    pub(super) fn in_flight(&self, key: &EntryKey) -> Option<Arc<Flight>> {
        self.in_flight_seen(key, self.flying.now())
    }

    /// [`Inner::in_flight`], as `seen` found the fetches in flight.
    pub(super) fn in_flight_seen(
        &self,
        key: &EntryKey,
        seen: super::flying::Seen,
    ) -> Option<Arc<Flight>> {
        if !seen.any() {
            return None;
        }
        self.flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    /// Counts a fallback to waiting for the holder's commit.
    pub(super) fn fell_back(&self, job: &Job, owner: &str, fallback: &Fallback) {
        let [cache, ecosystem] = attributes(&job.route);
        self.metrics.replica.fallbacks.add(
            1,
            &[cache, ecosystem, KeyValue::new("reason", fallback.reason())],
        );
        info!(cache = %job.route.name, key = %job.key.key, %owner, reason = %fallback, "not streaming from the replica fetching this; waiting for its commit");
    }

    /// Streams `job`'s body from `owner`, the replica holding its lease, into `flight`, as a
    /// fetch from upstream would but without committing (the holder commits). `Err` if nothing
    /// was streamed, so the caller waits for the commit instead; once a body has started, its
    /// end (verified, or cut when the holder's stream breaks or fails verification) is final.
    pub(super) async fn stream_from(
        &self,
        peer: &Peer,
        flight: &Arc<Flight>,
        job: &Job,
        owner: &str,
    ) -> Result<(), Fallback> {
        let route = &job.route;
        let started = Instant::now();
        let fetch = &route.fetch;
        // The head comes once the holder has upstream's, so it may take as long as upstream
        // does; but not past the holder's lease (it is released after the commit).
        let remote = tokio::select! {
            opened = peer.open(
                owner,
                &job.key.cache,
                &job.key.key,
                fetch.connect_timeout.0 + fetch.response_timeout.0,
            ) => opened?,
            () = self.lease_ends(job, owner) => return Err(Fallback::LeaseEnded),
        };
        let _ = flight.upstream.set(started.elapsed());
        // The holder answered 200 with upstream's head: this fetch is collapsed into its.
        flight.answer(StatusCode::OK);
        flight
            .relayed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let Some(_buffers) = self.memory.reserve(FETCH_BUFFER).await else {
            flight.settle(Settled::Status(
                StatusCode::SERVICE_UNAVAILABLE,
                "service unavailable: the memory cap leaves no room for a fetch".into(),
            ));
            return Ok(());
        };
        let spool = match Spool::create(&self.spool) {
            Ok(spool) => spool,
            Err(error) => {
                self.spool_failed(route, &error, "cannot create a spool file");
                flight.settle(Settled::Status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error: no spool".into(),
                ));
                return Ok(());
            }
        };
        let mut expected = expected_checksums(job, &remote.headers);
        for checksum in remote.checksums {
            if !expected.contains(&checksum) {
                expected.push(checksum);
            }
        }
        flight.state.send_replace(State::Streaming(Streaming {
            head: Arc::new(streaming_head(
                route,
                &job.plan,
                &remote.headers,
                remote.length,
                expected.clone(),
            )),
            spool: spool.clone(),
            written: 0,
            end: End::Open,
        }));
        let outcome = self
            .receive(flight, job, remote.body, &spool, remote.length, &expected)
            .await;
        let result = match outcome {
            Ok(written) => {
                debug!(cache = %route.name, key = %job.key.key, %owner, written, "streamed from the replica fetching it");
                flight.end(End::Verified);
                "complete"
            }
            Err(reason) => {
                warn!(cache = %route.name, key = %job.key.key, %owner, reason, "the stream from the replica fetching this broke off; its clients' bodies are cut");
                flight.end(End::Failed(reason.into()));
                "cut"
            }
        };
        let [cache, ecosystem] = attributes(route);
        self.metrics
            .replica
            .streams
            .add(1, &[cache, ecosystem, KeyValue::new("result", result)]);
        Ok(())
    }

    /// Returns once `owner` no longer holds `job`'s lease: it committed, its fetch failed, or
    /// its lease lapsed. A lease taken to find that out is given back at once, so the fetch
    /// task takes it again as usual (and finds the commit, if there is one).
    async fn lease_ends(&self, job: &Job, owner: &str) {
        let key = cachedaddy_api::LeaseKey::fetch(job.key.clone());
        let mut pause = super::HELD_POLL;
        loop {
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(super::HELD_POLL_MAX);
            match self.coordinator.acquire(key.clone()).await {
                Ok(cachedaddy_api::Acquired::Held { owner: holder }) if holder == owner => {}
                Ok(cachedaddy_api::Acquired::Held { .. }) => return,
                Ok(cachedaddy_api::Acquired::Granted(lease)) => {
                    if let Err(error) = self.coordinator.release(lease).await {
                        warn!(cache = %job.route.name, %error, "cannot release a lease taken while waiting for a replica's answer");
                    }
                    return;
                }
                // The coordinator unreachable: the holder's answer may still come.
                Err(_) => {}
            }
        }
    }

    /// Reads the holder's body into `spool`, holding back the SHA-256 that follows it, and
    /// verifies it: its length, every expected digest, and that SHA-256. Returns its length.
    async fn receive(
        &self,
        flight: &Arc<Flight>,
        job: &Job,
        mut body: Incoming,
        spool: &Spool,
        declared: Option<u64>,
        expected: &[cachedaddy_api::Checksum],
    ) -> Result<u64, String> {
        let route = &job.route;
        let idle = route.fetch.read_timeout.0;
        let mut hasher = Hashes::new(expected, &[]);
        let mut tail = BytesMut::new();
        let mut written = 0u64;
        loop {
            let frame = match tokio::time::timeout(idle, body.frame()).await {
                Err(_) => return Err(format!("no byte from the holder within {idle:?}")),
                Ok(None) => break,
                Ok(Some(Err(error))) => {
                    return Err(format!(
                        "the holder's stream broke off: {}",
                        super::upstream::chain(&error)
                    ));
                }
                Ok(Some(Ok(frame))) => frame,
            };
            let Ok(data) = frame.into_data() else {
                continue;
            };
            tail.extend_from_slice(&data);
            if tail.len() > SUFFIX {
                let chunk = tail.split_to(tail.len() - SUFFIX).freeze();
                hasher.update(&chunk);
                let len = chunk.len() as u64;
                if let Err(error) = self.stream_write(route, spool, written, chunk, true).await {
                    self.spool_failed(route, &error, "cannot write the spool");
                    return Err(format!("cannot spool: {error}"));
                }
                written += len;
                flight.wrote(len);
            }
        }
        if tail.len() != SUFFIX {
            return Err("the holder's stream ended early".to_owned());
        }
        let (digest, wrong) = hasher.finish(expected);
        let mismatch = if declared.is_some_and(|declared| declared != written) {
            Some(format!(
                "{written} bytes arrived, not the {} upstream declared",
                declared.unwrap_or_default()
            ))
        } else if let Some(wrong) = wrong {
            Some(format!("the body does not hash to {wrong:?}"))
        } else if digest.as_bytes()[..] != tail[..] {
            Some("the body does not hash to the holder's SHA-256".to_owned())
        } else {
            None
        };
        if let Some(reason) = mismatch {
            self.metrics
                .upstream
                .verification_failures
                .add(1, &attributes(route));
            error!(cache = %route.name, key = %job.key.key, reason, "verification of a body streamed from another replica failed");
            return Err(format!("verification failed: {reason}"));
        }
        Ok(written)
    }
}
