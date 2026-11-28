//! Helpers the suites share, public so backends' own tests can use them too.

use std::io;
use std::pin::Pin;
use std::process::Command;
use std::task::{Context, Poll};

use bytes::Bytes;
use cachedaddy_api::{BoxStream, ByteStream, Digest, Result, Stream};
use sha2::{Digest as _, Sha256};
use tokio::sync::mpsc;

/// The SHA-256 of `data`.
#[must_use]
pub fn sha256(data: &[u8]) -> Digest {
    Digest::from_bytes(Sha256::digest(data).into())
}

/// `len` deterministic pseudo-random bytes; different seeds give different bytes.
#[must_use]
pub fn data(len: usize, seed: u64) -> Vec<u8> {
    // xorshift64*, seeded away from zero.
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_f491_4f6c_dd1d).to_be_bytes()[0]
        })
        .collect()
}

/// A body of the given chunks. It returns `Pending` once before each chunk, as a network body
/// does, so concurrent callers interleave.
pub fn body<I>(chunks: I) -> ByteStream
where
    I: IntoIterator<Item = Bytes>,
    I::IntoIter: Send + Unpin + 'static,
{
    ByteStream::new(Chunks {
        chunks: chunks.into_iter(),
        ready: false,
    })
}

/// `data` as a body of chunks of `chunk` bytes.
#[must_use]
pub fn body_of(data: &[u8], chunk: usize) -> ByteStream {
    let chunks: Vec<Bytes> = data.chunks(chunk).map(Bytes::copy_from_slice).collect();
    body(chunks)
}

struct Chunks<I> {
    chunks: I,
    ready: bool,
}

impl<I: Iterator<Item = Bytes> + Unpin> Stream for Chunks<I> {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if !self.ready {
            self.ready = true;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        self.ready = false;
        Poll::Ready(self.chunks.next().map(Ok))
    }
}

/// A body fed by hand through the returned sender, one chunk at a time: `send` returns once the
/// store has taken the previous chunk, so a test knows how far a put has read.
#[must_use]
pub fn channel_body() -> (mpsc::Sender<io::Result<Bytes>>, ByteStream) {
    let (sender, receiver) = mpsc::channel(1);
    (sender, ByteStream::new(Channel(receiver)))
}

struct Channel(mpsc::Receiver<io::Result<Bytes>>);

impl Stream for Channel {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

/// The next item of a stream.
pub async fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

/// Every byte of a body.
///
/// # Errors
///
/// The body's error.
pub async fn read_all(mut body: ByteStream) -> io::Result<Vec<u8>> {
    let mut all = Vec::new();
    while let Some(chunk) = next(&mut body).await {
        all.extend_from_slice(&chunk?);
    }
    Ok(all)
}

/// Every item of a listing.
///
/// # Errors
///
/// The first error item.
pub async fn collect<T>(mut stream: BoxStream<'_, Result<T>>) -> Result<Vec<T>> {
    let mut all = Vec::new();
    while let Some(item) = next(&mut stream).await {
        all.push(item?);
    }
    Ok(all)
}

/// Runs the ignored test `test` (a path from the crate root, as `module_path!()` gives it) alone
/// in a child process of this test binary, and fails if it fails. For a case that measures the
/// process, which other tests running beside it would disturb.
///
/// # Panics
///
/// If the child cannot start, or its test fails or does not run.
pub fn run_in_own_process(test: &str) {
    // `module_path!()` starts with the crate's name; test names do not.
    let name = test.split_once("::").map_or(test, |(_, rest)| rest);
    let exe = std::env::current_exe().expect("the test binary's path");
    let output = Command::new(exe)
        .args([
            name,
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .output()
        .expect("the test binary starts again");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{name} failed in its own process:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("1 passed"),
        "{name} did not run in its own process:\n{stdout}\n{stderr}"
    );
    print!("{stdout}");
}

/// The process's peak and current resident memory in bytes (`VmHWM`, `VmRSS`), where the
/// platform reports them (Linux).
#[must_use]
pub fn resident_memory() -> Option<(u64, u64)> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let field = |name: &str| {
        status.lines().find_map(|line| {
            let kib = line.strip_prefix(name)?.trim().strip_suffix("kB")?;
            kib.trim().parse::<u64>().ok().map(|kib| kib * 1024)
        })
    };
    Some((field("VmHWM:")?, field("VmRSS:")?))
}
