//! Revalidating a document that is only ever appended to between rewrites (the `RubyGems` compact
//! index, [`cachedaddy_api::Protocol::append_only`]) by what follows its stale copy: upstream is
//! asked for the bytes from the copy's last one on (`Range: bytes=<size - 1>-`, with the copy's
//! validators), and a `206` that starts with that byte and whose whole-file SHA-256 (RFC 9530's
//! `Repr-Digest`, or the older `Digest`) is the copy's bytes with the rest appended becomes the
//! new entry: the copy read back from the blob store and the rest written after it in a spool,
//! hashed as it lands, then committed as a whole fetch is. Anything that does not append cleanly
//! (no such digest, a mismatch: the file was rewritten; a range that is not the one asked)
//! fetches it whole instead; so does a `416` (it shrank).

use std::sync::Arc;
use std::time::SystemTime;

use cachedaddy_api::{ByteRange, Digest, Entry};
use http::{HeaderMap, StatusCode};
use sha2::{Digest as _, Sha256};
use tracing::{info, warn};

use super::flight::{Flight, Settled};
use super::parts::content_range;
use super::spool::Spool;
use super::stream::next;
use super::upstream::Answer;
use super::{Counted, Inner, Job, entry_headers, kept_headers, spool_body, validators, with_kept};

/// The `Range` a revalidation of a copy of `size` bytes asks for: from its last byte on, which
/// the answer must repeat, so a file that changed under it is told apart from one appended to.
pub(super) fn tail_range(size: u64) -> String {
    format!("bytes={}-", size.saturating_sub(1))
}

/// The whole file's SHA-256 an answer names: in `Repr-Digest` (`sha-256=:<base64>:`, RFC 9530)
/// or the older `Digest` (`sha-256=<base64>`, RFC 3230), each perhaps among other algorithms.
pub(super) fn whole_sha256(headers: &HeaderMap) -> Option<[u8; 32]> {
    ["repr-digest", "digest"]
        .into_iter()
        .flat_map(|name| headers.get_all(name))
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(|member| {
            let (algorithm, value) = member.trim().split_once('=')?;
            if !algorithm.trim().eq_ignore_ascii_case("sha-256") {
                return None;
            }
            let value = value.trim().trim_matches(':').trim_matches('"');
            crate::auth::base64(value)?.try_into().ok()
        })
}

