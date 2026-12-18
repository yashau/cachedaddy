//! Fetching a huge object in parts (R20).
//!
//! When the first answer for an object says it is large, offers byte ranges and names a strong
//! validator, the rest of the object is asked in parts, each with `Range` and `If-Range`, over a
//! few connections at once. The first answer's own body is the first part; it is dropped once
//! that part has arrived. Every part is written to the one spool at its offset, so waiting
//! clients follow the contiguous prefix as it grows (the watermark the whole fetch publishes),
//! and the body is hashed in order from the spool behind it, on the blocking pool, to verify the
//! assembled object exactly as a whole one is.
//!
//! A part that fails or ends short is asked again for what it lacks, up to [`PART_ATTEMPTS`]
//! times. A part answered whole (a `200`: the upstream ignored the range, or the object changed
//! and `If-Range` did not match) carries on as the whole fetch when its validator and length are
//! the first answer's, the bytes so far being the same; anything else that says the object
//! changed fails the fetch, since clients already have bytes of the old one (R17).
//!
//! An object whose digest is known before the fetch (the plan's, the request's, the answer's
//! fields') is pinned by it instead: its parts are asked without `If-Range`, and a part (or a
//! whole answer of its length) under another validator is taken, since the assembled object
//! is checked against that digest before any client gets its last byte or anything is stored.
//! Some upstreams' servers hold copies of one object under different validators. Either way, an
//! object whose fetch in parts met another validator is fetched whole the next time
//! ([`Drifted`]): a whole fetch reads one copy.
//!
//! Below the blob store's disk's free-space floor the parts stop: the rest of the object, from
//! the end of the contiguous prefix, is asked in one range and relayed to the waiting clients
//! through memory as it arrives ([`super::tail`]), hashed as it passes; nothing is stored.

use std::collections::HashSet;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use bytes::Bytes;
use cachedaddy_api::{Checksum, EntryKey, Method};
use http::{HeaderMap, StatusCode, Uri, header};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::flight::Flight;
use super::memory::Reservation;
use super::spool::Spool;
use super::stream::next;
use super::tail::RELAY;
use super::upstream::{Answer, Call, Failure, Upstream};
use super::{AbortOnDrop, FETCH_BUFFER, Hashes, Inner, Job};
use crate::reserve::BelowFloor;
use crate::settings;

mod whole;

/// How many times one part is asked at most, its first try included.
const PART_ATTEMPTS: u32 = 3;

/// How many objects [`Drifted`] remembers at most; past that it starts again.
const DRIFTED_MAX: usize = 1024;

/// The objects whose last fetch in parts met a part under another validator, fetched whole the
/// next time: an upstream whose servers hold copies of an object under different validators
/// fails every fetch in parts of it that has no known digest, but not a whole one.
#[derive(Debug, Default)]
pub(super) struct Drifted(Mutex<HashSet<EntryKey>>);

impl Drifted {
    fn note(&self, key: &EntryKey) {
        let mut keys = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if keys.len() >= DRIFTED_MAX {
            keys.clear();
        }
        keys.insert(key.clone());
    }

    /// Whether `key` was noted, forgetting it: it is fetched whole once.
    fn take(&self, key: &EntryKey) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
    }
}

/// What an upstream's first answer says of an object it can serve in parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shape {
    /// Its length.
    pub(crate) size: u64,
    /// The validator every part must match.
    pub(crate) validator: Validator,
    /// The size of each part (the last may be shorter).
    pub(crate) part: u64,
}

/// A strong validator a part is asked with (`If-Range`) and checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Validator {
    ETag(String),
    LastModified(String),
}

impl Validator {
    fn value(&self) -> &str {
        match self {
            Self::ETag(value) | Self::LastModified(value) => value,
        }
    }

    /// Whether an answer with `headers` names the same object.
    fn names(&self, headers: &HeaderMap) -> bool {
        let field = match self {
            Self::ETag(_) => header::ETAG,
            Self::LastModified(_) => header::LAST_MODIFIED,
        };
        headers
            .get(field)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            == Some(self.value())
    }
}

fn text(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
}

