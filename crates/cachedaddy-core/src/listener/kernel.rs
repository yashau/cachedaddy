//! Moving a TLS connection into the kernel's TLS (the docs, *Kernel TLS*).
//!
//! An HTTP/1 connection the kernel could take stays in rustls, served by `h1` ([`Lazy`]), until
//! a response is worth sending from the page cache: small ones cost less through rustls than the
//! move does. Then its keys go to the kernel with the sequence number of the next record each
//! way, so nothing may be read from the socket that rustls has not decrypted when they move: a
//! record half read would be lost to both. [`Records`] tracks where each record the client sends
//! ends; when the keys move, a record begun is read to its end and given to rustls, and whatever
//! rustls decrypted and `h1` has not read joins `h1`'s buffer. Then the keys go to the kernel
//! ([`Linger::kernel_tls`]) and the connection is served as a plain one: `h1`, `sendfile`, and
//! hyper for what `h1` hands over.

use std::io::{self, Read as _};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf};
use tokio_rustls::server::TlsStream;

use super::IdleIo;
use crate::linger::Linger;

/// A TLS record's header: type, version, length.
const HEADER: usize = 5;

/// The longest record payload a peer may send: 2^14 bytes of plaintext and 256 of expansion
/// (RFC 8446, *Record Payload Protection*).
const MAX_PAYLOAD: usize = (1 << 14) + 256;

/// A stream whose reads note where each TLS record ends, so that a record begun can be read to
/// its end ([`Records::finish`]) before the keys move.
pub(super) struct Records<T> {
    inner: T,
    /// The current record's header bytes read so far, while it is incomplete.
    header: [u8; HEADER],
    in_header: usize,
    /// Bytes of the current record's payload still to come.
    payload_left: usize,
}

impl<T> Records<T> {
    pub(super) fn new(inner: T) -> Self {
        Self {
            inner,
            header: [0; HEADER],
            in_header: 0,
            payload_left: 0,
        }
    }

    /// Notes `bytes`, read after those before.
    fn track(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if self.payload_left > 0 {
                let n = self.payload_left.min(bytes.len());
                self.payload_left -= n;
                bytes = &bytes[n..];
                continue;
            }
            let n = (HEADER - self.in_header).min(bytes.len());
            self.header[self.in_header..self.in_header + n].copy_from_slice(&bytes[..n]);
            self.in_header += n;
            bytes = &bytes[n..];
            if self.in_header == HEADER {
                self.in_header = 0;
                self.payload_left =
                    usize::from(u16::from_be_bytes([self.header[3], self.header[4]]));
                if self.payload_left > MAX_PAYLOAD {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "a TLS record longer than allowed",
                    ));
                }
            }
        }
        Ok(())
    }

    /// How many more bytes end the record begun: none at a record's start.
    fn to_end(&self) -> usize {
        if self.in_header > 0 {
            HEADER - self.in_header
        } else {
            self.payload_left
        }
    }
}

