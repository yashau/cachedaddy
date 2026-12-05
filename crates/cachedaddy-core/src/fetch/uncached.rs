//! Misses served uncached for want of room (the docs, *Sizing the disk*, *Never full*): while
//! admission is closed, or when a fill's spool is refused its room, a miss goes to its client
//! straight from upstream, stored nowhere, rather than failing. It is checked on the way as a
//! stored body would be: against the plan's digest, the request's and the answer's checksums,
//! and the checksum documents the protocol names, read beside it as a fill reads them. Each
//! chunk is held back until the next arrives and the last until every check has passed, so a
//! body that does not match ends in an error and its client never takes it for whole.
//!
//! A miss the cache must change (a rewritten document) is not served this way: its fetch keeps
//! it in memory instead of spooling it, and serves the rewritten document from there when it
//! cannot be stored ([`super::rewritten`]).

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use cachedaddy_api::{ByteStream, Checksum, EntryKey, Headers, Plan, Request, Stream};
use http::HeaderMap;
use tokio::task::JoinHandle;
use tracing::{error, warn};

use super::checksums::Wanted;
use super::{Counted, Hashes, Inner, Lookup, attributes};
use crate::handler::Response;
use crate::route::Route;

/// Whether a miss for `plan` may be served uncached: served as upstream sends it.
pub(super) fn passable(plan: &Plan) -> bool {
    !plan.rewrite
}

/// What an uncached body is checked against.
pub(crate) struct Checks {
    /// The digests known before upstream answers: the request's and the plan's.
    expected: Vec<Checksum>,
    /// The digests its checksum documents name, being read.
    later: Option<JoinHandle<Vec<Checksum>>>,
}

impl Checks {
    /// With the checksums upstream's answer names in its `headers`.
    pub(super) fn with_answer(mut self, route: &Route, plan: &Plan, headers: &HeaderMap) -> Self {
        let mut fields = Headers::new();
        for (name, value) in headers {
            if let Ok(value) = value.to_str() {
                fields.append(name.as_str(), value);
            }
        }
        for checksum in route.protocol.answer_checksums(plan, &fields) {
            if !self.expected.contains(&checksum) {
                self.expected.push(checksum);
            }
        }
        self
    }

    /// `body`, hashed as it passes; at its end, an error in place of its last chunk if it
    /// does not match. As it is when there is nothing to check it against.
    pub(super) fn verified(self, body: ByteStream) -> ByteStream {
        if self.expected.is_empty() && self.later.is_none() {
            return body;
        }
        ByteStream::new(Verified {
            hashes: Some(Hashes::new(&self.expected, self.later.is_some())),
            held: None,
            body,
            expected: self.expected,
            later: self.later,
            ended: false,
        })
    }
}

/// A body checked as it passes. Each chunk is held back until the next arrives, so the last
/// goes out only once the whole body is known to match: a client that was sent a length never
/// gets all of a wrong body.
struct Verified {
    body: ByteStream,
    hashes: Option<Hashes>,
    expected: Vec<Checksum>,
    later: Option<JoinHandle<Vec<Checksum>>>,
    held: Option<Bytes>,
    /// The body has ended: what is left is to wait for `later`, then check.
    ended: bool,
}

impl Stream for Verified {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        while !self.ended {
            match ready!(Pin::new(&mut self.body).poll_next(cx)) {
                Some(Err(error)) => return Poll::Ready(Some(Err(error))),
                Some(Ok(chunk)) => {
                    if let Some(hashes) = &mut self.hashes {
                        hashes.update(&chunk);
                    }
                    if let Some(previous) = self.held.replace(chunk) {
                        return Poll::Ready(Some(Ok(previous)));
                    }
                }
                None => self.ended = true,
            }
        }
        if let Some(later) = &mut self.later {
            let more = match ready!(Pin::new(later).poll(cx)) {
                Ok(more) => more,
                Err(error) => {
                    warn!(%error, "reading the checksum documents failed; an uncached body is not verified by them");
                    Vec::new()
                }
            };
            self.later = None;
            for checksum in more {
                if !self.expected.contains(&checksum) {
                    self.expected.push(checksum);
                }
            }
        }
        if let Some(hashes) = self.hashes.take() {
            let (_, wrong) = hashes.finish(&self.expected);
            if let Some(wrong) = wrong {
                self.held = None;
                error!(expected = ?wrong, "verification failed: an uncached body does not match; its client's body is aborted");
                return Poll::Ready(Some(Err(std::io::Error::other(
                    "verification failed: the body does not match its checksum",
                ))));
            }
        }
        Poll::Ready(self.held.take().map(Ok))
    }
}

impl Inner {
    /// While admission is closed, a miss for `plan` that may go uncached: counted as a miss,
    /// and served straight from upstream by the future this returns. `None` while admission is
    /// open, or for a miss that may not ([`passable`]).
    pub(super) fn while_closed<'a>(
        self: &'a Arc<Self>,
        route: &'a Arc<Route>,
        request: &'a Request,
        plan: &'a Plan,
        lookup: Lookup,
    ) -> Option<impl Future<Output = Response> + Send + 'a> {
        if !self.pins.reserved.closed() || !passable(plan) {
            return None;
        }
        self.count(route, lookup, Counted::Miss);
        Some(self.uncached(route, request, plan))
    }

    /// Serves a miss straight from upstream, storing nothing, for want of room; counted. Its
    /// checksum documents are read beside it, as a fill's are, when the request names no digest.
    ///
    /// Boxed, `Send` by its type: the checksum documents' reads go through
    /// [`Inner::cached`], which may come back here.
    pub(super) fn uncached<'a>(
        self: &'a Arc<Self>,
        route: &'a Arc<Route>,
        request: &'a Request,
        plan: &'a Plan,
    ) -> Pin<Box<dyn Future<Output = Response> + Send + 'a>> {
        Box::pin(self.uncached_work(route, request, plan))
    }

    /// [`Inner::uncached`]'s work.
    async fn uncached_work(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        plan: &Plan,
    ) -> Response {
        self.pins.reserved.passed_through();
        self.metrics
            .storage
            .passed_uncached
            .add(1, &attributes(route));
        let given = route.protocol.request_checksums(request, plan);
        let later = (given.is_empty()
            && !route.protocol.checksum_documents(request, plan).is_empty())
        .then(|| {
            let object = Wanted {
                route: Arc::clone(route),
                request: request.clone(),
                plan: plan.clone(),
                key: EntryKey {
                    cache: route.name.clone(),
                    key: plan.key.clone(),
                },
            };
            tokio::spawn(Arc::clone(self).document_checksums(object))
        });
        let mut expected: Vec<Checksum> = plan
            .expected_digest
            .map(Checksum::from)
            .into_iter()
            .collect();
        for checksum in given {
            if !expected.contains(&checksum) {
                expected.push(checksum);
            }
        }
        let checks = Checks { expected, later };
        Box::pin(self.pass_through(route, request, plan, Some(checks))).await
    }
}