/// The length an answer declares.
fn length(headers: &HeaderMap) -> Option<u64> {
    text(headers, header::CONTENT_LENGTH)?.parse().ok()
}

/// Whether a `200` with `headers` may be fetched in parts under `fetch`: at least
/// `parts_above` and longer than one part, by `Content-Length`; `Accept-Ranges: bytes`; not
/// coded; and a strong `ETag` (a weak one cannot be sent in `If-Range`) or else a
/// `Last-Modified`.
pub(crate) fn shape(fetch: &settings::Fetch, headers: &HeaderMap) -> Option<Shape> {
    if fetch.parts < 2 {
        return None;
    }
    let size = length(headers)?;
    if size < fetch.parts_above.0 || size <= fetch.part_size.0 {
        return None;
    }
    let ranges = headers
        .get_all(header::ACCEPT_RANGES)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|unit| unit.trim().eq_ignore_ascii_case("bytes"));
    if !ranges {
        return None;
    }
    if text(headers, header::CONTENT_ENCODING).is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
    {
        return None;
    }
    let etag = text(headers, header::ETAG)
        .filter(|tag| tag.len() >= 2 && tag.starts_with('"') && tag.ends_with('"'));
    let validator = match etag {
        Some(tag) => Validator::ETag(tag.to_owned()),
        None => Validator::LastModified(text(headers, header::LAST_MODIFIED)?.to_owned()),
    };
    Some(Shape {
        size,
        validator,
        part: fetch.part_size.0,
    })
}

/// The shape of the object `answer` (a `200`) begins, if `job` may fetch it in parts: a
/// `GET` its protocol allows ([`cachedaddy_api::Protocol::fetch_in_parts`]), not coded.
fn eligible(job: &Job, answer: &Answer) -> Option<Shape> {
    let route = &job.route;
    let get = job
        .plan
        .upstreams
        .get(answer.upstream)
        .is_some_and(|upstream| upstream.method == Method::Get);
    if !get || Inner::coded(route, &job.plan) || !route.protocol.fetch_in_parts(&job.plan) {
        return None;
    }
    shape(&route.fetch, &answer.headers)
}

/// A `Content-Range` of bytes: first, last and complete length.
pub(super) fn content_range(headers: &HeaderMap) -> Option<(u64, u64, u64)> {
    let rest = text(headers, header::CONTENT_RANGE)?.strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    Some((
        first.trim().parse().ok()?,
        last.trim().parse().ok()?,
        total.trim().parse().ok()?,
    ))
}

/// How much of each part has landed, and the contiguous prefix that makes.
#[derive(Debug)]
pub(crate) struct Progress {
    size: u64,
    part: u64,
    got: Vec<u64>,
    /// The first part not yet complete.
    first: usize,
}

impl Progress {
    pub(crate) fn new(size: u64, part: u64) -> Self {
        let parts = usize::try_from(size.div_ceil(part.max(1))).unwrap_or(usize::MAX);
        Self {
            size,
            part: part.max(1),
            got: vec![0; parts],
            first: 0,
        }
    }

    pub(crate) fn parts(&self) -> usize {
        self.got.len()
    }

    /// Part `index`'s bytes: its first offset and the one past its end.
    pub(crate) fn span(&self, index: usize) -> (u64, u64) {
        let start = self.part * index as u64;
        (start, (start + self.part).min(self.size))
    }

    /// Records `len` more bytes of part `index`, which arrive in order within it.
    pub(crate) fn record(&mut self, index: usize, len: u64) {
        if let Some(got) = self.got.get_mut(index) {
            *got += len;
        }
        while self.first < self.got.len() {
            let (start, end) = self.span(self.first);
            if self.got[self.first] < end - start {
                break;
            }
            self.first += 1;
        }
    }

    /// The bytes from offset 0 that have all landed.
    pub(crate) fn prefix(&self) -> u64 {
        match self.got.get(self.first) {
            Some(got) => self.span(self.first).0 + got,
            None => self.size,
        }
    }
}