impl<T: AsyncRead + Unpin> Records<T> {
    /// Reads the rest of a record begun: those bytes (none at a record's start), and the stream
    /// itself, at a record's start.
    pub(super) async fn finish(mut self) -> io::Result<(T, Vec<u8>)> {
        let mut rest = Vec::new();
        loop {
            let want = self.to_end();
            if want == 0 {
                return Ok((self.inner, rest));
            }
            let start = rest.len();
            rest.resize(start + want, 0);
            let read = self.inner.read(&mut rest[start..]).await?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            rest.truncate(start + read);
            self.track(&rest[start..])?;
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Records<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        Poll::Ready(this.track(&buf.filled()[before..]))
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
fn drain(connection: &mut rustls::ServerConnection, seen: &mut Vec<u8>) -> io::Result<()> {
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

/// An HTTP/1 TLS connection the kernel can take: in rustls until [`Lazy::move_to_kernel`],
/// then in the kernel.
pub(super) enum Lazy {
    Tls(Box<UserSpace>),
    Kernel(IdleIo<Linger>),
    /// While its keys move, or after they failed to: it serves nothing.
    Moving,
}

/// A connection in rustls, and its listener's kernel TLS counts.
pub(super) struct UserSpace {
    stream: TlsStream<Records<IdleIo<Linger>>>,
    counts: Arc<cachedaddy_tls::kernel::Counts>,
}

impl Lazy {
    pub(super) fn new(
        stream: TlsStream<Records<IdleIo<Linger>>>,
        counts: Arc<cachedaddy_tls::kernel::Counts>,
    ) -> Self {
        Self::Tls(Box::new(UserSpace { stream, counts }))
    }

    /// Whether rustls still encrypts it.
    pub(super) fn in_user_space(&self) -> bool {
        matches!(self, Self::Tls(_))
    }

    /// Its listener's counts while rustls encrypts it.
    pub(super) fn counts(&self) -> Option<&Arc<cachedaddy_tls::kernel::Counts>> {
        match self {
            Self::Tls(user) => Some(&user.counts),
            _ => None,
        }
    }

    /// The connection, once the kernel encrypts it.
    pub(super) fn into_kernel_stream(self) -> Option<IdleIo<Linger>> {
        match self {
            Self::Kernel(io) => Some(io),
            _ => None,
        }
    }

    /// Moves the connection's records into the kernel, its output written first, and appends
    /// to `buffer` what rustls decrypted that was not read. Nothing if the kernel has them.
    ///
    /// # Errors
    ///
    /// The socket's, rustls's or the kernel's: the connection is to be closed.
    pub(super) async fn move_to_kernel(&mut self, buffer: &mut Vec<u8>) -> io::Result<()> {
        let Self::Tls(user) = std::mem::replace(self, Self::Moving) else {
            return Ok(());
        };
        let UserSpace { mut stream, counts } = *user;
        tokio::io::AsyncWriteExt::flush(&mut stream).await?;
        let (records, mut connection) = stream.into_inner();
        let (mut io, rest) = records.finish().await?;
        if !rest.is_empty() {
            connection.read_tls(&mut rest.as_slice())?;
            connection
                .process_new_packets()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        }
        drain(&mut connection, buffer)?;
        // Nothing should be waiting to go out; anything that is goes before the keys move.
        while connection.wants_write() {
            let mut out = Vec::new();
            connection.write_tls(&mut out)?;
            tokio::io::AsyncWriteExt::write_all(&mut io, &out).await?;
        }
        install(&mut io, connection, &counts)?;
        counts.moved();
        *self = Self::Kernel(io);
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn install(
    io: &mut IdleIo<Linger>,
    connection: rustls::ServerConnection,
    counts: &Arc<cachedaddy_tls::kernel::Counts>,
) -> io::Result<()> {
    io.inner
        .kernel_tls(connection, Arc::clone(counts))
        .inspect_err(|error| {
            counts.fell_back(cachedaddy_tls::kernel::Fallback::Failed);
            tracing::warn!(%error, "the kernel refused a TLS connection's keys; it is closed");
        })
}

#[cfg(not(target_os = "linux"))]
fn install(
    _: &mut IdleIo<Linger>,
    _: rustls::ServerConnection,
    _: &Arc<cachedaddy_tls::kernel::Counts>,
) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn moving() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "the connection's keys are moving",
    )
}

impl AsyncRead for Lazy {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tls(user) => Pin::new(&mut user.stream).poll_read(cx, buf),
            Self::Kernel(io) => Pin::new(io).poll_read(cx, buf),
            Self::Moving => Poll::Ready(Err(moving())),
        }
    }
}

impl AsyncWrite for Lazy {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tls(user) => Pin::new(&mut user.stream).poll_write(cx, buf),
            Self::Kernel(io) => Pin::new(io).poll_write(cx, buf),
            Self::Moving => Poll::Ready(Err(moving())),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tls(user) => Pin::new(&mut user.stream).poll_write_vectored(cx, bufs),
            Self::Kernel(io) => Pin::new(io).poll_write_vectored(cx, bufs),
            Self::Moving => Poll::Ready(Err(moving())),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Tls(user) => user.stream.is_write_vectored(),
            Self::Kernel(io) => io.is_write_vectored(),
            Self::Moving => false,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tls(user) => Pin::new(&mut user.stream).poll_flush(cx),
            Self::Kernel(io) => Pin::new(io).poll_flush(cx),
            Self::Moving => Poll::Ready(Err(moving())),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tls(user) => Pin::new(&mut user.stream).poll_shutdown(cx),
            Self::Kernel(io) => Pin::new(io).poll_shutdown(cx),
            Self::Moving => Poll::Ready(Ok(())),
        }
    }
}

#[cfg(test)]
mod tests;
