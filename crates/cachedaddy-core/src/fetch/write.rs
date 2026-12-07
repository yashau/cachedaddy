//! Client writes ([`Class::Write`]): the GitHub Actions cache's saves, restores, uploads and
//! downloads, which the protocol parses into a [`WriteCall`] and words from a [`WriteOutcome`].
//!
//! Everything is an ordinary entry of the cache, so reference counts, eviction, reconciliation
//! and export are the ones every cache has. The keys, each field percent-encoded where it could
//! hold a `/`, and the client's key last so restore keys match it by prefix:
//!
//! - `e/<repository>/<version>/<scope>/<key>`: a committed entry, immutable once inserted;
//! - `r/<repository>/<version>/<scope>/<key>`: its reservation while it uploads, an empty entry
//!   naming the upload's id; inserted only where absent, so a second reservation gets
//!   [`WriteOutcome::Exists`], and taken over once unused for [`UPLOAD_TTL`];
//! - `p/<repository>/<upload>/whole` and `p/<repository>/<upload>/block/<block id>`: the
//!   upload's bytes, whole or a block
//!   of them, each its own blob, so blocks may arrive at any replica.
//!
//! **An upload in progress is never evicted.** Each of its requests (a block, the whole body,
//! the block list) renews its reservation and the part it stored, and every eviction policy
//! leaves alone a reservation used within [`UPLOAD_TTL`] and every part of an upload whose newest
//! part was (`evict::policy`). Past that, the upload has expired: its requests are refused even
//! while its entries are still there, so an upload a policy saw expired never comes back. A
//! request to an upload that is not there is answered [`WriteOutcome::Gone`] with the reason,
//! logged at WARN and counted (`cachedaddy.actions.uploads_gone`): never a silent 404. Its
//! body is read (and dropped) first, up to the call's limit, so a client still sending a block
//! gets the 404 rather than a reset connection.
//!
//! **What uploads in progress hold is capped** ([`Route::uploads_cap`]), since eviction cannot
//! touch them: a reservation is refused ([`WriteOutcome::Refused`], logged at WARN and counted
//! in `cachedaddy.actions.reservations_refused`) while the parts of live uploads already hold
//! the repository's cap or the cache's. Uploads reserved before the cap was reached still
//! finish, so the store can go past it by what they send after; the cap bounds what new
//! uploads may start, not bytes in flight.
//!
//! Scopes come only from the job token the route's validator verified: a call without a valid
//! one is refused, and a cache without a validator refuses every token.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    ByteRange, ByteStream, CacheKey, Class, Digest, Entry, EntryKey, Error, Gone, Headers,
    JobScope, JobToken, Plan, Record, Request, Result, Touch, Upload, Validators, Victims,
    WriteCall, WriteOutcome,
};
use http::{HeaderValue, StatusCode, header};
use opentelemetry::KeyValue;
use sha2::{Digest as _, Sha256};
use tracing::warn;

use super::memory::Cached;
use super::room::NO_ROOM_FOR_UPLOAD;
use super::spool::Spool;
use super::stream::{next, unfold};
use super::{Inner, spool_body, with_outcome};
use crate::body::Body;
use crate::handler::Response;
use crate::hashing::HashedKey;
use crate::route::Route;

/// How long an upload lives unused: each of its requests renews it, so it bounds the time
/// between two requests of one upload (a block's transfer, or the last one and the finalize),
/// not the upload's whole length, which only its URL's own expiry bounds. Until then eviction
/// leaves the upload alone and no other save may take its record over; past it, the upload has
/// expired (a cancelled job's must not hold its key or its bytes for long). An hour is far more
/// than one 64 MiB block takes on a loaded link.
pub(crate) const UPLOAD_TTL: Duration = Duration::from_hours(1);

/// Whether an upload entry last used at `last_used` is still live at `now`.
pub(crate) fn live(last_used: SystemTime, now: SystemTime) -> bool {
    last_used
        .checked_add(UPLOAD_TTL)
        .is_none_or(|until| until > now)
}

/// What a key of this module is to an upload in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadKey<'a> {
    /// A reservation (`r/`).
    Reservation,
    /// A part of an upload (`p/`): its repository and id, `<repository>/<upload>` as in the key.
    Part(&'a str),
}

