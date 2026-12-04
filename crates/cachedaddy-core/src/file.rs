//! Reading local files (a blob store's objects, the spool) by offset, in large steps, without a
//! trip to the blocking pool when the bytes are already in the page cache.
//!
//! A read first asks the kernel for the bytes with `RWF_NOWAIT` (`preadv2`, Linux 4.14 and
//! later), which copies what the page cache holds and never waits for the disk. Only when that
//! gives nothing (the bytes are not cached, or the file system does not support it) does the
//! read go to the blocking pool. A warm object so costs one system call per step on the
//! request's own thread, rather than a hand-off to a pool thread and back for each one, which
//! was a fifth of a busy server's time when hits were read 64 KiB at a time through the pool.

use std::fs::File;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bytes::{Bytes, BytesMut};
use cachedaddy_api::Stream;

/// The size of each read: one of the two chunks a connection's memory allows for its response
/// body ([`crate::fetch::connection_memory`]). Read on the request's own thread, a step costs a
/// system call and no hand-off, so larger ones gained nothing: on the test VMs 256 KiB steps
/// served TLS at the same rate per CPU-second as 64 KiB ones (AES-GCM, ChaCha20-Poly1305 and
/// HTTP/2, 32 streams each).
pub(crate) const STEP: u64 = 64 * 1024;

/// Reads up to `len` bytes of `file` at `offset`: at once if the page cache holds some of them,
/// else on the blocking pool. Fewer than `len` bytes, but at least one, when only that many were
/// cached or the file ends sooner: a read without waiting cannot tell the two apart, so the
/// caller reads on from where it stopped, and the read that starts at the end fails.
///
/// # Errors
///
/// The read's error; [`io::ErrorKind::UnexpectedEof`] if the file ends at `offset`, or, read on
/// the blocking pool, before `offset + len`.
pub(crate) async fn read_at(file: &Arc<File>, offset: u64, len: usize) -> io::Result<Bytes> {
    let mut buffer = BytesMut::zeroed(len);
    if len == 0 {
        return Ok(buffer.freeze());
    }
    if let Some(read) = cached(file, &mut buffer, offset) {
        buffer.truncate(read);
        return Ok(buffer.freeze());
    }
    let file = Arc::clone(file);
    tokio::task::spawn_blocking(move || {
        let mut filled = 0;
        while filled < len {
            let read = read_once(&file, &mut buffer[filled..], offset + filled as u64)?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the file is shorter than expected",
                ));
            }
            filled += read;
        }
        Ok(buffer.freeze())
    })
    .await
    .map_err(io::Error::other)?
}

/// What the page cache holds of `buffer.len()` bytes at `offset`, read without waiting for the
/// disk: the count, or `None` when nothing could be read that way.
#[cfg(target_os = "linux")]
pub(crate) fn cached(file: &File, buffer: &mut [u8], offset: u64) -> Option<usize> {
    use rustix::io::{IoSliceMut, ReadWriteFlags, preadv2};
    match preadv2(
        file,
        &mut [IoSliceMut::new(buffer)],
        offset,
        ReadWriteFlags::NOWAIT,
    ) {
        Ok(0) | Err(_) => None,
        Ok(read) => Some(read),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn cached(_: &File, _: &mut [u8], _: u64) -> Option<usize> {
    None
}

fn read_once(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    loop {
        match std::os::unix::fs::FileExt::read_at(file, buffer, offset) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            read => return read,
        }
    }
}

type Reading = Pin<Box<dyn Future<Output = io::Result<Bytes>> + Send>>;

/// `len` bytes of a file from `offset`, as a stream of steps of at most [`STEP`] bytes, one
/// read at a time.
pub(crate) struct FileStream {
    file: Arc<File>,
    offset: u64,
    end: u64,
    reading: Option<Reading>,
}

impl FileStream {
    pub(crate) fn new(file: Arc<File>, offset: u64, len: u64) -> Self {
        Self {
            file,
            offset,
            end: offset.saturating_add(len),
            reading: None,
        }
    }

    /// The file, and the span left to send: `(offset, len)`. `None` once a read has started,
    /// since its bytes would be sent twice.
    pub(crate) fn remaining(&self) -> Option<(&Arc<File>, u64, u64)> {
        self.reading
            .is_none()
            .then_some((&self.file, self.offset, self.end - self.offset))
    }

    /// Bytes left to send.
    pub(crate) fn len(&self) -> u64 {
        self.end - self.offset
    }
}

impl Stream for FileStream {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if this.offset >= this.end {
            return Poll::Ready(None);
        }
        let reading = this.reading.get_or_insert_with(|| {
            let file = Arc::clone(&this.file);
            let offset = this.offset;
            let len = usize::try_from((this.end - offset).min(STEP)).unwrap_or(0);
            Box::pin(async move { read_at(&file, offset, len).await })
        });
        let read = ready!(reading.as_mut().poll(cx));
        this.reading = None;
        Poll::Ready(Some(read.inspect(|chunk| {
            this.offset += chunk.len() as u64;
        })))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let steps = usize::try_from(self.len().div_ceil(STEP)).unwrap_or(usize::MAX);
        (0, Some(steps))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::sync::Arc;

    use super::{FileStream, STEP, read_at};
    use crate::fetch::stream::next;

    fn file_of(len: usize) -> (Arc<std::fs::File>, Vec<u8>) {
        let body: Vec<u8> = (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&body).unwrap();
        (Arc::new(file), body)
    }

    #[tokio::test]
    async fn a_stream_reads_its_span_in_steps() {
        let len = usize::try_from(STEP).unwrap() * 2 + 1000;
        let (file, body) = file_of(len);
        let mut stream = FileStream::new(file, 7, len as u64 - 10);
        let mut read = Vec::new();
        let mut steps = 0;
        while let Some(chunk) = next(&mut stream).await {
            let chunk = chunk.unwrap();
            assert!(chunk.len() as u64 <= STEP);
            read.extend_from_slice(&chunk);
            steps += 1;
        }
        assert_eq!(read, body[7..len - 3]);
        assert!(steps >= 3, "{steps} steps");
    }

    #[tokio::test]
    async fn a_read_past_the_end_fails() {
        let (file, _) = file_of(100);
        // Short of the end: an error, or (read without waiting, where the file system can) the
        // bytes there are; never more, never none.
        match read_at(&file, 50, 100).await {
            Ok(chunk) => assert!(!chunk.is_empty() && chunk.len() <= 50, "{}", chunk.len()),
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof),
        }
        // At the end: always an error.
        let error = read_at(&file, 100, 10).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        let mut stream = FileStream::new(file, 90, 20);
        let mut got = 0;
        let failed = loop {
            match next(&mut stream).await {
                Some(Ok(chunk)) => got += chunk.len(),
                Some(Err(_)) => break true,
                None => break false,
            }
        };
        assert!(
            failed,
            "a file shorter than its span is an error, not a short body"
        );
        assert!(got <= 10);
    }
}
