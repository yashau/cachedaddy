//! A body from upstream to its spool, hashed as it lands and read by every waiter, then checked
//! and committed: put in the blob store from the spool and recorded with `put_entry` (the docs,
//! *A request, end to end*, steps 8 and 9).

use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use bytes::Bytes;
use cachedaddy_api::{ByteStream, CacheKey, Checksum, Digest, Entry, EntryKey, LeaseKey};
use http::{HeaderMap, StatusCode, header};
use tracing::field::Empty;
use tracing::{Instrument as _, error, info_span, warn};

use super::flight::{End, Flight, Settled, State, Streaming};
use super::hot::Hot;
use super::kept_headers;
use super::memory::Cached;
use super::room;
use super::spool::Spool;
use super::spool_body;
use super::stream::next;
use super::streaming_head;
use super::tail::RELAY;
use super::upstream::Answer;
use super::{Hashes, Inner, Job, aged, attributes, coded, entry_headers, expected_checksums};
use super::{validators, with_kept, with_later};
use crate::hashing::HashedKey;
use crate::leases::Holding;
use crate::reserve::BelowFloor;
use crate::route::Route;
use crate::telemetry::SPANS;

impl Inner {
    /// Downloads a body into a new spool, hashing it; publishes it to waiters when `publish`.
    /// The digest and size once complete and checked, or `None` after the flight was settled or
    /// failed.
    pub(super) async fn download(
        &self,
        flight: &Arc<Flight>,
        job: &Job,
        answer: Answer,
        publish: bool,
    ) -> Option<(Spool, Digest, u64, HeaderMap)> {
        let route = &job.route;
        let spool = match Spool::create(&self.spool) {
            Ok(spool) => spool,
            Err(error) => {
                self.spool_failed(route, &error, "cannot create a spool file");
                flight.settle(Settled::Status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error: no spool".into(),
                ));
                return None;
            }
        };
        let declared = answer
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        if !self.spool_room(flight, job, &spool, declared).await {
            return None;
        }
        let upstream_headers = answer.headers.clone();
        let expected = expected_checksums(job, &upstream_headers);
        if publish {
            flight.state.send_replace(State::Streaming(Streaming {
                head: Arc::new(streaming_head(
                    route,
                    &job.plan,
                    &upstream_headers,
                    declared,
                    expected.clone(),
                )),
                spool: spool.clone(),
                written: 0,
                end: End::Open,
            }));
        }
        let fail = |reason: String| {
            if publish {
                flight.end(End::Failed(reason.into()));
            } else {
                flight.settle(Settled::Status(
                    StatusCode::BAD_GATEWAY,
                    format!("bad gateway: {reason}").into(),
                ));
            }
        };
        // Checksum documents still being read may name any algorithm: every one is hashed.
        let later = job
            .later
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let all = later.is_some();
        let fetched = self
            .fetch_body(
                flight,
                job,
                answer,
                &spool,
                (expected.as_slice(), all),
                publish,
            )
            .await;
        let (hasher, written) = match fetched {
            Ok(fetched) => fetched,
            Err(reason) => {
                fail(reason);
                // The checksum work this fetch started is waited for even so: a fetch leaves
                // only once nothing it started runs (an idle fetcher has nothing in flight).
                if let Some(later) = later {
                    let _ = later.await;
                }
                return None;
            }
        };
        // A checksum document that waits on this fetch fails it (logged where it was seen).
        let Ok(expected) = with_later(job, expected, later).await.map_err(fail) else {
            return None;
        };
        let (digest, wrong) = hasher.finish(&expected);
        let mismatch = if declared.is_some_and(|declared| declared != written) {
            Some(format!(
                "{written} bytes arrived, not the {} upstream declared",
                declared.unwrap_or_default()
            ))
        } else {
            wrong.map(|expected| format!("the body does not hash to {expected:?}"))
        };
        if let Some(reason) = mismatch {
            self.metrics
                .upstream
                .verification_failures
                .add(1, &attributes(route));
            error!(cache = %route.name, key = %job.key.key, reason, "verification failed; nothing stored");
            fail(format!("verification failed: {reason}"));
            return None;
        }
        if publish {
            flight.end(End::Verified);
        }
        Some((spool, digest, written, upstream_headers))
    }

    /// Reads `answer`'s body into `spool` in order, hashing it (in every algorithm when `all`,
    /// beside the expected digests' own), and publishes each chunk to
    /// `flight`'s waiters when `publish`. Its hashes and length, or why it failed (logged).
    pub(super) async fn fetch_whole(
        &self,
        flight: &Arc<Flight>,
        job: &Job,
        answer: Answer,
        spool: &Spool,
        (expected, all): (&[Checksum], bool),
        publish: bool,
    ) -> std::result::Result<(Hashes, u64), String> {
        let route = &job.route;
        let mut body = answer.into_stream(&self.metrics);
        let mut hasher = Hashes::new(expected, super::every_algorithm(job, all));
        let mut written = 0u64;
        while let Some(chunk) = next(&mut body).await {
            let chunk = chunk.map_err(|error| {
                warn!(cache = %route.name, key = %job.key.key, %error, "upstream body failed");
                error.to_string()
            })?;
            hasher.update(&chunk);
            let len = chunk.len() as u64;
            if let Err(error) = self
                .stream_write(route, spool, written, chunk, publish)
                .await
            {
                self.spool_failed(route, &error, "cannot write the spool");
                return Err(format!("cannot spool: {error}"));
            }
            written += len;
            if publish {
                flight.wrote(len);
            }
        }
        Ok((hasher, written))
    }

    /// Warns that upstream failed and a client got `status` for it, with nothing cached to
    /// serve: at most once per cache and upstream host every [`WARN_EVERY`], saying how many
    /// were left out since, so a dead upstream cannot flood the log.
    pub(super) fn unanswered(
        &self,
        route: &Route,
        upstream: &str,
        failure: &str,
        status: StatusCode,
    ) {
        let host = upstream
            .parse::<http::Uri>()
            .ok()
            .and_then(|uri| uri.host().map(str::to_owned))
            .unwrap_or_default();
        let Some(suppressed) = self.warned.due(route.name.as_str(), &host) else {
            return;
        };
        warn!(
            cache = %route.name,
            host,
            status = status.as_u16(),
            error = failure,
            suppressed,
            "upstream failed and nothing is cached to serve instead"
        );
    }

    /// Writes a chunk to a spool, or fails as a test asked. Below the blob store's disk's
    /// free-space floor it writes nothing to the disk and fails ([`BelowFloor`]), unless the
    /// spool's tail is in memory already ([`Inner::stream_write`]).
    pub(super) async fn spool_write(
        &self,
        spool: &Spool,
        offset: u64,
        chunk: Bytes,
    ) -> std::io::Result<()> {
        if self.below_floor(spool) {
            return Err(BelowFloor::io());
        }
        #[cfg(test)]
        if let Some(kind) = *self
            .spool_fault
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Err(std::io::Error::from(kind));
        }
        spool.write_at(offset, chunk).await
    }

    /// Writes a chunk of a body arriving in order at `offset`, every byte before it written.
    /// Below the blob store's disk's free-space floor, the spool stops growing on the disk
    /// first: the rest of the body is relayed to the fetch's clients through memory when it is
    /// `published` to them, else kept whole in memory for the fetch to read back (a document to
    /// rewrite). Either way the fetch is abandoned, never stored, and its clients still get all
    /// of it.
    pub(super) async fn stream_write(
        &self,
        route: &Route,
        spool: &Spool,
        offset: u64,
        chunk: Bytes,
        published: bool,
    ) -> std::io::Result<()> {
        if self.below_floor(spool) {
            if published {
                let Some(reserved) = self.memory.reserve(RELAY).await else {
                    return Err(BelowFloor::io());
                };
                spool.relay(offset, reserved);
            } else {
                spool.keep(offset, Arc::clone(&self.memory));
            }
            self.abandoned(route, "spool");
        }
        self.spool_write(spool, offset, chunk).await
    }

    /// Whether a write to `spool` would take the blob store's disk below its free-space floor:
    /// the disk is below it, the spool is on it, and still growing there.
    fn below_floor(&self, spool: &Spool) -> bool {
        self.pins.reserved.breached() && spool.on_blob_disk() && !spool.in_memory()
    }

    /// Streams a body to every waiter through the spool, then commits it; not when the spool
    /// stopped growing on the disk below its floor ([`Inner::stream_write`]): its clients have
    /// it, and nothing is stored.
    pub(super) async fn stream(&self, flight: &Arc<Flight>, job: &Job, answer: Answer) {
        let Some((spool, digest, size, headers)) = self.download(flight, job, answer, true).await
        else {
            return;
        };
        if spool.in_memory() {
            return;
        }
        let now = SystemTime::now();
        let coded = Self::coded(&job.route, &job.plan);
        let mut stored = with_kept(
            entry_headers(&headers, job.route.protocol.stored_fields(), coded),
            &kept_headers(&job.route, &job.plan, &headers),
        );
        if let Some(released) = job.released {
            let ms = released
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |since| since.as_millis());
            stored.append(aged::RELEASED, ms.to_string());
        }
        let entry = Entry {
            digest,
            size,
            headers: stored,
            validators: validators(&headers),
            fetched_at: now,
            last_used: now,
            group: job.plan.group.clone(),
        };
        let also = job.route.protocol.digest_key(&job.plan, &digest);
        let committed = self
            .commit(
                &job.route,
                &job.key,
                entry.clone(),
                spool_body(spool.clone(), size),
                also,
            )
            .await;
        if committed && coded {
            self.derive(
                &job.route,
                &job.key,
                &entry,
                coded::Source::Spool(spool, size),
            )
            .await;
        }
    }

    /// Stores the blob, then the entry (and under `also`, the protocol's
    /// [`cachedaddy_api::Protocol::digest_key`], too); the index learns it. A failure is logged:
    /// the clients already have verified bytes, and the next request fetches again.
    ///
    /// The digest is pinned from before the put until the entry is in the index, so the orphan
    /// sweep cannot delete the bytes between a put that found them already stored and the
    /// `put_entry` that refers to them again; if the sweep is deleting them right now, the pin
    /// waits for it and the put writes them anew. The blob's lease on the coordinator does the
    /// same against every other replica's sweep.
    pub(super) async fn commit(
        &self,
        route: &Route,
        at: &EntryKey,
        entry: Entry,
        body: ByteStream,
        also: Option<CacheKey>,
    ) -> bool {
        let span = info_span!(
            target: SPANS,
            "write",
            cachedaddy.cache = route.name.as_str(),
            cachedaddy.bytes = entry.size,
            cachedaddy.digest = %entry.digest,
            otel.status_message = Empty,
        );
        let stored = self
            .commit_work(route, at, entry, body, also)
            .instrument(span.clone())
            .await;
        if !stored {
            span.record("otel.status_message", "not stored");
        }
        stored
    }

    /// [`Inner::commit`]'s work, in its span.
    async fn commit_work(
        &self,
        route: &Route,
        at: &EntryKey,
        entry: Entry,
        body: ByteStream,
        also: Option<CacheKey>,
    ) -> bool {
        let Some(room) = self.room_for_blob(route, entry.size).await else {
            return false;
        };
        let (_pin, _) = self.pins.pin(None, Some(entry.digest)).await;
        // Held until the entry refers to the bytes, so no replica's sweep deletes them between a
        // put that finds them stored and the `put_entry`; dropped (released) on every return.
        let _blob = match Holding::acquire(&self.coordinator, LeaseKey::Blob(entry.digest)).await {
            Ok(held) => held,
            Err(error) => {
                error!(cache = %route.name, key = %at.key, %error, "cannot store the blob: no lease on it");
                return false;
            }
        };
        if let Err(error) = self
            .blob
            .put(entry.digest, entry.size, room.meter(body))
            .await
        {
            if room::disk_full(&error) {
                self.disk_full(route, "blob", &error);
            } else if room::below_floor(&error) {
                self.abandoned(route, "blob");
            } else {
                error!(cache = %route.name, key = %at.key, %error, "cannot store the blob");
            }
            return false;
        }
        if let Err(error) = self.metadata.put_entry(at.clone(), entry.clone()).await {
            if room::disk_full(&error) {
                // The metadata store's disk: it refused the write cleanly and stays in service.
                self.metadata_full(route, &error);
            } else {
                error!(cache = %route.name, key = %at.key, %error, "cannot record the entry");
            }
            return false;
        }
        if let Some(key) = also.filter(|key| *key != at.key) {
            let key = EntryKey {
                cache: route.name.clone(),
                key,
            };
            match self.metadata.put_entry(key.clone(), entry.clone()).await {
                Ok(()) => self
                    .memory
                    .insert(HashedKey::new(key), Cached::Entry(Hot::new(entry.clone()))),
                Err(error) => {
                    error!(cache = %route.name, key = %key.key, %error, "cannot record the entry under its digest");
                }
            }
        }
        self.memory
            .insert(HashedKey::new(at.clone()), Cached::Entry(Hot::new(entry)));
        self.pins.committed();
        true
    }
}