/// What `key` is to an upload in progress, if anything.
pub(crate) fn upload_of(key: &str) -> Option<UploadKey<'_>> {
    if key.starts_with("r/") {
        return Some(UploadKey::Reservation);
    }
    let rest = key.strip_prefix("p/")?;
    let (end, _) = rest.match_indices('/').nth(1)?;
    Some(UploadKey::Part(&rest[..end]))
}

/// The field of a reservation entry that names its upload.
const UPLOAD_FIELD: &str = "x-cachedaddy-upload";

/// A key field with `%` and `/` percent-encoded, so fields split unambiguously.
fn field(value: &str) -> String {
    value.replace('%', "%25").replace('/', "%2F")
}

/// The part of a record's keys before the client's key.
fn record_prefix(kind: char, record: &Record) -> String {
    format!(
        "{kind}/{}/{}/{}/",
        field(&record.repository),
        field(&record.version),
        field(&record.scope)
    )
}

fn committed_key(record: &Record) -> CacheKey {
    CacheKey::new(format!("{}{}", record_prefix('e', record), record.key))
}

fn reserved_key(record: &Record) -> CacheKey {
    CacheKey::new(format!("{}{}", record_prefix('r', record), record.key))
}

fn whole_key(repository: &str, upload: &str) -> CacheKey {
    CacheKey::new(format!("p/{}/{}/whole", field(repository), field(upload)))
}

fn block_key(repository: &str, upload: &str, block: &str) -> CacheKey {
    CacheKey::new(format!(
        "p/{}/{}/block/{}",
        field(repository),
        field(upload),
        field(block)
    ))
}

/// The repository a key of this module belongs to, percent-encoded as in the key: every kind
/// (`e/`, `r/`, `p/`) has it second, so per-repository limits can count it.
pub(crate) fn repository_of(key: &str) -> Option<&str> {
    let mut fields = key.splitn(3, '/');
    match (fields.next(), fields.next(), fields.next()) {
        (Some("e" | "r" | "p"), Some(repository), Some(_)) => Some(repository),
        _ => None,
    }
}

/// The SHA-256 of nothing: the blob of a reservation, which holds no bytes.
fn empty_digest() -> Digest {
    Digest::from_bytes(Sha256::digest([]).into())
}

/// A fresh upload id: 128 random bits from the OS, in hex.
fn upload_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom(&mut bytes)?;
    Ok(bytes
        .iter()
        .fold(String::with_capacity(32), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        }))
}

/// Fills `bytes` from the OS's random source.
fn getrandom(bytes: &mut [u8]) -> Result<()> {
    use std::io::Read as _;
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(bytes))
        .map_err(Error::Io)
}

/// An entry of `size` bytes in blob `digest`, made now. In no stats group: only a committed
/// entry is in one, its repository's (`finalize`).
fn new_entry(digest: Digest, size: u64, headers: Headers, now: SystemTime) -> Entry {
    Entry {
        digest,
        size,
        headers,
        validators: Validators::default(),
        fetched_at: now,
        last_used: now,
        group: None,
    }
}

/// Reads `body` to its end and drops it, or stops past `limit` bytes or at an error (the
/// connection is then closed rather than read on).
async fn drain(mut body: ByteStream, limit: u64) {
    let mut read = 0u64;
    while let Some(Ok(chunk)) = next(&mut body).await {
        read = read.saturating_add(chunk.len() as u64);
        if read > limit {
            break;
        }
    }
}

/// A positive id for a committed entry, from its blob: stable for the same bytes.
fn entry_id(digest: &Digest) -> i64 {
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest.as_bytes()[..8]);
    let id = i64::from_be_bytes(first) & i64::MAX;
    id.max(1)
}

/// An upload's body and the length its request declared (`Content-Length`), if any.
struct Declared {
    body: ByteStream,
    declared: Option<u64>,
}

