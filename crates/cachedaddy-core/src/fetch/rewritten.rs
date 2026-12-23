//! Rewritten documents (the docs, *The fetcher*, *Rewritten documents*): spooled and verified,
//! then read whole, decoded, rewritten and hashed as one piece of heavy work ([`super::heavy`]),
//! stored, and their codings derived, all before the fetch's waiters are served. Once per fetch:
//! a hit streams the stored bytes and a 304 renews the entry without touching them.
//!
//! Without room on the disk (the docs, *Never full*), a document is kept in memory instead of
//! spooled ([`super::tail`]), and when the rewritten document cannot be stored its clients are
//! served it from memory ([`Unstored`]); the next request fetches it again.

use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use cachedaddy_api::{Digest, Document, Entry, Method, Plan, Request};
use http::{HeaderMap, StatusCode, header};
use sha2::{Digest as _, Sha256};
use tokio::task::JoinError;
use tracing::warn;

use super::flight::{Flight, Settled};
use super::heavy::{Unread, chunked, discard, read_whole};
use super::hot::{ServedHead, hit_headers};
use super::memory::Reservation;
use super::none_match;
use super::upstream::Answer;
use super::{
    Inner, Job, REWRITE_FACTOR, coded, coding, entry_headers, kept_headers, spool_body_here,
    validators, with_kept,
};
use crate::body::Body;
use crate::handler::Response;
use crate::route::Route;

impl Inner {
    /// Fetches, rewrites and stores a document a plan rewrites, and settles the flight with it.
    pub(super) async fn rewrite(&self, flight: &Arc<Flight>, job: &Job, answer: Answer) {
        let Some((spool, _, size, upstream_headers)) =
            self.download(flight, job, answer, false).await
        else {
            return;
        };
        let coded = Self::coded(&job.route, &job.plan);
        // A compressible document is rewritten decoded; the result is stored plain, and its
        // codings derived from it.
        let coding = if coded {
            match upstream_coding(&upstream_headers) {
                Ok(coding) => coding,
                Err(message) => {
                    warn!(cache = %job.route.name, key = %job.key.key, error = %message, "a document to rewrite came in a coding the cache cannot read");
                    flight.settle(Settled::Status(StatusCode::BAD_GATEWAY, message.into()));
                    return;
                }
            }
        } else {
            None
        };
        // The protocol's own fields go to the rewrite too, which keeps what still holds of
        // them (a `Link` it points at the cache) in what it returns.
        let headers = entry_headers(&upstream_headers, job.route.protocol.stored_fields(), false);
        let protocol = Arc::clone(&job.route.protocol);
        let request = job.request.clone();
        let memory = Arc::clone(&self.memory);
        let runtime = tokio::runtime::Handle::current();
        // Read (decoded as it is read), rewritten and hashed off the runtime, in a slot if big.
        let done = self
            .heavy
            .run(size, move || {
                let mut body = spool_body_here(spool, size);
                if let Some(coding) = coding {
                    body = coding::decode(coding, body);
                }
                // Reserved as the document grows: three times its decoded size.
                let (whole, held) =
                    runtime.block_on(read_whole(&memory, body, size, REWRITE_FACTOR))?;
                let document = protocol
                    .rewrite(
                        &request,
                        Document {
                            headers,
                            body: whole,
                        },
                    )
                    .map_err(Failed::Rewrite)?;
                let digest = Digest::from_bytes(Sha256::digest(&document.body).into());
                Ok::<_, Failed>((document, digest, held))
            })
            .await
            .unwrap_or_else(|error| Err(Failed::Panicked(error)));
        let (document, digest, held) = match done {
            Ok(done) => done,
            Err(failed) => {
                let (status, message) = failed.answer(coding.is_some());
                warn!(cache = %job.route.name, key = %job.key.key, status = status.as_u16(), error = %message, "a document to rewrite failed");
                flight.settle(Settled::Status(status, message.into()));
                return;
            }
        };
        let now = SystemTime::now();
        let entry = Entry {
            digest,
            size: document.body.len() as u64,
            headers: with_kept(
                document.headers,
                &kept_headers(&job.route, &job.plan, &upstream_headers),
            ),
            validators: validators(&upstream_headers),
            fetched_at: now,
            last_used: now,
            group: job.plan.group.clone(),
        };
        self.store_rewritten(flight, job, entry, document.body, held, coded)
            .await;
    }

