//! One in-flight fetch and the clients waiting on it (R25).
//!
//! The fetch publishes its progress on a watch channel: first its outcome's kind, then, for a
//! body, the spool and how many bytes have landed in it, then whether the body was verified.
//! Every waiter, the first or a late joiner, reads the spool from byte 0 up to that watermark.
//! A waiter never sends the last byte of what it serves until the body is verified, so a body
//! that fails verification reaches every client as an aborted stream, never as a complete one.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{ByteStream, Checksum, Entry};
use http::{HeaderMap, StatusCode};
use tokio::sync::watch;

use super::spool::{Slot, Spool};
use super::stream::unfold;

/// What a fetch has got to.
#[derive(Debug, Clone)]
pub(crate) enum State {
    /// Waiting for upstream's answer.
    Pending,
    /// A body arriving in a spool.
    Streaming(Streaming),
    /// Done without a body to stream: serve the entry, the stale copy or the status.
    Settled(Settled),
}

/// A body arriving.
#[derive(Debug, Clone)]
pub(crate) struct Streaming {
    pub(crate) head: Arc<Head>,
    pub(crate) spool: Spool,
    /// Bytes written to the spool so far.
    pub(crate) written: u64,
    pub(crate) end: End,
}

/// Whether a streamed body has ended.
#[derive(Debug, Clone)]
pub(crate) enum End {
    /// Still arriving.
    Open,
    /// Complete and verified: its last bytes may go out.
    Verified,
    /// It failed or did not verify; every reader aborts.
    Failed(Arc<str>),
}

/// The response head of a streamed body.
#[derive(Debug)]
pub(crate) struct Head {
    /// Fields to serve with it.
    pub(crate) headers: HeaderMap,
    /// Its length, if upstream said.
    pub(crate) length: Option<u64>,
    /// Whether it is a compressible document, served in a coding the client accepts.
    pub(crate) coded: bool,
    /// The fields of upstream's answer another replica streaming this body needs: those an
    /// entry stores and the validators, never the others.
    pub(crate) forward: HeaderMap,
    /// The digests the body is verified against, which that replica verifies it against too.
    pub(crate) checksums: Vec<Checksum>,
}

/// A fetch's outcome other than a streamed body.
#[derive(Debug, Clone)]
pub(crate) enum Settled {
    /// Serve this entry from the blob store: renewed by a 304 (`revalidated`) or committed
    /// before it was served (a rewritten document). `stored` is false for a renewal the
    /// metadata store did not record.
    Entry {
        entry: Entry,
        result: &'static str,
        stored: bool,
    },
    /// Upstream failed; serve this stale copy, marked so (R19).
    Stale(Entry),
    /// Answer with this status and message: a remembered 404 or 410, or a failure.
    Status(StatusCode, Arc<str>),
    /// Answer with this status and upstream's own body: a 404, a 410 or another 4xx it
    /// explained.
    Missing(StatusCode, Arc<super::memory::Missing>),
    /// Every upstream is held until this time ([`super::hold`]) and no stale copy could be
    /// served: answer 503 with a `Retry-After` of what is left, and this message.
    Held(SystemTime, Arc<str>),
    /// No room on the disk to spool the body: each client fetches it from upstream itself,
    /// uncached ([`super::uncached`]).
    PassThrough,
    /// A rewritten document there was no room to store: served from memory, uncached.
    Document(Arc<super::rewritten::Unstored>),
}

/// One fetch.
#[derive(Debug)]
pub(crate) struct Flight {
    pub(crate) state: watch::Sender<State>,
    /// How long upstream took to answer, once it has.
    pub(crate) upstream: OnceLock<Duration>,
    /// When the stale entry the fetch revalidates was fetched, if it revalidates one.
    pub(crate) stale_fetched_at: OnceLock<SystemTime>,
    /// The status of the last answer upstream (or the replica fetching it) gave, 0 for none
    /// yet: a response's `fwd-status` ([`Flight::answered`]).
    answered: AtomicU16,
    /// Its body is streamed from the replica fetching it, not from upstream: its clients'
    /// requests were collapsed into that replica's fetch.
    pub(crate) relayed: AtomicBool,
    /// The fetch's task, so a shutdown past its grace period can stop it.
    pub(crate) task: OnceLock<tokio::task::AbortHandle>,
    /// Its number among the fetches started (`fetch/flying.rs`), set as it joins the map.
    pub(crate) number: AtomicU64,
}

