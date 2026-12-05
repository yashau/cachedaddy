//! Compressible documents (the docs, *Compression*): fetched in whatever coding upstream
//! chooses, stored as sent, the other codings derived once as variants, and each client served
//! the best it accepts, or the document decoded as it streams.
//!
//! A variant is an entry of its own under `<key>#coding=<token>`, content-addressed by its own
//! digest like any blob, naming the digest of the entry it was derived from
//! ([`VARIANT_OF`]); one that names another digest is stale and never served. So the metadata
//! stores, eviction and export need nothing new: a variant evicted is derived again with the next
//! fetch, and served meanwhile by decoding.

use std::io;
use std::pin::Pin as StdPin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::SystemTime;

use bytes::Bytes;
use cachedaddy_api::{
    ByteRange, ByteStream, CacheKey, Digest, Entry, EntryKey, Error, Headers, Method, Plan,
    Request, Result, Stream,
};
use http::{HeaderValue, StatusCode, header};
use opentelemetry::KeyValue;
use sha2::{Digest as _, Sha256};
use tracing::{debug, warn};

use super::coding::{self, Coding, Form, MIN_DERIVE, UPSTREAM_ACCEPT};
use super::flight::{Flight, Streaming};
use super::heavy::{BIG, discard};
use super::hot::Hot;
use super::memory::{Cached, Reservation};
use super::spool::{Slot, Spool};
use super::stream::next;
use super::{
    Held, Inner, attributes, length, none_match, once, plain, served_etag, served_headers,
    set_cache_control, spool_body, streamed_not_modified, unmodified_since,
};
use crate::body::Body;
use crate::handler::Response;
use crate::hashing::HashedKey;
use crate::pins::Pin;
use crate::reserve::{BelowFloor, Reservations};
use crate::route::Route;

/// The field of a variant naming the digest of the entry it was derived from. Never served.
pub(super) const VARIANT_OF: &str = "cachedaddy-variant-of";

/// The memory one derivation holds: a decoder's window and an encoder's state and buffers.
const DERIVE_MEMORY: u64 = 32 << 20;

/// The key of the variant of `key` in `coding`.
pub(super) fn variant_key(key: &EntryKey, coding: Coding) -> EntryKey {
    EntryKey {
        cache: key.cache.clone(),
        key: CacheKey::new(format!("{}#coding={}", key.key, coding.token())),
    }
}

/// The `ETag` of a variant: the entry's, with the coding inside its quotes, so each
/// representation has its own strong tag (RFC 9110 8.8.3).
fn variant_etag(etag: &str, coding: Coding) -> String {
    match etag.strip_suffix('"') {
        Some(open) => format!("{open}-{}\"", coding.token()),
        None => format!("{etag}-{}", coding.token()),
    }
}

/// The `ETag` of a document decoded on the way out: the stored one made weak, as nginx's own
/// coding filters do; it is the same content in another representation.
fn weak(etag: &str) -> String {
    if etag.starts_with("W/") {
        etag.to_owned()
    } else {
        format!("W/{etag}")
    }
}

/// The form of an entry's stored bytes.
fn stored_form(entry: &Entry) -> Form {
    Form::of(entry.headers.get("content-encoding"))
}

/// What a derivation reads its document from.
pub(super) enum Source {
    /// A fetch's spool and its length.
    Spool(Spool, u64),
    /// A rewritten document.
    Bytes(Bytes),
}

impl Source {
    fn stream(&self) -> ByteStream {
        match self {
            Self::Spool(spool, size) => spool_body(spool.clone(), *size),
            Self::Bytes(bytes) => once(bytes.clone()),
        }
    }
}

impl Drop for Source {
    /// A document made in memory is freed off the runtime ([`discard`]).
    fn drop(&mut self) {
        if let Self::Bytes(bytes) = self {
            discard(std::mem::take(bytes));
        }
    }
}

/// A body that holds memory reserved for its decoder until it ends or is dropped.
struct Reserved {
    stream: ByteStream,
    _held: Reservation,
}

impl Stream for Reserved {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: StdPin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        StdPin::new(&mut self.stream).poll_next(cx)
    }
}

/// A body that counts the bytes it passes.
struct Counted {
    stream: ByteStream,
    count: Arc<AtomicU64>,
}

impl Stream for Counted {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: StdPin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let polled = StdPin::new(&mut self.stream).poll_next(cx);
        if let Poll::Ready(Some(Ok(chunk))) = &polled {
            self.count.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        polled
    }
}

/// How a stored compressible entry is served to one client.
enum Choice {
    /// Its bytes as stored, in their coding.
    Stored,
    /// A variant in another coding the client accepts.
    Variant(Entry, Coding, HashedKey, Pin),
    /// Decoded on the way out, from the stored bytes or, cheaper to decode, the gzip variant.
    Decoded(Coding, Option<(Entry, HashedKey, Pin)>),
}