impl Inner {
    /// Serves a [`Class::Write`] request; `body` is its streamed body when it is an upload.
    pub(super) async fn write(
        self: Arc<Self>,
        route: Arc<Route>,
        request: Request,
        body: Option<ByteStream>,
    ) -> Result<Response> {
        let call = route.protocol.write_call(&request)?;
        // The stats group: the repository a signed URL or a verified token names.
        let mut group = None;
        let outcome = match &call {
            WriteCall::Download { record, range } => {
                let mut response = self
                    .serve_record(&route, &request, record, range.as_deref())
                    .await?;
                response.body_mut().note_mut().group = Some(record.repository.clone());
                return Ok(response);
            }
            WriteCall::Upload {
                upload,
                block,
                limit,
            } => {
                let body = body.ok_or_else(|| {
                    Error::Invalid("an upload's body must be streamed".to_owned())
                })?;
                let declared = request.headers.get("content-length");
                let declared = declared.and_then(|length| length.trim().parse().ok());
                let body = Declared { body, declared };
                group = Some(upload.record.repository.clone());
                self.upload(&route, upload, block.as_deref(), *limit, body)
                    .await?
            }
            WriteCall::Assemble { upload, blocks } => {
                group = Some(upload.record.repository.clone());
                self.assemble(&route, upload, blocks).await?
            }
            WriteCall::Reserve {
                token,
                key,
                version,
            } => match self.scope(&route, token).await? {
                Ok(scope) => {
                    group = Some(scope.repository.clone());
                    self.reserve(&route, &scope, key, version).await?
                }
                Err(refused) => refused,
            },
            WriteCall::Finalize {
                token,
                key,
                version,
                size,
            } => match self.scope(&route, token).await? {
                Ok(scope) => {
                    group = Some(scope.repository.clone());
                    self.finalize(&route, &scope, key, version, *size).await?
                }
                Err(refused) => refused,
            },
            WriteCall::Lookup {
                token,
                keys,
                version,
            } => match self.scope(&route, token).await? {
                Ok(scope) => {
                    group = Some(scope.repository.clone());
                    self.find(&route, &scope, keys, version).await?
                }
                Err(refused) => refused,
            },
        };
        let answer = route.protocol.write_answer(&request, &call, outcome)?;
        let status = StatusCode::from_u16(answer.status)
            .map_err(|_| Error::Invalid(format!("status {} is not one", answer.status)))?;
        // A 5xx's cause, for its access line: the protocol's own words, at most a line's worth.
        let error = status.is_server_error().then(|| {
            let text = String::from_utf8_lossy(&answer.document.body);
            text.chars().take(200).collect::<String>().into()
        });
        let mut response = Response::new(Body::full(answer.document.body));
        *response.status_mut() = status;
        response.body_mut().note_mut().error = error;
        for (name, value) in answer.document.headers.iter() {
            if let (Ok(name), Ok(value)) = (
                http::HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                response.headers_mut().append(name, value);
            }
        }
        // Worded by the protocol already: the router's error wording leaves it alone.
        response.body_mut().note_mut().verbatim = true;
        response.body_mut().note_mut().group = group;
        Ok(with_outcome(response, "write", None))
    }

    /// The token's scope, or the outcome refusing it. Never trusts a token unverified.
    async fn scope(
        &self,
        route: &Route,
        token: &JobToken,
    ) -> Result<std::result::Result<JobScope, WriteOutcome>> {
        let Some(validator) = &route.validator else {
            return Ok(Err(WriteOutcome::Unauthenticated(
                "this cache has no job-token validator configured".to_owned(),
            )));
        };
        match validator.validate(token.0.clone()).await {
            Ok(scope) => Ok(Ok(scope)),
            Err(Error::Unauthenticated(reason)) => Ok(Err(WriteOutcome::Unauthenticated(reason))),
            Err(Error::Unavailable(reason)) => Ok(Err(WriteOutcome::Unavailable(reason))),
            Err(error) => Err(error),
        }
    }

    fn key(route: &Route, key: CacheKey) -> EntryKey {
        EntryKey {
            cache: route.name.clone(),
            key,
        }
    }