    /// Stores a rewritten document and settles the flight with it, its codings derived; served
    /// from memory instead when it cannot be stored.
    async fn store_rewritten(
        &self,
        flight: &Flight,
        job: &Job,
        entry: Entry,
        body: Bytes,
        held: Vec<Reservation>,
        coded: bool,
    ) {
        let stored = self
            .commit(
                &job.route,
                &job.key,
                entry.clone(),
                chunked(body.clone()),
                None,
            )
            .await;
        if !stored {
            // Not stored (no room on the disk for it, most likely): its clients get it from
            // memory all the same.
            flight.settle(Settled::Document(Arc::new(Unstored {
                entry,
                body,
                _held: held,
            })));
            return;
        }
        drop(held);
        // Derived before the waiters are served, so a cold client gets a coding it accepts
        // too; a document's codings take milliseconds (the docs, *Compression*).
        if coded {
            self.derive(&job.route, &job.key, &entry, coded::Source::Bytes(body))
                .await;
        } else {
            discard(body);
        }
        flight.settle(Settled::Entry {
            entry,
            result: "miss",
            stored: true,
        });
    }
}

/// A rewritten document that could not be stored, served to the fetch's clients from memory,
/// whole (a `Range` is answered with all of it, as RFC 9110 allows) and plain.
#[derive(Debug)]
pub(crate) struct Unstored {
    entry: Entry,
    body: Bytes,
    /// Its room in the memory cap.
    _held: Vec<Reservation>,
}

impl Unstored {
    /// The answer to `request`: the document as a hit would serve it, or `304` for a client
    /// that has it.
    pub(super) fn response(&self, route: &Route, request: &Request, plan: &Plan) -> Response {
        let head = ServedHead::new(&self.entry, true);
        let mut headers = hit_headers(route, plan, &self.entry, &head, None);
        headers.remove(header::ACCEPT_RANGES);
        let has_it = request
            .headers
            .get("if-none-match")
            .is_some_and(|value| none_match(value, &head.etag));
        let (status, body) = if has_it {
            headers.remove(header::CONTENT_LENGTH);
            (StatusCode::NOT_MODIFIED, Body::empty())
        } else if request.method == Method::Head {
            (StatusCode::OK, Body::empty())
        } else {
            (StatusCode::OK, Body::full(self.body.clone()))
        };
        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        response
    }
}

/// The coding upstream sent a compressible document in (`None` for none), or why the cache
/// cannot decode it.
fn upstream_coding(headers: &HeaderMap) -> Result<Option<coding::Coding>, String> {
    let value = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok());
    match coding::Form::of(value) {
        coding::Form::Identity => Ok(None),
        coding::Form::Coded(coding) => Ok(Some(coding)),
        coding::Form::Other => Err(format!(
            "bad gateway: the upstream document is in a coding the cache does not decode ({})",
            value.unwrap_or_default()
        )),
    }
}

/// Why a document could not be rewritten.
enum Failed {
    /// It could not be read whole.
    Read(Unread),
    /// The protocol refused it.
    Rewrite(cachedaddy_api::Error),
    /// The work on it panicked.
    Panicked(JoinError),
}

impl From<Unread> for Failed {
    fn from(unread: Unread) -> Self {
        Self::Read(unread)
    }
}

impl Failed {
    /// The status and message its waiters get; `decoding` if the document was being decoded.
    fn answer(self, decoding: bool) -> (StatusCode, String) {
        match self {
            Self::Read(Unread::Body(error)) if decoding => (
                StatusCode::BAD_GATEWAY,
                format!("bad gateway: decoding the upstream document: {error}"),
            ),
            Self::Read(Unread::Body(error)) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("internal server error: reading the spool: {error}"),
            ),
            Self::Read(Unread::TooLarge(read)) => (
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "service unavailable: a document of more than {read} bytes is too large to rewrite within the memory cap"
                ),
            ),
            Self::Rewrite(error) => (
                StatusCode::BAD_GATEWAY,
                format!("bad gateway: the upstream document cannot be rewritten: {error}"),
            ),
            Self::Panicked(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("internal server error: the rewrite failed: {error}"),
            ),
        }
    }
}