/// Why a part gave up.
enum PartError {
    /// The blob store's disk fell below its free-space floor: the spool may not grow there.
    BelowFloor,
    /// Answered `200`: the whole object, which may carry on as the fetch.
    Whole(Box<Answer>),
    /// The object is not the one the first answer named.
    Changed(String),
    /// Out of attempts, or refused.
    Failed(String),
}

/// A part on its way.
type Running<'a> = Pin<Box<dyn Future<Output = Result<(), PartError>> + Send + 'a>>;

/// What every part of one fetch shares.
struct Object<'a> {
    job: &'a Job,
    shape: &'a Shape,
    spool: &'a Spool,
    /// Where the first answer came from, after its redirects.
    url: Uri,
    /// Which of the plan's upstreams gave it.
    upstream: usize,
    /// Each part's progress: (part, bytes).
    progress: mpsc::UnboundedSender<(usize, u64)>,
    /// Whether a digest known before the fetch pins the object's bytes: its parts are asked
    /// without `If-Range`, and taken under another validator.
    pinned: bool,
    /// Whether a part came under another validator (and was taken: `pinned`).
    drifted: AtomicBool,
}

/// One step of the fetch's loop.
enum Event {
    Landed(usize, u64),
    Done(usize, Result<(), PartError>),
}

/// The first of `running` to finish, and which it was.
fn any<'a>(
    running: &'a mut [Running<'_>],
) -> impl Future<Output = (usize, Result<(), PartError>)> + 'a {
    std::future::poll_fn(move |cx| {
        for (slot, part) in running.iter_mut().enumerate() {
            if let Poll::Ready(result) = part.as_mut().poll(cx) {
                return Poll::Ready((slot, result));
            }
        }
        Poll::Pending
    })
}

/// Hashes the spool in order as its contiguous prefix grows, up to `size`.
async fn hash_spool(
    spool: Spool,
    mut prefix: watch::Receiver<u64>,
    size: u64,
    mut hashes: Hashes,
) -> io::Result<Hashes> {
    let mut done = 0;
    while done < size {
        let to = *prefix.borrow_and_update();
        if to > done {
            hashes = spool.fold(done, to, hashes, Hashes::update).await?;
            done = to;
        } else if prefix.changed().await.is_err() {
            return Err(io::Error::other("the fetch stopped"));
        }
    }
    Ok(hashes)
}

impl Inner {
    /// Reserves a connection's buffers for each part fetched at once beyond the first, as many
    /// of `fetch.parts` as the memory cap has room for now; none leaves the object whole.
    fn reserve_parts(&self, fetch: &settings::Fetch) -> Vec<Reservation> {
        (1..fetch.parts)
            .map_while(|_| self.memory.try_reserve(FETCH_BUFFER))
            .collect()
    }

    /// Reads the body `answer` begins into `spool`: in parts when it is large and its upstream
    /// offers ranges (R20), over as many connections as the memory cap has room for besides
    /// this one, unless its last fetch in parts met another validator ([`Drifted`]); otherwise
    /// whole ([`Inner::fetch_whole`]). Its hashes and length, or why it failed (logged).
    pub(super) async fn fetch_body(
        &self,
        flight: &Arc<Flight>,
        job: &Job,
        answer: Answer,
        spool: &Spool,
        expected: (&[Checksum], bool),
        publish: bool,
    ) -> Result<(Hashes, u64), String> {
        let shape = publish
            .then(|| eligible(job, &answer))
            .flatten()
            .filter(|_| {
                let drifted = self.drifted.take(&job.key);
                if drifted {
                    info!(cache = %job.route.name, key = %job.key.key, "its last fetch in parts met another validator; fetching it whole");
                }
                !drifted
            });
        let reserved = shape
            .as_ref()
            .map_or_else(Vec::new, |_| self.reserve_parts(&job.route.fetch));
        match shape {
            Some(shape) if !reserved.is_empty() => {
                let connections = 1 + reserved.len();
                self.fetch_parts(flight, job, answer, &shape, spool, expected, connections)
                    .await
            }
            _ => {
                self.fetch_whole(flight, job, answer, spool, expected, publish)
                    .await
            }
        }
    }