impl Flight {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: watch::Sender::new(State::Pending),
            upstream: OnceLock::new(),
            stale_fetched_at: OnceLock::new(),
            answered: AtomicU16::new(0),
            relayed: AtomicBool::new(false),
            task: OnceLock::new(),
            number: AtomicU64::new(0),
        })
    }

    /// Records that the next hop answered with `status`; the last answer is the one served.
    pub(crate) fn answer(&self, status: StatusCode) {
        self.answered.store(status.as_u16(), Ordering::Relaxed);
    }

    /// The status of the last answer the next hop gave, if it gave one.
    pub(crate) fn answered(&self) -> Option<StatusCode> {
        StatusCode::from_u16(self.answered.load(Ordering::Relaxed)).ok()
    }

    /// Settles the fetch.
    pub(crate) fn settle(&self, settled: Settled) {
        self.state.send_replace(State::Settled(settled));
    }

    /// Records `len` more bytes in the spool.
    pub(crate) fn wrote(&self, len: u64) {
        self.state.send_modify(|state| {
            if let State::Streaming(streaming) = state {
                streaming.written += len;
            }
        });
    }

    /// Ends a streamed body.
    pub(crate) fn end(&self, end: End) {
        self.state.send_modify(|state| {
            if let State::Streaming(streaming) = state {
                streaming.end = end;
            }
        });
    }

    /// Waits until the fetch is no longer pending, and returns its state then.
    pub(crate) async fn started(&self) -> State {
        let mut receiver = self.state.subscribe();
        loop {
            let state = receiver.borrow_and_update().clone();
            if !matches!(state, State::Pending) {
                return state;
            }
            // The sender lives in this flight, so it cannot be dropped while it is borrowed.
            if receiver.changed().await.is_err() {
                return receiver.borrow().clone();
            }
        }
    }

    /// Waits until a streamed body has ended: its length once verified, or why it failed.
    pub(crate) async fn finished(&self) -> Result<u64, Arc<str>> {
        let mut receiver = self.state.subscribe();
        loop {
            match &*receiver.borrow_and_update() {
                State::Streaming(Streaming {
                    end: End::Verified,
                    written,
                    ..
                }) => return Ok(*written),
                State::Streaming(Streaming {
                    end: End::Failed(reason),
                    ..
                }) => return Err(Arc::clone(reason)),
                State::Settled(_) => return Err("the fetch settled without a body".into()),
                _ => {}
            }
            if receiver.changed().await.is_err() {
                return Err("the fetch stopped".into());
            }
        }
    }

    /// A reader of the spool, in its place `slot` ([`Spool::join`]), from `start` up to `stop`
    /// (exclusive; `None` for the whole body), following the watermark.
    pub(crate) fn reader(&self, slot: Slot, start: u64, stop: Option<u64>) -> ByteStream {
        let reader = Reader {
            receiver: self.state.subscribe(),
            slot,
            offset: start,
            stop,
            done: false,
        };
        unfold(reader, step)
    }
}

/// Fails a fetch that ends without settling (its task panicked or was cut at shutdown), so no
/// waiter waits forever.
#[derive(Debug)]
pub(crate) struct Guard(pub(crate) Arc<Flight>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.state.send_modify(|state| match state {
            State::Pending => {
                *state = State::Settled(Settled::Status(
                    StatusCode::BAD_GATEWAY,
                    "the fetch stopped before upstream answered".into(),
                ));
            }
            State::Streaming(streaming) if matches!(streaming.end, End::Open) => {
                streaming.end = End::Failed("the fetch stopped".into());
            }
            _ => {}
        });
    }
}

struct Reader {
    receiver: watch::Receiver<State>,
    slot: Slot,
    offset: u64,
    stop: Option<u64>,
    done: bool,
}

/// What a reader may read now: up to `limit`, and whether reaching it ends the body.
enum Next {
    Read { limit: u64 },
    End,
    Wait,
    Fail(Arc<str>),
}

fn next(reader: &Reader, state: &State) -> Next {
    let State::Streaming(streaming) = state else {
        return Next::Fail("the fetch settled without a body".into());
    };
    let serve_to = reader.stop.or(streaming.head.length);
    match &streaming.end {
        End::Failed(reason) => Next::Fail(Arc::clone(reason)),
        End::Verified => {
            let limit = serve_to.map_or(streaming.written, |to| to.min(streaming.written));
            if reader.offset < limit {
                Next::Read { limit }
            } else {
                Next::End
            }
        }
        End::Open => {
            // The last byte waits for verification.
            let limit = serve_to.map_or(streaming.written, |to| {
                streaming.written.min(to.saturating_sub(1))
            });
            if reader.offset < limit {
                Next::Read { limit }
            } else {
                Next::Wait
            }
        }
    }
}

