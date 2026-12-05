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
//! Below the blob store's disk's free-space floor the parts stop: the rest of the object, from
//! the end of the contiguous prefix, is asked in one range and relayed to the waiting clients
//! through memory as it arrives ([`super::tail`]), hashed as it passes; nothing is stored.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use bytes::Bytes;
use cachedaddy_api::{Checksum, Method};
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

/// How many times one part is asked at most, its first try included.
const PART_ATTEMPTS: u32 = 3;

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
    /// this one; otherwise whole ([`Inner::fetch_whole`]). Its hashes and length, or why it
    /// failed (logged).
    pub(super) async fn fetch_body(
        &self,
        flight: &Arc<Flight>,
        job: &Job,
        answer: Answer,
        spool: &Spool,
        expected: (&[Checksum], bool),
        publish: bool,
    ) -> Result<(Hashes, u64), String> {
        let shape = publish.then(|| eligible(job, &answer)).flatten();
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
        drop(object);
        while let Ok((index, len)) = landing.try_recv() {
            progress.record(index, len);
        }
        publish(progress.prefix());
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
            // Another answer for the object as it was: carry on with it from byte 0, rewriting
            // the same bytes, and serve past the prefix as it passes it.
            if !shape.validator.names(&whole.headers) || length(&whole.headers) != Some(size) {
                warn!(cache = %route.name, key = %job.key.key, "a part was answered with another object; the fetch fails");
                return Err("the object changed upstream during the fetch".to_owned());
            }
            info!(cache = %route.name, key = %job.key.key, "upstream answered a part whole; fetching the rest whole");
            // Hashed as it arrives, in order from byte 0: past the floor the spool's tail is in
            // memory, which the hasher could not read back.
            drop(hashing);
            let mut hashes = Hashes::new(expected, super::every_algorithm(job, all));
            let mut body = whole.into_stream(&self.metrics);
            let mut written = 0u64;
            while let Some(chunk) = next(&mut body).await {
                let chunk = chunk.map_err(|error| {
                    warn!(cache = %route.name, key = %job.key.key, %error, "upstream body failed");
                    error.to_string()
                })?;
                let len = chunk.len() as u64;
                if written + len > size {
                    return Err(format!("more than the {size} bytes upstream declared"));
                }
                hashes.update(&chunk);
                // The same bytes as the prefix spooled already: only what lies past it is
                // written.
                let have = progress.prefix();
                if written + len > have {
                    let skip = have.saturating_sub(written);
                    let piece = chunk.slice(usize::try_from(skip).unwrap_or(0)..);
                    self.stream_write(route, spool, written + skip, piece, true)
                        .await
                        .map_err(|error| {
                            self.spool_failed(route, &error, "cannot write the spool");
                            format!("cannot spool: {error}")
                        })?;
                }
                written += len;
                publish(written.max(progress.prefix()));
            }
            if written != size {
                return Err(format!(
                    "{written} bytes arrived, not the {size} upstream declared"
                ));
            }
            return Ok((hashes, size));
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
    /// the answer, or why not and whether asking again may help.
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
            range: Some((&range, self.shape.validator.value())),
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
                    return Err(Asked::Stop(PartError::Changed(
                        "a part was answered with another validator".to_owned(),
                    )));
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
mod tests {
    use cachedaddy_api::ByteSize;
    use http::{HeaderMap, HeaderValue};

    use super::{Progress, Shape, Validator, content_range, shape};
    use crate::settings::Fetch;

    fn headers(fields: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in fields {
            map.append(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    fn fetch() -> Fetch {
        Fetch {
            parts: 4,
            part_size: ByteSize(1 << 20),
            parts_above: ByteSize(4 << 20),
            ..Fetch::default()
        }
    }

    #[test]
    fn an_object_is_fetched_in_parts_only_when_large_ranged_and_validated() {
        let big = (8u64 << 20).to_string();
        let ranged = |extra: &[(&'static str, &str)]| {
            let mut fields = vec![("content-length", big.as_str()), ("accept-ranges", "bytes")];
            fields.extend_from_slice(extra);
            headers(&fields)
        };
        assert_eq!(
            shape(&fetch(), &ranged(&[("etag", "\"v1\"")])),
            Some(Shape {
                size: 8 << 20,
                validator: Validator::ETag("\"v1\"".to_owned()),
                part: 1 << 20,
            })
        );
        // A weak ETag cannot go in If-Range: Last-Modified instead, or nothing.
        let date = "Sun, 29 Nov 2026 10:00:00 GMT";
        assert_eq!(
            shape(
                &fetch(),
                &ranged(&[("etag", "W/\"v1\""), ("last-modified", date)])
            )
            .map(|s| s.validator),
            Some(Validator::LastModified(date.to_owned()))
        );
        assert_eq!(shape(&fetch(), &ranged(&[("etag", "W/\"v1\"")])), None);
        assert_eq!(shape(&fetch(), &ranged(&[])), None, "no validator");
        // No ranges offered, or another unit.
        let plain = headers(&[("content-length", &big), ("etag", "\"v1\"")]);
        assert_eq!(shape(&fetch(), &plain), None);
        let none = ranged(&[("etag", "\"v1\""), ("accept-ranges", "none")]);
        assert!(shape(&fetch(), &none).is_some(), "bytes is among them");
        let only_none = headers(&[
            ("content-length", &big),
            ("accept-ranges", "none"),
            ("etag", "\"v1\""),
        ]);
        assert_eq!(shape(&fetch(), &only_none), None);
        // Coded, or no length.
        assert_eq!(
            shape(
                &fetch(),
                &ranged(&[("etag", "\"v1\""), ("content-encoding", "gzip")])
            ),
            None
        );
        let unsized_ = headers(&[("accept-ranges", "bytes"), ("etag", "\"v1\"")]);
        assert_eq!(shape(&fetch(), &unsized_), None);
        // Too small, or parts turned off.
        let small = headers(&[
            ("content-length", "4194303"),
            ("accept-ranges", "bytes"),
            ("etag", "\"v1\""),
        ]);
        assert_eq!(shape(&fetch(), &small), None);
        let whole = Fetch {
            parts: 1,
            ..fetch()
        };
        assert_eq!(shape(&whole, &ranged(&[("etag", "\"v1\"")])), None);
    }

    #[test]
    fn content_ranges_parse() {
        let parsed = |value| content_range(&headers(&[("content-range", value)]));
        assert_eq!(parsed("bytes 0-9/100"), Some((0, 9, 100)));
        assert_eq!(parsed("bytes 10-19/20"), Some((10, 19, 20)));
        assert_eq!(parsed("bytes 0-9/*"), None, "a length is needed");
        assert_eq!(parsed("bytes */100"), None);
        assert_eq!(parsed("items 0-9/100"), None);
    }

    #[test]
    fn the_prefix_grows_only_as_parts_join_up() {
        let mut progress = Progress::new(25, 10);
        assert_eq!(progress.parts(), 3);
        assert_eq!(progress.span(2), (20, 25));
        progress.record(1, 10);
        progress.record(2, 3);
        assert_eq!(progress.prefix(), 0, "nothing from byte 0 yet");
        progress.record(0, 4);
        assert_eq!(progress.prefix(), 4);
        progress.record(0, 6);
        assert_eq!(progress.prefix(), 23, "parts 0 and 1, and part 2's start");
        progress.record(2, 2);
        assert_eq!(progress.prefix(), 25);
    }
}