impl Inner {
    /// A `206` to the revalidation of `old` by its tail: stored as the new entry when it appends
    /// to `old` cleanly, and the flight settled (`true`); `false`, nothing settled, when it does
    /// not, so the caller fetches the document whole.
    pub(super) async fn append(
        &self,
        flight: &Arc<Flight>,
        job: &Job,
        old: &Entry,
        answer: Answer,
    ) -> bool {
        let route = &job.route;
        let key = &job.key.key;
        let Some((start, end, total)) = content_range(&answer.headers) else {
            info!(cache = %route.name, %key, "a revalidation by range was answered without a Content-Range; fetching it whole");
            return false;
        };
        if start + 1 != old.size || end + 1 != total || total < old.size {
            info!(cache = %route.name, %key, start, end, total, size = old.size, "a revalidation by range was answered another range; fetching it whole");
            return false;
        }
        let Some(expected) = whole_sha256(&answer.headers) else {
            info!(cache = %route.name, %key, "a revalidation by range was answered without the whole file's digest; fetching it whole");
            return false;
        };
        let spool = match Spool::create(&self.spool) {
            Ok(spool) => spool,
            Err(error) => {
                self.spool_failed(route, &error, "cannot create a spool file");
                flight.settle(Settled::Status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error: no spool".into(),
                ));
                return true;
            }
        };
        if !self.spool_room(flight, job, &spool, Some(total)).await {
            return true;
        }
        let headers = answer.headers.clone();
        let mut hasher = Sha256::new();
        let Some(last) = self.spool_copy(job, old, &spool, &mut hasher).await else {
            return false;
        };
        if !self
            .spool_tail(job, answer, last, (&spool, old.size, total), &mut hasher)
            .await
        {
            return false;
        }
        let digest = Digest::from_bytes(hasher.finalize().into());
        if *digest.as_bytes() != expected {
            info!(cache = %route.name, %key, "the copy with the range appended is not the file upstream names: it was rewritten; fetching it whole");
            return false;
        }
        self.count(route, job.lookup, Counted::Miss);
        let now = SystemTime::now();
        let entry = Entry {
            digest,
            size: total,
            headers: with_kept(
                entry_headers(&headers, route.protocol.stored_fields(), false),
                &kept_headers(route, &job.plan, &headers),
            ),
            validators: validators(&headers),
            fetched_at: now,
            last_used: now,
            group: job.plan.group.clone(),
        };
        let also = route.protocol.digest_key(&job.plan, &digest);
        if self
            .commit(
                route,
                &job.key,
                entry.clone(),
                spool_body(spool, total),
                also,
            )
            .await
        {
            flight.settle(Settled::Entry {
                entry,
                result: "appended",
                stored: true,
            });
        } else {
            // Not stored: the copy still is, and serves until the next revalidation.
            flight.settle(Settled::Stale(old.clone()));
        }
        true
    }

    /// `old`'s bytes, read back from the blob store into the start of `spool` and hashed; its
    /// last byte, or `None` when it cannot be read whole.
    async fn spool_copy(
        &self,
        job: &Job,
        old: &Entry,
        spool: &Spool,
        hasher: &mut Sha256,
    ) -> Option<u8> {
        let route = &job.route;
        let key = &job.key.key;
        let mut copy = match self.blob.get(old.digest, ByteRange::FULL).await {
            Ok(copy) => copy,
            Err(error) => {
                warn!(cache = %route.name, %key, %error, "cannot read the copy to append to; fetching it whole");
                return None;
            }
        };
        let mut written = 0u64;
        let mut last = None;
        while let Some(chunk) = next(&mut copy).await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    warn!(cache = %route.name, %key, %error, "cannot read the copy to append to; fetching it whole");
                    return None;
                }
            };
            hasher.update(&chunk);
            last = chunk.last().copied().or(last);
            let len = chunk.len() as u64;
            if let Err(error) = self.spool_write(spool, written, chunk).await {
                self.spool_failed(route, &error, "cannot write the spool");
                return None;
            }
            written += len;
        }
        if written != old.size {
            warn!(cache = %route.name, %key, written, size = old.size, "the copy to append to is not its size; fetching it whole");
            return None;
        }
        last
    }

    /// What follows the copy of `size` bytes, from its `last` byte on, written after it in
    /// `spool` and hashed; `false` when it does not start with that byte or does not end at
    /// `total`.
    async fn spool_tail(
        &self,
        job: &Job,
        answer: Answer,
        last: u8,
        (spool, size, total): (&Spool, u64, u64),
        hasher: &mut Sha256,
    ) -> bool {
        let route = &job.route;
        let key = &job.key.key;
        let mut written = size;
        let mut tail = answer.into_stream(&self.metrics);
        let mut overlapped = false;
        while let Some(chunk) = next(&mut tail).await {
            let mut chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    warn!(cache = %route.name, %key, %error, "the appended bytes failed; fetching it whole");
                    return false;
                }
            };
            if !overlapped {
                if chunk.is_empty() {
                    continue;
                }
                if chunk[0] != last {
                    info!(cache = %route.name, %key, "the range does not start with the copy's last byte: the file was rewritten; fetching it whole");
                    return false;
                }
                overlapped = true;
                chunk = chunk.slice(1..);
            }
            hasher.update(&chunk);
            let len = chunk.len() as u64;
            if let Err(error) = self.spool_write(spool, written, chunk).await {
                self.spool_failed(route, &error, "cannot write the spool");
                return false;
            }
            written += len;
        }
        if !overlapped || written != total {
            info!(cache = %route.name, %key, written, total, "the appended bytes ended short; fetching it whole");
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use http::{HeaderMap, HeaderValue};

    use super::{tail_range, whole_sha256};

    #[test]
    fn the_tail_is_asked_from_the_last_byte() {
        assert_eq!(tail_range(100), "bytes=99-");
        assert_eq!(tail_range(1), "bytes=0-");
    }

    #[test]
    fn the_whole_files_digest_is_read_from_either_field() {
        // SHA-256 of "abc".
        let sha = [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ];
        let b64 = "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=";
        for (name, value) in [
            ("repr-digest", format!("sha-256=:{b64}:")),
            ("repr-digest", format!("sha-512=:AAAA:, sha-256=:{b64}:")),
            ("digest", format!("sha-256={b64}")),
            ("digest", format!("SHA-256=\"{b64}\"")),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(name, HeaderValue::from_str(&value).unwrap());
            assert_eq!(whole_sha256(&headers), Some(sha), "{name}: {value}");
        }
        let mut headers = HeaderMap::new();
        assert_eq!(whole_sha256(&headers), None);
        headers.insert("repr-digest", HeaderValue::from_static("sha-512=:AAAA:"));
        assert_eq!(whole_sha256(&headers), None);
        headers.insert("digest", HeaderValue::from_static("sha-256=notbase64!"));
        assert_eq!(whole_sha256(&headers), None);
    }
}