    /// Fetches the object `answer` began in parts over `connections` at once into `spool`,
    /// hashing it as [`Inner::fetch_whole`] does,
    /// publishing its contiguous prefix to `flight`'s waiters. Its hashes and length once
    /// complete, or why it failed (logged).
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "one fetch's every part and its every ending, in one loop"
    )]
    async fn fetch_parts(
        &self,
        flight: &Arc<Flight>,
        job: &Job,
        answer: Answer,
        shape: &Shape,
        spool: &Spool,
        (expected, all): (&[Checksum], bool),
        connections: usize,
    ) -> Result<(Hashes, u64), String> {
        let route = &job.route;
        let size = shape.size;
        let pinned = !expected.is_empty();
        let mut progress = Progress::new(size, shape.part);
        info!(
            cache = %route.name,
            key = %job.key.key,
            size,
            parts = progress.parts(),
            connections,
            "fetching in parts"
        );
        let (landed, mut landing) = mpsc::unbounded_channel();
        let (prefix, follow) = watch::channel(0u64);
        let mut hashing = AbortOnDrop(tokio::spawn(hash_spool(
            spool.clone(),
            follow,
            size,
            Hashes::new(expected, super::every_algorithm(job, all)),
        )));
        let object = Object {
            job,
            shape,
            spool,
            url: answer.url.clone(),
            upstream: answer.upstream,
            progress: landed,
            pinned,
            drifted: AtomicBool::new(false),
        };
        let mut running: Vec<Running<'_>> = vec![Box::pin(object.part(self, 0, Some(answer)))];
        let mut queued = 1;
        while running.len() < connections && queued < progress.parts() {
            running.push(Box::pin(object.part(self, queued, None)));
            queued += 1;
        }
        let mut below_floor = false;
        let mut published = 0u64;
        let mut publish = |to: u64| {
            if to > published {
                flight.wrote(to - published);
                published = to;
                prefix.send_replace(to);
            }
        };
        let ended = loop {
            let event = tokio::select! {
                biased;
                Some((index, len)) = landing.recv() => Event::Landed(index, len),
                (slot, result) = any(&mut running), if !running.is_empty() => {
                    Event::Done(slot, result)
                }
            };
            match event {
                Event::Landed(index, len) => {
                    progress.record(index, len);
                    publish(progress.prefix());
                }
                Event::Done(slot, Ok(())) => {
                    drop(running.swap_remove(slot));
                    if queued < progress.parts() {
                        running.push(Box::pin(object.part(self, queued, None)));
                        queued += 1;
                    } else if running.is_empty() {
                        break Ok(None);
                    }
                }
                Event::Done(_, Err(PartError::Whole(answer))) => break Ok(Some(answer)),
                Event::Done(_, Err(PartError::BelowFloor)) => {
                    below_floor = true;
                    break Ok(None);
                }
                Event::Done(_, Err(PartError::Changed(reason))) => {
                    warn!(cache = %route.name, key = %job.key.key, reason, "the object changed upstream during a fetch in parts; the fetch fails");
                    break Err(format!(
                        "the object changed upstream during the fetch: {reason}"
                    ));
                }
                Event::Done(_, Err(PartError::Failed(reason))) => {
                    warn!(cache = %route.name, key = %job.key.key, reason, "a part failed; the fetch fails");
                    break Err(reason);
                }
            }
        };
        // The parts still running are stopped; what they wrote is recorded.
        drop(running);
        let (url, upstream) = (object.url.clone(), object.upstream);
        let drifted = object.drifted.load(Ordering::Relaxed);
        drop(object);
        while let Ok((index, len)) = landing.try_recv() {
            progress.record(index, len);
        }
        publish(progress.prefix());
        if drifted {
            self.drifted.note(&job.key);
        }
        if below_floor {
            // The rest in one range, in order, relayed through memory and hashed as it passes,
            // after the prefix already spooled.
            drop(hashing);
            let at = progress.prefix();
            let mut hashes = spool
                .fold(
                    0,
                    at,
                    Hashes::new(expected, super::every_algorithm(job, all)),
                    Hashes::update,
                )
                .await
                .map_err(|error| {
                    self.spool_failed(route, &error, "cannot read the spool back");
                    format!("cannot read the spool: {error}")
                })?;
            let Some(reserved) = self.memory.reserve(RELAY).await else {
                return Err("no room in the memory cap to relay the body".to_owned());
            };
            spool.relay(at, reserved);
            self.abandoned(route, "spool");
            let (landed, mut landing) = mpsc::unbounded_channel();
            let rest = Object {
                job,
                shape,
                spool,
                url,
                upstream,
                progress: landed,
                pinned,
                drifted: AtomicBool::new(false),
            };
            let mut relayed = at;
            let ended = {
                let mut fetched = Box::pin(rest.span(self, 0, (at, size), None, Some(&mut hashes)));
                loop {
                    tokio::select! {
                        biased;
                        Some((_, len)) = landing.recv() => {
                            relayed += len;
                            publish(relayed);
                        }
                        ended = &mut fetched => break ended,
                    }
                }
            };
            while let Ok((_, len)) = landing.try_recv() {
                relayed += len;
            }
            publish(relayed);
            if rest.drifted.load(Ordering::Relaxed) {
                self.drifted.note(&job.key);
            }
            return match ended {
                Ok(()) => Ok((hashes, size)),
                Err(PartError::Changed(reason) | PartError::Failed(reason)) => Err(reason),
                Err(PartError::Whole(_)) => {
                    Err("upstream answered the rest of the object whole".to_owned())
                }
                Err(PartError::BelowFloor) => Err(BelowFloor.to_string()),
            };
        }
        if let Some(whole) = ended? {
            // Another answer for the object as it was: carry on with it from byte 0, and serve
            // past the prefix as it passes it. A pinned object's may come under another
            // validator (its digest decides); anything else's must be the first answer's.
            let same = shape.validator.names(&whole.headers);
            if !same {
                self.drifted.note(&job.key);
            }
            if !(same || pinned) || length(&whole.headers) != Some(size) {
                warn!(cache = %route.name, key = %job.key.key, "a part was answered with another object; the fetch fails");
                return Err("the object changed upstream during the fetch".to_owned());
            }
            if !same {
                info!(cache = %route.name, key = %job.key.key, "a part was answered whole under another validator; the object's known digest decides");
            }
            info!(cache = %route.name, key = %job.key.key, "upstream answered a part whole; fetching the rest whole");
            drop(hashing);
            return self
                .rest_whole(
                    job,
                    *whole,
                    spool,
                    (progress.prefix(), size),
                    (expected, all),
                    &mut publish,
                )
                .await;
        } else if progress.prefix() != size {
            return Err(format!(
                "{} bytes arrived, not the {size} upstream declared",
                progress.prefix()
            ));
        }
        let hashes = match (&mut hashing.0).await {
            Ok(Ok(hashes)) => hashes,
            Ok(Err(error)) => {
                self.spool_failed(route, &error, "cannot read the spool back");
                return Err(format!("cannot read the spool: {error}"));
            }
            Err(error) => return Err(format!("the hasher stopped: {error}")),
        };
        Ok((hashes, size))
    }
}