/// Writes `body` to `spool`, hashing it: its digest and length. Stops with [`BelowFloor`] once
/// the blob store's disk is below its free-space floor.
async fn write_hashed(
    spool: &Spool,
    mut body: ByteStream,
    reserved: &Reservations,
) -> io::Result<(Digest, u64)> {
    let mut hasher = Sha256::new();
    let mut written = 0u64;
    while let Some(chunk) = next(&mut body).await {
        let chunk = chunk?;
        if reserved.breached() {
            return Err(BelowFloor::io());
        }
        hasher.update(&chunk);
        let len = chunk.len() as u64;
        spool.write_at(written, chunk).await?;
        written += len;
    }
    Ok((Digest::from_bytes(hasher.finalize().into()), written))
}

impl Inner {
    /// Whether `plan`'s object is a compressible document: the protocol says so, and no
    /// expected digest pins its bytes.
    pub(super) fn coded(route: &Route, plan: &Plan) -> bool {
        plan.expected_digest.is_none() && route.protocol.compressible(plan)
    }

    /// The `Accept-Encoding` `plan`'s object is fetched with.
    pub(super) fn accept_encoding(route: &Route, plan: &Plan) -> &'static str {
        if Self::coded(route, plan) {
            UPSTREAM_ACCEPT
        } else {
            "identity"
        }
    }

    /// The variant of the entry under `key` in `coding`, if one derived from `primary` is
    /// stored.
    async fn variant(
        &self,
        key: &EntryKey,
        coding: Coding,
        primary: &Entry,
    ) -> Option<(Entry, EntryKey)> {
        let key = variant_key(key, coding);
        let of = primary.digest.to_string();
        match self.lookup(&HashedKey::new(key.clone())).await {
            Ok(Some(Cached::Entry(entry)))
                if entry.headers.get(VARIANT_OF) == Some(of.as_str()) =>
            {
                Some((Hot::into_entry(entry), key))
            }
            _ => None,
        }
    }

    /// The variant of `key` in `coding`, pinned, if one derived from `primary` is stored.
    async fn pinned_variant(
        &self,
        key: &EntryKey,
        coding: Coding,
        primary: &Entry,
    ) -> Option<(Entry, HashedKey, Pin)> {
        let (entry, key) = self.variant(key, coding, primary).await?;
        let key = HashedKey::new(key);
        let (pin, waited) = self.pins.pin(Some(&key), Some(entry.digest)).await;
        // An eviction of it just ran: it may be gone.
        (!waited).then_some((entry, key, pin))
    }

    /// How to serve `entry` to a client accepting `accepted`; `variants` false to use the
    /// stored bytes alone.
    async fn choose(
        &self,
        key: &EntryKey,
        entry: &Entry,
        stored: Option<Coding>,
        accepted: &[Coding],
        variants: bool,
    ) -> Choice {
        for &coding in accepted {
            if stored == Some(coding) {
                return Choice::Stored;
            }
            if variants
                && let Some((variant, key, pin)) = self.pinned_variant(key, coding, entry).await
            {
                return Choice::Variant(variant, coding, key, pin);
            }
        }
        match stored {
            None => Choice::Stored,
            Some(Coding::Gzip) => Choice::Decoded(Coding::Gzip, None),
            Some(coding) => {
                let gzip = if variants {
                    self.pinned_variant(key, Coding::Gzip, entry).await
                } else {
                    None
                };
                match gzip {
                    Some(gzip) => Choice::Decoded(Coding::Gzip, Some(gzip)),
                    None => Choice::Decoded(coding, None),
                }
            }
        }
    }

    /// A response for a stored compressible entry, from the blob store; `None` if its blob is
    /// gone. The best coding the client accepts, stored or a variant; else the document decoded
    /// as it streams. Served whole, never by range: a range of one coding is not a range of
    /// another, and no client asks a document by range (apt resumes an index with one, and takes
    /// the whole one answered instead).
    #[expect(
        clippy::too_many_arguments,
        reason = "the request, its plan and the entry, each needed"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "one head, its conditionals and three ways to the body"
    )]
    pub(super) async fn serve_coded(
        &self,
        route: &Route,
        request: &Request,
        plan: &Plan,
        key: &HashedKey,
        entry: &Entry,
        warning: Option<&'static str>,
        pin: Pin,
    ) -> Result<Option<Response>> {
        let accepted = coding::accepted(&request.headers);
        let mut pin = Some(pin);
        for variants in [true, false] {
            let choice = match stored_form(entry) {
                Form::Identity => self.choose(key, entry, None, &accepted, variants).await,
                Form::Coded(coding) => {
                    self.choose(key, entry, Some(coding), &accepted, variants)
                        .await
                }
                // A coding the cache does not decode: as stored, to every client.
                Form::Other => Choice::Stored,
            };
            let base = served_etag(entry, plan.rewrite);
            let mut headers = served_headers(entry);
            set_cache_control(&mut headers, route, plan, entry.fetched_at);
            headers.append(header::VARY, HeaderValue::from_static("accept-encoding"));
            if let Some(value) = entry
                .validators
                .last_modified
                .as_deref()
                .and_then(|v| HeaderValue::from_str(v).ok())
            {
                headers.insert(header::LAST_MODIFIED, value);
            }
            if let Some(warning) = warning {
                headers.insert(header::WARNING, HeaderValue::from_static(warning));
            }
            let now = SystemTime::now();
            self.memory.touch(key, now);
            let (etag, digest, size, decoder, mut second) = match choice {
                Choice::Stored => (base, entry.digest, Some(entry.size), None, None),
                Choice::Variant(variant, coding, key, pin) => {
                    self.memory.touch(&key, now);
                    headers.insert(
                        header::CONTENT_ENCODING,
                        HeaderValue::from_static(coding.token()),
                    );
                    (
                        variant_etag(&base, coding),
                        variant.digest,
                        Some(variant.size),
                        None,
                        Some((key, pin)),
                    )
                }
                Choice::Decoded(coding, source) => {
                    headers.remove(header::CONTENT_ENCODING);
                    match source {
                        Some((variant, key, pin)) => {
                            self.memory.touch(&key, now);
                            (
                                weak(&base),
                                variant.digest,
                                None,
                                Some(coding),
                                Some((key, pin)),
                            )
                        }
                        None => (weak(&base), entry.digest, None, Some(coding), None),
                    }
                }
            };
            if let Ok(value) = HeaderValue::from_str(&etag) {
                headers.insert(header::ETAG, value);
            }
            let not_modified = match request.headers.get("if-none-match") {
                Some(value) => none_match(value, &etag),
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
                *response.headers_mut() = headers;
                return Ok(Some(response));
            }
            if let Some(size) = size {
                headers.insert(header::CONTENT_LENGTH, length(size));
            }
            let body = if request.method == Method::Head {
                self.blob.head(digest).await?.map(|_| Body::empty())
            } else {
                match self.blob.get(digest, ByteRange::FULL).await {
                    Ok(stream) => {
                        let stream = match decoder {
                            Some(coding) => {
                                let Some(decoding) =
                                    self.memory.reserve(coding.decoder_memory()).await
                                else {
                                    return Ok(Some(plain(
                                        StatusCode::SERVICE_UNAVAILABLE,
                                        "service unavailable: the memory cap leaves no room to decode",
                                    )));
                                };
                                ByteStream::new(Reserved {
                                    stream: coding::decode(coding, stream),
                                    _held: decoding,
                                })
                            }
                            None => stream,
                        };
                        let stream = match second.take() {
                            Some((_, pin)) => ByteStream::new(Held {
                                stream,
                                _pin: pin,
                                _read: None,
                            }),
                            None => stream,
                        };
                        let stream = match pin.take() {
                            Some(pin) => ByteStream::new(Held {
                                stream,
                                _pin: pin,
                                _read: Some(self.read_mark(digest)),
                            }),
                            None => stream,
                        };
                        Some(Body::stream(stream))
                    }
                    Err(Error::NotFound) => None,
                    Err(error) => return Err(error),
                }
            };
            match body {
                Some(body) => {
                    let mut response = Response::new(body);
                    *response.headers_mut() = headers;
                    return Ok(Some(response));
                }
                None if digest == entry.digest => return Ok(None),
                // A variant whose blob is gone: forgotten, and the stored bytes served.
                None => {
                    if let Some((key, _)) = &second {
                        self.memory.remove(key);
                    }
                }
            }
        }
        Ok(None)
    }

    /// A response streamed from a compressible document's spool: as upstream coded it, to a
    /// client that accepts that coding (or for identity bytes); decoded as it arrives for one
    /// that does not. Whole, never by range.
    pub(super) async fn coded_spool_response(
        &self,
        request: &Request,
        flight: &Arc<Flight>,
        streaming: Streaming,
        slot: Slot,
    ) -> Response {
        let head = Arc::clone(&streaming.head);
        let mut slot = Some(slot);
        let mut headers = head.headers.clone();
        let stored = Form::of(
            headers
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
        );
        let decoder = match stored {
            Form::Coded(coding) if !coding::accepted(&request.headers).contains(&coding) => {
                Some(coding)
            }
            _ => None,
        };
        let mut body = None;
        if decoder.is_some() {
            headers.remove(header::CONTENT_ENCODING);
            if let Some(etag) = headers
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(weak)
                .and_then(|v| HeaderValue::from_str(&v).ok())
            {
                headers.insert(header::ETAG, etag);
            }
        }
        if let Some(response) = streamed_not_modified(request, &headers) {
            return response;
        }
        if let Some(coding) = decoder {
            if request.method != Method::Head {
                let Some(decoding) = self.memory.reserve(coding.decoder_memory()).await else {
                    return plain(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "service unavailable: the memory cap leaves no room to decode",
                    );
                };
                body = slot.take().map(|slot| {
                    ByteStream::new(Reserved {
                        stream: coding::decode(coding, flight.reader(slot, 0, None)),
                        _held: decoding,
                    })
                });
            }
        } else if let Some(len) = head.length {
            headers.insert(header::CONTENT_LENGTH, length(len));
        }
        let body = if request.method == Method::Head {
            Body::empty()
        } else {
            body.or_else(|| slot.map(|slot| flight.reader(slot, 0, None)))
                .map_or_else(Body::empty, Body::stream)
        };
        let mut response = Response::new(body);
        *response.headers_mut() = headers;
        response
    }

    /// Derives and stores the variants of a compressible document just committed as `primary`
    /// under `key`, from `source`: each coding the stored bytes are not in, if smaller than the
    /// document. Skipped below [`MIN_DERIVE`] bytes, for a coding the cache does not decode,
    /// and when the memory cap has no room; on the blocking pool, at most [`Inner::derivations`]
    /// small documents' at once and a big one's in a heavy slot. A failure stores nothing and is
    /// logged: clients are served by decoding.
    pub(super) async fn derive(
        &self,
        route: &Route,
        key: &EntryKey,
        primary: &Entry,
        source: Source,
    ) {
        if primary.size < MIN_DERIVE {
            return;
        }
        let from = match stored_form(primary) {
            Form::Identity => None,
            Form::Coded(coding) => Some(coding),
            Form::Other => return,
        };
        // A big document's codings wait for a heavy slot; a small one's never queue behind them.
        let _big = self.heavy.slot(primary.size).await;
        let _small = if primary.size < BIG {
            let Ok(slot) = self.derivations.acquire().await else {
                return;
            };
            Some(slot)
        } else {
            None
        };
        let Some(_memory) = self.memory.try_reserve(DERIVE_MEMORY) else {
            debug!(cache = %route.name, key = %key.key, "no room in the memory cap to derive variants");
            return;
        };
        for to in Coding::ALL {
            if from == Some(to) {
                continue;
            }
            match self
                .derive_one(route, key, primary, &source, from, to)
                .await
            {
                Ok(true) => {
                    let [cache, ecosystem] = attributes(route);
                    self.metrics
                        .storage
                        .variants
                        .add(1, &[cache, ecosystem, KeyValue::new("coding", to.token())]);
                }
                Ok(false) => {}
                Err(error) => {
                    warn!(cache = %route.name, key = %key.key, coding = to.token(), %error, "cannot derive a variant");
                }
            }
        }
    }

    /// One variant: `true` if it was stored.
    async fn derive_one(
        &self,
        route: &Route,
        key: &EntryKey,
        primary: &Entry,
        source: &Source,
        from: Option<Coding>,
        to: Coding,
    ) -> io::Result<bool> {
        let decoded = Arc::new(AtomicU64::new(0));
        let document = match from {
            Some(coding) => coding::decode(coding, source.stream()),
            None => source.stream(),
        };
        let coded = coding::encode(
            to,
            ByteStream::new(Counted {
                stream: document,
                count: Arc::clone(&decoded),
            }),
        );
        // No variant while there is no room on the disk for it: the primary serves.
        if self.pins.reserved.closed() || self.pins.reserved.breached() {
            return Ok(false);
        }
        let spool = Spool::create(&self.spool)?;
        let target = spool.clone();
        let reserved = Arc::clone(&self.pins.reserved);
        let runtime = tokio::runtime::Handle::current();
        // The coding's work runs where it polls: on the blocking pool, off the request path.
        let (digest, size) = tokio::task::spawn_blocking(move || {
            runtime.block_on(async move { write_hashed(&target, coded, &reserved).await })
        })
        .await
        .map_err(io::Error::other)??;
        if size >= decoded.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let mut headers = Headers::new();
        for (name, value) in primary.headers.iter() {
            if name != "content-encoding" && name != VARIANT_OF {
                headers.append(name, value);
            }
        }
        headers.append("content-encoding", to.token());
        headers.append(VARIANT_OF, primary.digest.to_string());
        let entry = Entry {
            digest,
            size,
            headers,
            validators: primary.validators.clone(),
            fetched_at: primary.fetched_at,
            last_used: SystemTime::now(),
            // A variant counts in its primary's group: its bytes are stored too.
            group: primary.group.clone(),
        };
        let key = variant_key(key, to);
        Ok(self
            .commit(route, &key, entry, spool_body(spool, size), None)
            .await)
    }
}