async fn step(mut reader: Reader) -> Option<(io::Result<Bytes>, Reader)> {
    if reader.done {
        return None;
    }
    loop {
        let state = reader.receiver.borrow_and_update().clone();
        let decided = next(&reader, &state);
        match decided {
            Next::Read { limit } => {
                let read = reader
                    .slot
                    .read_at(reader.offset, limit - reader.offset)
                    .await;
                match &read {
                    Ok(chunk) => reader.offset += chunk.len() as u64,
                    Err(_) => reader.done = true,
                }
                return Some((read, reader));
            }
            Next::End => return None,
            Next::Fail(reason) => {
                reader.done = true;
                return Some((Err(io::Error::other(reason.to_string())), reader));
            }
            Next::Wait => {
                if reader.receiver.changed().await.is_err() {
                    // The fetch is gone: whatever it last said stands.
                    let state = reader.receiver.borrow().clone();
                    let last = next(&reader, &state);
                    if !matches!(last, Next::Read { .. } | Next::End) {
                        reader.done = true;
                        return Some((Err(io::Error::other("the fetch stopped")), reader));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use bytes::Bytes;
    use http::HeaderMap;

    use super::{End, Flight, Head, State, Streaming};
    use crate::fetch::spool::Spool;
    use crate::fetch::stream::next;

    /// A flight streaming ten bytes, all written, not yet verified.
    async fn streaming(dir: &std::path::Path, length: Option<u64>) -> (Arc<Flight>, Spool) {
        let spool = Spool::create(dir).unwrap();
        spool
            .write_at(0, Bytes::from_static(b"0123456789"))
            .await
            .unwrap();
        let flight = Flight::new();
        flight.state.send_replace(State::Streaming(Streaming {
            head: Arc::new(Head {
                headers: HeaderMap::new(),
                length,
                coded: false,
                forward: HeaderMap::new(),
                checksums: Vec::new(),
            }),
            spool: spool.clone(),
            written: 0,
            end: End::Open,
        }));
        flight.wrote(10);
        (flight, spool)
    }

    async fn stalls(reader: &mut cachedaddy_api::ByteStream) -> bool {
        tokio::time::timeout(Duration::from_millis(50), next(reader))
            .await
            .is_err()
    }

    #[tokio::test]
    async fn the_last_byte_waits_for_verification() {
        let dir = tempfile::tempdir().unwrap();
        let (flight, spool) = streaming(dir.path(), Some(10)).await;
        let mut reader = flight.reader(spool.join().unwrap(), 0, None);
        let first = next(&mut reader).await.unwrap().unwrap();
        assert_eq!(&first[..], b"012345678", "all but the last byte");
        assert!(stalls(&mut reader).await, "the last byte waits");
        flight.end(End::Verified);
        assert_eq!(&next(&mut reader).await.unwrap().unwrap()[..], b"9");
        assert!(next(&mut reader).await.is_none());

        let (flight, spool) = streaming(dir.path(), Some(10)).await;
        let mut reader = flight.reader(spool.join().unwrap(), 0, None);
        next(&mut reader).await.unwrap().unwrap();
        flight.end(End::Failed("no".into()));
        assert!(next(&mut reader).await.unwrap().is_err(), "aborted");
    }

    #[tokio::test]
    async fn without_a_length_the_end_waits_for_verification() {
        let dir = tempfile::tempdir().unwrap();
        let (flight, spool) = streaming(dir.path(), None).await;
        let mut reader = flight.reader(spool.join().unwrap(), 0, None);
        assert_eq!(
            &next(&mut reader).await.unwrap().unwrap()[..],
            b"0123456789"
        );
        assert!(stalls(&mut reader).await, "no end yet");
        flight.end(End::Failed("no".into()));
        assert!(
            next(&mut reader).await.unwrap().is_err(),
            "aborted, not ended"
        );
    }

    #[tokio::test]
    async fn a_range_ends_at_its_stop_once_verified() {
        let dir = tempfile::tempdir().unwrap();
        let (flight, spool) = streaming(dir.path(), Some(10)).await;
        let mut reader = flight.reader(spool.join().unwrap(), 2, Some(5));
        assert_eq!(&next(&mut reader).await.unwrap().unwrap()[..], b"23");
        assert!(stalls(&mut reader).await);
        flight.end(End::Verified);
        assert_eq!(&next(&mut reader).await.unwrap().unwrap()[..], b"4");
        assert!(next(&mut reader).await.is_none());
    }
}