impl Object<'_> {
    /// Fetches part `index`, beginning with `first` (the object's first answer, for part 0).
    async fn part(
        &self,
        inner: &Inner,
        index: usize,
        first: Option<Answer>,
    ) -> Result<(), PartError> {
        let start = self.shape.part * index as u64;
        let end = (start + self.shape.part).min(self.shape.size);
        self.span(inner, index, (start, end), first, None).await
    }

    /// Asks for the bytes `from..end` of the object and checks the answer is that range of it:
    /// the answer, or why not and whether asking again may help. A pinned object's range is
    /// asked without `If-Range`, and taken under another validator (noted, and logged once).
    async fn ask(&self, inner: &Inner, from: u64, end: u64) -> Result<Answer, Asked> {
        let request = self.job.plan.upstreams.get(self.upstream).ok_or_else(|| {
            Asked::Stop(PartError::Failed(
                "the upstream is gone from the plan".to_owned(),
            ))
        })?;
        let empty = Bytes::new();
        let range = format!("bytes={from}-{}", end - 1);
        let call = Call {
            route: &self.job.route,
            request,
            validators: None,
            body: &empty,
            accept_encoding: "identity",
            authorization: None,
            at: Some(&self.url),
            // An upstream that honours `If-Range` would answer a copy under another validator
            // whole; a pinned object's digest decides instead.
            range: Some((
                &range,
                if self.pinned {
                    ""
                } else {
                    self.shape.validator.value()
                },
            )),
            group: self.job.plan.group.as_deref(),
        };
        match inner.client.held_send(call).await {
            Ok(answer) if answer.status == StatusCode::PARTIAL_CONTENT => {
                let asked = (from, end - 1, self.shape.size);
                if content_range(&answer.headers) != Some(asked) {
                    return Err(Asked::Stop(PartError::Changed(format!(
                        "a part of {asked:?} was answered with Content-Range {:?}",
                        text(&answer.headers, header::CONTENT_RANGE)
                    ))));
                }
                if !self.shape.validator.names(&answer.headers) {
                    let first = !self.drifted.swap(true, Ordering::Relaxed);
                    if !self.pinned {
                        return Err(Asked::Stop(PartError::Changed(
                            "a part was answered with another validator".to_owned(),
                        )));
                    }
                    if first {
                        info!(cache = %self.job.route.name, key = %self.job.key.key, "a part was answered under another validator; the object's known digest decides");
                    }
                }
                Ok(answer)
            }
            Ok(answer) if answer.status == StatusCode::OK => {
                Err(Asked::Stop(PartError::Whole(Box::new(answer))))
            }
            Ok(answer) if answer.status.is_server_error() => Err(Asked::Again(format!(
                "upstream answered {} to a part",
                answer.status
            ))),
            Ok(answer) => Err(Asked::Stop(PartError::Changed(format!(
                "upstream answered {} to a part",
                answer.status
            )))),
            Err(Failure::Unreachable(reason)) => Err(Asked::Again(reason)),
            Err(
                Failure::Refused(reason)
                | Failure::Held {
                    message: reason, ..
                },
            ) => Err(Asked::Stop(PartError::Failed(reason))),
        }
    }

    /// The next chunk of `body`, which carries the bytes `from..end` of part `index`. When it
    /// sends nothing for the cache's `fetch.part_stall`, the same bytes are asked again beside
    /// it, at most `hedges` more times, and whichever answer sends a byte first carries on as
    /// `body`, the other dropped. An upstream that leaves one request hanging (its head, then
    /// no body, as a CDN may do with a range of an object it is still filling) so holds the
    /// fetch, and the clients following it, up for that long rather than for the whole
    /// `read_timeout`, which still ends a body that stays silent. The first answer is hedged
    /// by range like any part.
    async fn next_or_hedge(
        &self,
        inner: &Inner,
        index: usize,
        body: &mut Upstream,
        (from, end): (u64, u64),
        hedges: &mut u32,
    ) -> Option<io::Result<Bytes>> {
        let route = &self.job.route;
        let stall = route.fetch.part_stall.0;
        loop {
            if stall.is_zero() || *hedges == 0 {
                return next(body).await;
            }
            tokio::select! {
                chunk = next(body) => return chunk,
                () = tokio::time::sleep(stall) => {}
            }
            *hedges -= 1;
            info!(cache = %route.name, key = %self.job.key.key, part = index, from, stall = ?stall, "a part sent nothing for a while; asking for the rest of it again beside it");
            let asking = self.ask(inner, from, end);
            tokio::pin!(asking);
            let answer = tokio::select! {
                chunk = next(body) => return chunk,
                answer = &mut asking => answer,
            };
            let mut beside = match answer {
                Ok(answer) => answer.into_stream(&inner.metrics).up_to(end - from),
                Err(asked) => {
                    let reason = match asked {
                        Asked::Again(reason)
                        | Asked::Stop(PartError::Failed(reason) | PartError::Changed(reason)) => {
                            reason
                        }
                        Asked::Stop(PartError::Whole(_)) => "answered whole".to_owned(),
                        Asked::Stop(PartError::BelowFloor) => BelowFloor.to_string(),
                    };
                    info!(cache = %route.name, key = %self.job.key.key, part = index, reason, "asking beside a stalled part brought no range; still waiting on it");
                    continue;
                }
            };
            tokio::select! {
                chunk = next(body) => return chunk,
                chunk = next(&mut beside) => {
                    if let Some(Ok(_)) = &chunk {
                        // The new answer is ahead: it carries on, the stalled one is dropped.
                        std::mem::swap(body, &mut beside);
                        return chunk;
                    }
                    // It failed or ended at once: the stalled one may yet send.
                }
                () = tokio::time::sleep(stall) => {
                    // Neither sent: the newer one is dropped, and asked again while hedges last.
                }
            }
        }
    }

    /// Fetches the bytes `start..end`, reported as part `index`, beginning with `first`:
    /// written to the spool at their offset as they arrive, hashed into `hashes` if given (they
    /// arrive in order), each piece reported, and what is left asked again after a failure or a
    /// short answer, and beside it after a stall ([`Object::next_or_hedge`]).
    async fn span(
        &self,
        inner: &Inner,
        index: usize,
        (start, end): (u64, u64),
        mut first: Option<Answer>,
        mut hashes: Option<&mut Hashes>,
    ) -> Result<(), PartError> {
        let route = &self.job.route;
        let want = end - start;
        let mut got = 0u64;
        let mut attempts = 0;
        // Requests asked beside a stalled one, over the whole span.
        let mut hedges = PART_ATTEMPTS - 1;
        loop {
            attempts += 1;
            let answer = if let Some(answer) = first.take() {
                answer
            } else {
                match self.ask(inner, start + got, end).await {
                    Ok(answer) => answer,
                    Err(Asked::Stop(error)) => return Err(error),
                    Err(Asked::Again(reason)) => {
                        if attempts >= PART_ATTEMPTS {
                            return Err(PartError::Failed(reason));
                        }
                        info!(cache = %route.name, key = %self.job.key.key, part = index, reason, "asking for the part again");
                        continue;
                    }
                }
            };
            // Only what the part lacks: past it, the first answer (the whole object) runs on
            // into the next part, which is asked by range.
            let mut body = answer.into_stream(&inner.metrics).up_to(want - got);
            let failure = loop {
                if got == want {
                    body.finished();
                    break None;
                }
                let chunk = self
                    .next_or_hedge(inner, index, &mut body, (start + got, end), &mut hedges)
                    .await;
                match chunk {
                    Some(Ok(chunk)) => {
                        let take = chunk.len().min(usize::try_from(want - got).unwrap_or(0));
                        let chunk = chunk.slice(..take);
                        if let Some(hashes) = hashes.as_deref_mut() {
                            hashes.update(&chunk);
                        }
                        if let Err(error) = inner.spool_write(self.spool, start + got, chunk).await
                        {
                            if BelowFloor::caused(&error) {
                                return Err(PartError::BelowFloor);
                            }
                            inner.spool_failed(route, &error, "cannot write the spool");
                            return Err(PartError::Failed(format!("cannot spool: {error}")));
                        }
                        got += take as u64;
                        let _ = self.progress.send((index, take as u64));
                    }
                    Some(Err(error)) => break Some(error.to_string()),
                    None => break Some(format!("the part ended {} bytes short", want - got)),
                }
            };
            let Some(reason) = failure else {
                debug!(cache = %route.name, key = %self.job.key.key, part = index, "part complete");
                return Ok(());
            };
            if attempts >= PART_ATTEMPTS {
                return Err(PartError::Failed(format!(
                    "part {index} failed {attempts} times: {reason}"
                )));
            }
            info!(cache = %route.name, key = %self.job.key.key, part = index, reason, "asking for the rest of the part again");
        }
    }
}

/// Why asking for a range brought none to read.
enum Asked {
    /// Unreachable, or a 5xx: asking again may help.
    Again(String),
    /// Anything else, which ends the part.
    Stop(PartError),
}

#[cfg(test)]
mod tests;
