//! Moving a TLS connection into the kernel's TLS after its handshake (the docs, *Kernel TLS*).
//!
//! The kernel takes a connection's keys with the sequence number of the next record each way,
//! so nothing may be read from the socket that rustls has not decrypted when the keys move: a
//! record half read would be lost to both. During the handshake [`Records`] hands rustls whole
//! records only, reading the socket no further than the record it is on. When the handshake is
//! done, a record already begun (the client's first request, sent with its `Finished`) is read
//! to its end and given to rustls too, and whatever rustls decrypted comes back as plaintext the
//! connection replays before reading the socket. Then the keys go to the kernel
//! ([`Linger::kernel_tls`]) and the connection is served as a plain one: `h1`, `sendfile`, and
//! hyper for what `h1` hands over.

use std::io::{self, Read as _};
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf};

/// A TLS record's header: type, version, length.
const HEADER: usize = 5;

/// The longest record a peer may send: 2^14 bytes of plaintext and 256 of expansion (RFC 8446,
/// *Record Payload Protection*), and the header.
const MAX_RECORD: usize = HEADER + (1 << 14) + 256;

/// A stream read a TLS record at a time while `bounded`: a read returns bytes of a record only
/// once the whole record is in, and never reads the socket past it. Unbounded, it is the stream
/// (after any record bytes it holds).
pub(super) struct Records<T> {
    inner: T,
    bounded: bool,
    /// The record being read, its first `filled` bytes in, its first `given` handed on.
    record: Vec<u8>,
    filled: usize,
    given: usize,
}

impl<T> Records<T> {
    pub(super) fn new(inner: T, bounded: bool) -> Self {
        Self {
            inner,
            bounded,
            record: Vec::new(),
            filled: 0,
            given: 0,
        }
    }

    /// Reads on without bounds, after what it holds.
    pub(super) fn unbound(&mut self) {
        self.bounded = false;
    }

    /// The length of the record being read, as far as its header tells.
    fn want(&self) -> usize {
        if self.filled < HEADER {
            HEADER
        } else {
            HEADER + usize::from(u16::from_be_bytes([self.record[3], self.record[4]]))
        }
    }

    fn too_long() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "a TLS record longer than allowed",
        )
    }
}

impl<T: AsyncRead + Unpin> Records<T> {
    /// Reads the rest of a record begun and not yet handed on, and returns what of it was not:
    /// nothing if no record is begun. Then the stream itself, positioned at a record's start.
    pub(super) async fn finish(mut self) -> io::Result<(T, Vec<u8>)> {
        if self.filled == 0 {
            return Ok((self.inner, Vec::new()));
        }
        loop {
            let want = self.want();
            if want > MAX_RECORD {
                return Err(Self::too_long());
            }
            if self.filled >= want {
                break;
            }
            if self.record.len() < want {
                self.record.resize(want, 0);
            }
            let read = self.inner.read(&mut self.record[self.filled..want]).await?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.filled += read;
        }
        let rest = self.record[self.given..self.filled].to_vec();
        Ok((self.inner, rest))
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Records<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        loop {
            let complete = this.filled >= HEADER && this.filled == this.want();
            if this.given < this.filled && (complete || !this.bounded) {
                let n = buf.remaining().min(this.filled - this.given);
                buf.put_slice(&this.record[this.given..this.given + n]);
                this.given += n;
                if this.given == this.filled {
                    this.filled = 0;
                    this.given = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if !this.bounded {
                return Pin::new(&mut this.inner).poll_read(cx, buf);
            }
            let want = this.want();
            if want > MAX_RECORD {
                return Poll::Ready(Err(Self::too_long()));
            }
            if this.record.len() < want {
                this.record.resize(want, 0);
            }
            let mut part = ReadBuf::new(&mut this.record[this.filled..want]);
            ready!(Pin::new(&mut this.inner).poll_read(cx, &mut part))?;
            let read = part.filled().len();
            if read == 0 {
                return Poll::Ready(if this.filled == 0 {
                    Ok(())
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                });
            }
            this.filled += read;
        }
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Records<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// What rustls decrypted and holds, appended to `seen`.
pub(super) fn drain(
    connection: &mut rustls::ServerConnection,
    seen: &mut Vec<u8>,
) -> io::Result<()> {
    let mut chunk = [0u8; 4096];
    loop {
        match connection.reader().read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => seen.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) use linux::into_kernel;

#[cfg(target_os = "linux")]
mod linux {
    use std::io;
    use std::sync::Arc;

    use tokio::io::AsyncWriteExt as _;
    use tokio_rustls::server::TlsStream;

    use super::{Records, drain};
    use crate::linger::Linger;
    use crate::listener::{IdleIo, Ready};

    /// Moves `stream`, its handshake done and its output written, into the kernel, counted in
    /// `counts`; `alpn` says whether HTTP/2 was agreed, if anything was.
    pub(in crate::listener) async fn into_kernel(
        stream: TlsStream<Records<IdleIo<Linger>>>,
        counts: Arc<cachedaddy_tls::kernel::Counts>,
        alpn: Option<bool>,
    ) -> io::Result<Ready> {
        let (records, mut connection) = stream.into_inner();
        let (mut io, rest) = records.finish().await?;
        if !rest.is_empty() {
            connection.read_tls(&mut rest.as_slice())?;
            connection
                .process_new_packets()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        }
        let mut seen = Vec::new();
        drain(&mut connection, &mut seen)?;
        // Nothing should be waiting to go out; anything that is goes before the keys move.
        while connection.wants_write() {
            let mut out = Vec::new();
            connection.write_tls(&mut out)?;
            io.write_all(&out).await?;
        }
        if let Err(error) = io.inner.kernel_tls(connection, Arc::clone(&counts)) {
            counts.fell_back(cachedaddy_tls::kernel::Fallback::Failed);
            tracing::warn!(%error, "the kernel refused a TLS connection's keys; it is closed");
            return Err(error);
        }
        counts.moved();
        Ok(Ready::Kernel(io, seen, alpn))
    }
}

#[cfg(test)]
mod tests;