    /// Drops entries this module owns (reservations, parts), and from the index too.
    async fn drop_entries(&self, keys: Vec<EntryKey>) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let dropped = self
            .metadata
            .evict(
                Victims {
                    entries: keys,
                    blobs: Vec::new(),
                },
                SystemTime::now(),
            )
            .await?;
        for key in &dropped {
            self.memory.remove(&HashedKey::new(key.clone()));
        }
        Ok(())
    }

    /// The reservation of `record` and its upload id, if any.
    async fn reservation(&self, route: &Route, record: &Record) -> Result<Option<(Entry, String)>> {
        let entry = self
            .metadata
            .get_entry(Self::key(route, reserved_key(record)))
            .await?;
        Ok(entry.and_then(|entry| {
            let id = entry.headers.get(UPLOAD_FIELD)?.to_owned();
            Some((entry, id))
        }))
    }

    /// Whether `upload` is still the live upload of its record, or why not.
    async fn upload_live(
        &self,
        route: &Route,
        upload: &Upload,
    ) -> Result<std::result::Result<(), Gone>> {
        match self.reservation(route, &upload.record).await? {
            Some((held, id)) if id == upload.id => Ok(if live(held.last_used, SystemTime::now()) {
                Ok(())
            } else {
                Err(Gone::Expired)
            }),
            Some(_) => Ok(Err(Gone::Replaced)),
            None => Ok(Err(self.vanished(route, &upload.record).await?)),
        }
    }

    /// Why a record has no reservation: committed, or expired (or removed).
    async fn vanished(&self, route: &Route, record: &Record) -> Result<Gone> {
        let committed = self
            .metadata
            .get_entry(Self::key(route, committed_key(record)))
            .await?
            .is_some();
        Ok(if committed {
            Gone::Committed
        } else {
            Gone::Expired
        })
    }

    fn writable(scope: &JobScope, key: &str, version: &str) -> Option<Record> {
        let git_ref = scope.refs.iter().find(|r| r.write)?;
        Some(Record {
            repository: scope.repository.clone(),
            scope: git_ref.git_ref.clone(),
            version: version.to_owned(),
            key: key.to_owned(),
        })
    }

    async fn reserve(
        &self,
        route: &Route,
        scope: &JobScope,
        key: &str,
        version: &str,
    ) -> Result<WriteOutcome> {
        let Some(record) = Self::writable(scope, key, version) else {
            return Ok(WriteOutcome::Denied { write: true });
        };
        if self
            .metadata
            .get_entry(Self::key(route, committed_key(&record)))
            .await?
            .is_some()
        {
            return Ok(WriteOutcome::Exists);
        }
        if let Some(refused) = self.over_cap(route, &record).await? {
            return Ok(refused);
        }
        let reserved = Self::key(route, reserved_key(&record));
        // Twice at most: once more after taking over an expired reservation.
        for _ in 0..2 {
            let id = upload_id()?;
            let now = SystemTime::now();
            let mut headers = Headers::new();
            headers.append(UPLOAD_FIELD, id.clone());
            let entry = new_entry(empty_digest(), 0, headers, now);
            if self.metadata.insert_entry(reserved.clone(), entry).await? {
                return Ok(WriteOutcome::Reserved(Upload { record, id }));
            }
            let Some((held, old)) = self.reservation(route, &record).await? else {
                continue;
            };
            if live(held.last_used, now) {
                return Ok(WriteOutcome::Exists);
            }
            self.drop_entries(vec![
                reserved.clone(),
                Self::key(route, whole_key(&record.repository, &old)),
            ])
            .await?;
        }
        Ok(WriteOutcome::Exists)
    }

    /// The refusal of a reservation of `record` while uploads in progress hold the
    /// repository's cap or the cache's, if they do.
    async fn over_cap(&self, route: &Route, record: &Record) -> Result<Option<WriteOutcome>> {
        let Some(cap) = route.uploads_cap else {
            return Ok(None);
        };
        let caps = [
            (
                "repository",
                cap.repository,
                format!("p/{}/", field(&record.repository)),
            ),
            ("cache", cap.cache, "p/".to_owned()),
        ];
        for (over, limit, prefix) in caps {
            let Some(limit) = limit else {
                continue;
            };
            let held = self.uploads_held(route, prefix).await?;
            if held >= limit {
                return Ok(Some(
                    self.reservation_refused(route, record, over, held, limit),
                ));
            }
        }
        Ok(None)
    }

    /// The bytes the parts of live uploads hold, of those whose keys start with `prefix`.
    async fn uploads_held(&self, route: &Route, prefix: String) -> Result<u64> {
        let now = SystemTime::now();
        let mut listing = self
            .metadata
            .entries_with_prefix(route.name.clone(), prefix);
        // By upload: its newest part's last use (as eviction judges it) and its bytes.
        let mut uploads: HashMap<String, (SystemTime, u64)> = HashMap::new();
        while let Some(item) = next(&mut listing).await {
            let (key, entry) = item?;
            let Some(UploadKey::Part(upload)) = upload_of(key.as_str()) else {
                continue;
            };
            let held = uploads
                .entry(upload.to_owned())
                .or_insert((entry.last_used, 0));
            held.0 = held.0.max(entry.last_used);
            held.1 = held.1.saturating_add(entry.size);
        }
        Ok(uploads
            .values()
            .filter(|(used, _)| live(*used, now))
            .fold(0, |sum, (_, size)| sum.saturating_add(*size)))
    }

    /// A reservation refused at the uploads' cap (`over` is `repository` or `cache`): logged at
    /// WARN and counted, then answered.
    fn reservation_refused(
        &self,
        route: &Route,
        record: &Record,
        over: &'static str,
        held: u64,
        limit: u64,
    ) -> WriteOutcome {
        warn!(
            cache = %route.name,
            repository = %record.repository,
            scope = %record.scope,
            version = %record.version,
            key = %record.key,
            over,
            held,
            limit,
            "an Actions cache reservation is refused: uploads in progress hold their cap"
        );
        self.metrics.actions.reservations_refused.add(
            1,
            &[
                KeyValue::new("cache", route.name.as_str().to_owned()),
                KeyValue::new("reason", over),
            ],
        );
        let whose = if over == "repository" {
            "this repository's"
        } else {
            "this cache's"
        };
        WriteOutcome::Refused(format!(
            "{whose} uploads in progress hold {held} bytes, at their cap of {limit}: \
             this save is skipped; a later one goes ahead once they finish"
        ))
    }

    /// Spools `body`, hashing it, then stores it as a blob and records it under `at`. `None`
    /// when it is larger than `limit`. A declared length within the limit takes its room on
    /// the spool's disk first (`fetch/room.rs`): without room the body is read and dropped,
    /// then refused with a 503 to try again.
    async fn store(
        &self,
        route: &Route,
        at: &EntryKey,
        body: Declared,
        limit: u64,
    ) -> Result<Option<Entry>> {
        let Declared { mut body, declared } = body;
        let spool = Spool::create(&self.spool)?;
        if let Some(size) = declared.filter(|&size| size <= limit) {
            let Some(room) = self.room_for_spool(route, size).await else {
                drain(body, limit).await;
                return Err(Error::Unavailable(NO_ROOM_FOR_UPLOAD.to_owned()));
            };
            spool.hold(room);
        }
        let mut hasher = Sha256::new();
        let mut written = 0u64;
        while let Some(chunk) = next(&mut body).await {
            let chunk = chunk.map_err(|error| {
                Error::Invalid(format!("the upload's body could not be read: {error}"))
            })?;
            written += chunk.len() as u64;
            if written > limit {
                return Ok(None);
            }
            // Below the disk's free-space floor the upload stops; dropped, its spool is gone.
            if self.pins.reserved.breached() && spool.on_blob_disk() {
                self.abandoned(route, "spool");
                return Err(Error::Unavailable(NO_ROOM_FOR_UPLOAD.to_owned()));
            }
            hasher.update(&chunk);
            spool.write_at(written - chunk.len() as u64, chunk).await?;
        }
        let digest = Digest::from_bytes(hasher.finalize().into());
        let entry = new_entry(digest, written, Headers::new(), SystemTime::now());
        if !self
            .commit(route, at, entry.clone(), spool_body(spool, written), None)
            .await
        {
            return Err(Error::Unavailable(
                "the upload could not be stored".to_owned(),
            ));
        }
        Ok(Some(entry))
    }

    async fn upload(
        &self,
        route: &Route,
        upload: &Upload,
        block: Option<&str>,
        limit: u64,
        body: Declared,
    ) -> Result<WriteOutcome> {
        let call = if block.is_some() { "block" } else { "blob" };
        if let Err(gone) = self.upload_live(route, upload).await? {
            // Read first: answered while the client still sends, it sees a reset connection
            // (EPIPE) instead of the reason.
            drain(body.body, limit).await;
            return Ok(self.gone(route, &upload.record, Some(&upload.id), call, gone));
        }
        let at = Self::key(
            route,
            block.map_or_else(
                || whole_key(&upload.record.repository, &upload.id),
                |b| block_key(&upload.record.repository, &upload.id, b),
            ),
        );
        Ok(match self.store(route, &at, body, limit).await? {
            Some(_) => {
                self.renew_upload(route, upload, at).await?;
                WriteOutcome::Stored
            }
            None => WriteOutcome::TooLarge { limit },
        })
    }

    /// Renews an upload after a request stored `part`: its reservation and the part, at the
    /// same time, so the part's upload is live exactly as long as its reservation.
    async fn renew_upload(&self, route: &Route, upload: &Upload, part: EntryKey) -> Result<()> {
        let at = SystemTime::now();
        self.metadata
            .touch(vec![
                Touch {
                    key: Self::key(route, reserved_key(&upload.record)),
                    at,
                },
                Touch { key: part, at },
            ])
            .await
    }

    /// An upload that is not there: logged at WARN with the reason and counted, then answered.
    fn gone(
        &self,
        route: &Route,
        record: &Record,
        upload: Option<&str>,
        call: &'static str,
        gone: Gone,
    ) -> WriteOutcome {
        warn!(
            cache = %route.name,
            repository = %record.repository,
            scope = %record.scope,
            version = %record.version,
            key = %record.key,
            upload = upload.unwrap_or(""),
            call,
            reason = gone.reason(),
            "an Actions cache upload is gone: {}",
            gone.explain()
        );
        self.metrics.actions.uploads_gone.add(
            1,
            &[
                KeyValue::new("cache", route.name.as_str().to_owned()),
                KeyValue::new("reason", gone.reason()),
            ],
        );
        WriteOutcome::Gone(gone)
    }

    /// Joins the blocks, in order, into the whole upload: one pass to hash them, one to store
    /// the result under its digest. A single block is the whole upload as it is.
    async fn assemble(
        &self,
        route: &Route,
        upload: &Upload,
        blocks: &[String],
    ) -> Result<WriteOutcome> {
        if let Err(gone) = self.upload_live(route, upload).await? {
            return Ok(self.gone(route, &upload.record, Some(&upload.id), "block list", gone));
        }
        let mut parts = Vec::with_capacity(blocks.len());
        let mut pins = Vec::with_capacity(blocks.len());
        for block in blocks {
            let key = Self::key(
                route,
                block_key(&upload.record.repository, &upload.id, block),
            );
            let Some(entry) = self.metadata.get_entry(key.clone()).await? else {
                return Ok(WriteOutcome::MissingBlock(block.clone()));
            };
            // Held while the blocks are read, so eviction leaves their bytes alone.
            pins.push(
                self.pins
                    .pin(Some(&HashedKey::new(key.clone())), Some(entry.digest))
                    .await
                    .0,
            );
            parts.push((key, entry));
        }
        let whole = Self::key(route, whole_key(&upload.record.repository, &upload.id));
        let entry = if let [(_, only)] = &parts[..] {
            let entry = new_entry(only.digest, only.size, Headers::new(), SystemTime::now());
            self.metadata
                .put_entry(whole.clone(), entry.clone())
                .await?;
            entry
        } else {
            let digests: Vec<Digest> = parts.iter().map(|(_, entry)| entry.digest).collect();
            let mut hasher = Sha256::new();
            let mut size = 0u64;
            let mut joined = self.joined(digests.clone());
            while let Some(chunk) = next(&mut joined).await {
                let chunk = chunk?;
                size += chunk.len() as u64;
                hasher.update(&chunk);
            }
            let digest = Digest::from_bytes(hasher.finalize().into());
            let entry = new_entry(digest, size, Headers::new(), SystemTime::now());
            if !self
                .commit(route, &whole, entry.clone(), self.joined(digests), None)
                .await
            {
                return Err(Error::Unavailable(
                    "the joined upload could not be stored".to_owned(),
                ));
            }
            entry
        };
        drop(pins);
        let _ = entry;
        self.renew_upload(route, upload, whole).await?;
        let dropped: BTreeSet<EntryKey> = parts.into_iter().map(|(key, _)| key).collect();
        self.drop_entries(dropped.into_iter().collect()).await?;
        Ok(WriteOutcome::Stored)
    }

    /// The blobs `digests`, read in order as one stream.
    fn joined(&self, digests: Vec<Digest>) -> ByteStream {
        let blob = Arc::clone(&self.blob);
        let queue: VecDeque<Digest> = digests.into();
        unfold(
            (blob, queue, None::<ByteStream>),
            |(blob, mut queue, mut current)| async move {
                loop {
                    if let Some(stream) = current.as_mut()
                        && let Some(item) = next(stream).await
                    {
                        return Some((item, (blob, queue, current)));
                    }
                    let digest = queue.pop_front()?;
                    match blob.get(digest, ByteRange::FULL).await {
                        Ok(stream) => current = Some(stream),
                        Err(error) => {
                            let error = std::io::Error::other(error.to_string());
                            return Some((Err(error), (blob, VecDeque::new(), None)));
                        }
                    }
                }
            },
        )
    }

    async fn finalize(
        &self,
        route: &Route,
        scope: &JobScope,
        key: &str,
        version: &str,
        size: u64,
    ) -> Result<WriteOutcome> {
        let Some(record) = Self::writable(scope, key, version) else {
            return Ok(WriteOutcome::Denied { write: true });
        };
        let Some((held, id)) = self.reservation(route, &record).await? else {
            let gone = self.vanished(route, &record).await?;
            return Ok(self.gone(route, &record, None, "finalize", gone));
        };
        if !live(held.last_used, SystemTime::now()) {
            return Ok(self.gone(route, &record, Some(&id), "finalize", Gone::Expired));
        }
        let whole = Self::key(route, whole_key(&record.repository, &id));
        let Some(uploaded) = self.metadata.get_entry(whole.clone()).await? else {
            // A finalize racing this one may have committed the upload since its reservation was
            // read here, dropping the reservation and the upload's parts with it: then the
            // record is committed, not incomplete.
            let gone = match self.vanished(route, &record).await? {
                Gone::Committed => Gone::Committed,
                _ => Gone::Incomplete,
            };
            return Ok(self.gone(route, &record, Some(&id), "finalize", gone));
        };
        if uploaded.size != size {
            return Ok(WriteOutcome::SizeMismatch {
                claimed: size,
                stored: uploaded.size,
            });
        }
        let now = SystemTime::now();
        let mut headers = Headers::new();
        headers.append("content-type", "application/octet-stream");
        let mut entry = new_entry(uploaded.digest, uploaded.size, headers, now);
        entry.group = Some(record.repository.clone());
        entry.validators.etag = Some(format!("\"{}\"", uploaded.digest));
        entry.validators.last_modified = Some(httpdate::fmt_http_date(now));
        // The upload's blob is pinned until the entry refers to it, so the orphan sweep cannot
        // take it between dropping the parts and the insert.
        let (_pin, _) = self.pins.pin(None, Some(uploaded.digest)).await;
        let committed = self
            .metadata
            .insert_entry(Self::key(route, committed_key(&record)), entry)
            .await?;
        self.drop_entries(vec![Self::key(route, reserved_key(&record)), whole])
            .await?;
        if !committed {
            return Ok(WriteOutcome::Exists);
        }
        let (cache, size) = (route.name.as_str(), uploaded.size);
        self.metrics.actions.saved(cache, size);
        self.metrics
            .stats
            .saved(cache, Some(&record.repository), size);
        Ok(WriteOutcome::Committed {
            id: entry_id(&uploaded.digest),
        })
    }

    /// Restore matching: for each readable scope in the token's order, each key in order, an
    /// exact match first, then the newest entry the key prefixes. An entry whose blob is gone is
    /// dropped and the search goes on: a download URL promises bytes.
    async fn find(
        &self,
        route: &Route,
        scope: &JobScope,
        keys: &[String],
        version: &str,
    ) -> Result<WriteOutcome> {
        let readable: Vec<&str> = scope
            .refs
            .iter()
            .filter(|r| r.read)
            .map(|r| r.git_ref.as_str())
            .collect();
        if readable.is_empty() {
            return Ok(WriteOutcome::Denied { write: false });
        }
        for git_ref in readable {
            for key in keys {
                let record = Record {
                    repository: scope.repository.clone(),
                    scope: git_ref.to_owned(),
                    version: version.to_owned(),
                    key: key.clone(),
                };
                if let Some(found) = self.exact(route, &record).await? {
                    return Ok(found);
                }
                if let Some(found) = self.newest_with_prefix(route, &record).await? {
                    return Ok(found);
                }
            }
        }
        Ok(WriteOutcome::Miss)
    }

    /// `entry` as a lookup's answer for `record`, if its blob is still there; else it is
    /// dropped.
    async fn present(
        &self,
        at: EntryKey,
        record: Record,
        entry: &Entry,
    ) -> Result<Option<WriteOutcome>> {
        if self.blob.head(entry.digest).await?.is_some() {
            return Ok(Some(WriteOutcome::Found {
                record,
                size: entry.size,
            }));
        }
        warn!(cache = %at.cache, key = %at.key, "an Actions cache entry's blob is gone; dropping the entry");
        self.drop_entries(vec![at]).await?;
        Ok(None)
    }

    async fn exact(&self, route: &Route, record: &Record) -> Result<Option<WriteOutcome>> {
        let at = Self::key(route, committed_key(record));
        let Some(Cached::Entry(entry)) = self.lookup(&HashedKey::new(at.clone())).await? else {
            return Ok(None);
        };
        self.present(at, record.clone(), &entry).await
    }

    async fn newest_with_prefix(
        &self,
        route: &Route,
        record: &Record,
    ) -> Result<Option<WriteOutcome>> {
        let prefix = record_prefix('e', record);
        let mut listing = self
            .metadata
            .entries_with_prefix(route.name.clone(), format!("{prefix}{}", record.key));
        let mut candidates: Vec<(CacheKey, Entry)> = Vec::new();
        while let Some(item) = next(&mut listing).await {
            candidates.push(item?);
        }
        drop(listing);
        // Newest first; of two made at once, the later key, so the choice is stable.
        candidates.sort_by(|(ka, a), (kb, b)| {
            b.fetched_at
                .cmp(&a.fetched_at)
                .then_with(|| kb.as_str().cmp(ka.as_str()))
        });
        for (key, entry) in candidates {
            let Some(matched) = key.as_str().strip_prefix(&prefix) else {
                continue;
            };
            let found = Record {
                key: matched.to_owned(),
                ..record.clone()
            };
            if let Some(found) = self.present(Self::key(route, key), found, &entry).await? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Serves a committed entry from the blob store, ranges honoured.
    async fn serve_record(
        &self,
        route: &Route,
        request: &Request,
        record: &Record,
        range: Option<&str>,
    ) -> Result<Response> {
        let at = Self::key(route, committed_key(record));
        let mut request = request.clone();
        let mut headers = Headers::new();
        for (name, value) in request.headers.iter() {
            if name != "range" {
                headers.append(name, value);
            }
        }
        if let Some(range) = range {
            headers.append("range", range);
        }
        request.headers = headers;
        let plan = Plan {
            key: at.key.clone(),
            class: Class::Immutable,
            upstreams: Vec::new(),
            expected_digest: None,
            rewrite: false,
            group: None,
            fresh_after: Vec::new(),
            stats_type: None,
        };
        loop {
            let Some(Cached::Entry(entry)) = self.lookup(&HashedKey::new(at.clone())).await? else {
                return Err(Error::NotFound);
            };
            let (pin, waited) = self
                .pins
                .pin(Some(&HashedKey::new(at.clone())), Some(entry.digest))
                .await;
            if waited {
                continue;
            }
            let Some(mut response) = self
                .serve_entry(
                    route,
                    &request,
                    &plan,
                    &HashedKey::new(at.clone()),
                    (&entry, Some(&entry)),
                    None,
                    pin,
                )
                .await?
            else {
                self.memory.remove(&HashedKey::new(at.clone()));
                return Err(Error::NotFound);
            };
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            return Ok(with_outcome(response, "hit", None));
        }
    }
}
