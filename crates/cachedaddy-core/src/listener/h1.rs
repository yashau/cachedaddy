//! Plain HTTP/1 connections, served without hyper for the requests that need nothing of it.
//!
//! Most of what a cache serves is a `GET` without a body, answered from a file. hyper writes every
//! response body through memory: a hit was read from the file into a buffer, then copied into the
//! socket, which on the test VMs held a plain connection to a twelfth of what `sendfile` does
//! (nginx). So a plain HTTP/1 connection is served here: each request head is parsed with
//! `httparse` (hyper's own parser), and a `GET` or `HEAD` without a body goes to the service as
//! hyper would hand it over; its response is written here, a file's span with `sendfile`, straight
//! from the page cache to the socket. The first request that is anything else (another method, a
//! body, `Expect`, `Upgrade`, a head this parser refuses or that is too large) hands the
//! connection to hyper for the rest of its life, with every byte read so far replayed first, so
//! hyper answers it exactly as it would have from the start, its errors included. A TLS
//! connection comes here once the kernel encrypts its records (the docs, *Kernel TLS*); one
//! rustls encrypts, and HTTP/2, always go to hyper.
//!
//! What the response says follows hyper's rules: `HTTP/1.0` to an HTTP/1.0 request; the body's
//! length as `Content-Length` when it is known, else chunked to HTTP/1.1 and delimited by the
//! close to HTTP/1.0; no body for `HEAD`, 204 and 304; a `date` field when the response has
//! none; keep-alive unless either side says `close`, the client is HTTP/1.0 without
//! `keep-alive`, the length cannot be told, or the listener drains, and `connection: close` when
//! it ends. A body that fails after its head aborts the connection without its last chunk, as
//! hyper does, so a client never takes it for whole.

use std::cell::Cell;
use std::fs::File;
use std::future::{Future, poll_fn};
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::SystemTime;

use bytes::{Buf as _, Bytes};
use http::header::{self, HeaderName, HeaderValue};
use http::{Method, StatusCode, Version};
use http_body::Body as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::time::{Instant, Sleep};

use super::kernel::Lazy;
use super::{Conn, IdleIo, Phase, Service, Watch as PhaseWatch};
use crate::body::{Body, RequestBody};
use crate::linger::Linger;

/// The most fields a request head may have; more, and hyper answers it (431).
const MAX_HEADERS: usize = 100;

/// How much of a file is sent per check that its pages are cached; see [`send_file`].
const WINDOW: u64 = 2 * 1024 * 1024;

/// A body smaller than this goes out in the same write as its head; a file's span this small
/// too, read without waiting when the page cache holds all of it.
const SMALL: usize = 16 * 1024;

/// A file response at least this long moves a connection rustls encrypts into the kernel
/// first, to go out with `sendfile` (the docs, *Kernel TLS*). 1 MiB measured the same.
const KERNEL_FROM: u64 = 64 << 10;

/// How a connection served here ended.
pub(super) enum Ended {
    /// It is closed, or to be dropped.
    Closed,
    /// hyper serves the rest: these bytes, read but not served, come first.
    HandOff(Vec<u8>),
    /// Its records moved into the kernel to send this response, its head not yet written;
    /// these bytes were read and not served.
    Moved(Vec<u8>, Box<Pending>),
}

/// A file response whose head is not yet written.
pub(super) struct Pending {
    head: Vec<u8>,
    body: Body,
    len: u64,
    keep_alive: bool,
}

/// A connection `h1` serves: plain, or TLS the kernel encrypts ([`IdleIo`]), or TLS in rustls
/// until a response is worth the move into the kernel ([`Lazy`]).
pub(super) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {
    /// Whether rustls encrypts it: a file goes after
    /// [`move_to_kernel`](Self::move_to_kernel).
    fn in_user_space(&self) -> bool;

    /// [`Linger::spent`].
    fn spent(&mut self) -> bool;

    /// [`Linger::key_updated`].
    fn key_updated(&self) -> bool;

    /// [`Linger::poll_send_file`].
    #[cfg(target_os = "linux")]
    fn poll_send_file(
        &mut self,
        cx: &mut Context<'_>,
        file: &File,
        offset: &mut u64,
        count: usize,
    ) -> Poll<io::Result<usize>>;

    /// [`Lazy::move_to_kernel`]; nothing for a connection not in user space.
    fn move_to_kernel<'a>(
        &'a mut self,
        buffer: &'a mut Vec<u8>,
    ) -> impl Future<Output = io::Result<()>> + Send + 'a;
}

impl Stream for IdleIo<Linger> {
    fn in_user_space(&self) -> bool {
        false
    }

    fn spent(&mut self) -> bool {
        self.inner.spent()
    }

    fn key_updated(&self) -> bool {
        self.inner.key_updated()
    }

    #[cfg(target_os = "linux")]
    fn poll_send_file(
        &mut self,
        cx: &mut Context<'_>,
        file: &File,
        offset: &mut u64,
        count: usize,
    ) -> Poll<io::Result<usize>> {
        IdleIo::poll_send_file(self, cx, file, offset, count)
    }

    fn move_to_kernel<'a>(
        &'a mut self,
        _: &'a mut Vec<u8>,
    ) -> impl Future<Output = io::Result<()>> + Send + 'a {
        std::future::ready(Ok(()))
    }
}

impl Stream for Lazy {
    fn in_user_space(&self) -> bool {
        Self::in_user_space(self)
    }

    fn spent(&mut self) -> bool {
        match self {
            Self::Kernel(io) => io.inner.spent(),
            _ => false,
        }
    }

    fn key_updated(&self) -> bool {
        match self {
            Self::Kernel(io) => io.inner.key_updated(),
            _ => false,
        }
    }

    #[cfg(target_os = "linux")]
    fn poll_send_file(
        &mut self,
        cx: &mut Context<'_>,
        file: &File,
        offset: &mut u64,
        count: usize,
    ) -> Poll<io::Result<usize>> {
        match self {
            Self::Kernel(io) => io.poll_send_file(cx, file, offset, count),
            _ => Poll::Ready(Err(io::ErrorKind::Unsupported.into())),
        }
    }

    fn move_to_kernel<'a>(
        &'a mut self,
        buffer: &'a mut Vec<u8>,
    ) -> impl Future<Output = io::Result<()>> + Send + 'a {
        Self::move_to_kernel(self, buffer)
    }
}

/// A request head as parsed, before it goes to the service.
pub(crate) struct Head {
    pub(crate) parts: http::request::Parts,
    /// Whether the client wants the connection kept open after the response.
    pub(crate) keep_alive: bool,
}

/// Serves requests on `io` until the connection closes, is handed to hyper or moves into the
/// kernel. `buffer` holds the bytes already read from it; `pending`, a response to send first.
pub(super) async fn serve(
    io: &mut impl Stream,
    mut buffer: Vec<u8>,
    pending: Option<Box<Pending>>,
    conn: &Arc<Conn>,
    service: &Arc<dyn Service>,
    phase: &PhaseWatch,
) -> Ended {
    if let Some(pending) = pending {
        let Pending {
            head,
            body,
            len,
            keep_alive,
        } = *pending;
        match send_span(io, head, body, len).await {
            Ok(()) if keep_alive => {}
            Ok(()) => {
                let _ = io.shutdown().await;
                return Ended::Closed;
            }
            Err(_) => return Ended::Closed,
        }
    }
    // Made once for the connection, not per request: each would register with the runtime's
    // timers anew.
    let mut timer = std::pin::pin!(tokio::time::sleep(conn.settings.header_timeout));
    loop {
        let head = match read_head(io, &mut buffer, conn, phase, timer.as_mut()).await {
            Read::Head(head) => head,
            Read::Closed => {
                // While draining, this waits until the client has every byte (see `linger`).
                let _ = io.shutdown().await;
                return Ended::Closed;
            }
            Read::HandOff => return Ended::HandOff(buffer),
        };
        let method = head.parts.method.clone();
        let version = head.parts.version;
        let request = http::Request::from_parts(head.parts, RequestBody::Empty);
        let limit = conn.settings.max_header_size;
        // A client that closes the connection while its answer is prepared has left: the
        // answer is dropped, as hyper drops it.
        let Some(response) = watching(io, &mut buffer, limit, service.call(conn, request)).await
        else {
            return Ended::Closed;
        };
        let running = phase.now() == Phase::Running;
        // A connection the kernel encrypts ends after the response that takes it past what its
        // keys should carry (the docs, *Kernel TLS*).
        let keep_alive = head.keep_alive && running && !io.spent();
        let mut watch = Watch {
            buffer: &mut buffer,
            limit,
        };
        match respond(io, &mut watch, response, &method, version, keep_alive).await {
            Ok(Sent::Done(true)) => {}
            Ok(Sent::Done(false)) => {
                let _ = io.shutdown().await;
                return Ended::Closed;
            }
            Ok(Sent::Moved(pending)) => return Ended::Moved(buffer, pending),
            Err(_) => return Ended::Closed,
        }
    }
}

/// Awaits `future` while reading what the client sends meanwhile into `buffer` (a pipelined
/// request), up to `limit` bytes; `None` if the client closes the connection first.
async fn watching<F: std::future::Future>(
    io: &mut impl Stream,
    buffer: &mut Vec<u8>,
    limit: usize,
    future: F,
) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    // A client that updated keys the kernel cannot follow has not left: its response goes on.
    let mut reading = !io.key_updated();
    loop {
        tokio::select! {
            biased;
            output = &mut future => return Some(output),
            read = io.read_buf(buffer), if reading && buffer.len() < limit => match read {
                Ok(0) if io.key_updated() => reading = false,
                Ok(0) | Err(_) => return None,
                Ok(_) => {}
            },
        }
    }
}

/// Where [`watching`] keeps what it reads while a response is sent.
struct Watch<'a> {
    buffer: &'a mut Vec<u8>,
    limit: usize,
}

enum Read {
    Head(Box<Head>),
    Closed,
    HandOff,
}

/// Reads the next request head into `buffer` and parses it, removing its bytes; anything this
/// path does not serve is handed off with `buffer` intact.
async fn read_head(
    io: &mut impl Stream,
    buffer: &mut Vec<u8>,
    conn: &Conn,
    phase: &PhaseWatch,
    mut timer: Pin<&mut Sleep>,
) -> Read {
    let settings = &conn.settings;
    // As hyper's `header_read_timeout`: the whole head, from the end of the last response, so
    // this is also how long an idle keep-alive connection lives.
    let deadline = Instant::now() + settings.header_timeout;
    if buffer.is_empty() {
        // Between requests: a draining listener closes the connection now.
        tokio::select! {
            biased;
            () = phase.reached(Phase::Draining) => return Read::Closed,
            () = until(timer.as_mut(), deadline) => return Read::Closed,
            read = io.read_buf(buffer) => match read {
                Ok(0) | Err(_) => return Read::Closed,
                Ok(_) => {}
            },
        }
    }
    loop {
        match parse(buffer) {
            // Larger than hyper allows: its 431.
            Parsed::Head(_, len) if len > settings.max_header_size => return Read::HandOff,
            Parsed::Head(head, len) => {
                buffer.drain(..len);
                return Read::Head(head);
            }
            Parsed::HandOff => return Read::HandOff,
            Parsed::Partial => {}
        }
        if buffer.len() >= settings.max_header_size {
            return Read::HandOff;
        }
        tokio::select! {
            () = until(timer.as_mut(), deadline) => return Read::Closed,
            read = io.read_buf(buffer) => match read {
                Ok(0) | Err(_) => return Read::Closed,
                Ok(_) => {}
            },
        }
    }
}

/// Waits on `timer` until `deadline`. The timer may be set to an earlier one (a past request's):
/// it is set again only when it fires before `deadline`, so a connection's requests touch the
/// runtime's timers once a header timeout rather than once each.
async fn until(mut timer: Pin<&mut Sleep>, deadline: Instant) {
    if timer.deadline() > deadline {
        timer.as_mut().reset(deadline);
    }
    loop {
        timer.as_mut().await;
        if Instant::now() >= deadline {
            return;
        }
        timer.as_mut().reset(deadline);
    }
}

pub(crate) enum Parsed {
    /// A request this path serves, and the length of its head.
    Head(Box<Head>, usize),
    Partial,
    HandOff,
}

/// Parses the request head at the start of `bytes`.
pub(crate) fn parse(bytes: &[u8]) -> Parsed {
    let mut fields = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut fields);
    let len = match request.parse(bytes) {
        Ok(httparse::Status::Complete(len)) => len,
        Ok(httparse::Status::Partial) => return Parsed::Partial,
        Err(_) => return Parsed::HandOff,
    };
    let method = match request.method {
        Some("GET") => Method::GET,
        Some("HEAD") => Method::HEAD,
        _ => return Parsed::HandOff,
    };
    let version = match request.version {
        Some(0) => Version::HTTP_10,
        Some(1) => Version::HTTP_11,
        _ => return Parsed::HandOff,
    };
    // The head copied once: the target and each value are views of it, not copies of their own.
    let shared = Bytes::copy_from_slice(&bytes[..len]);
    let view = |part: &[u8]| {
        let start = part.as_ptr().addr() - bytes.as_ptr().addr();
        shared.slice(start..start + part.len())
    };
    let Some(Ok(uri)) = request
        .path
        .map(|path| http::Uri::from_maybe_shared(view(path.as_bytes())))
    else {
        return Parsed::HandOff;
    };
    let mut headers = http::HeaderMap::with_capacity(request.headers.len());
    let (mut close, mut keep_alive) = (false, false);
    for field in request.headers.iter() {
        let Ok(name) = HeaderName::from_bytes(field.name.as_bytes()) else {
            return Parsed::HandOff;
        };
        let Ok(value) = HeaderValue::from_maybe_shared(view(field.value)) else {
            return Parsed::HandOff;
        };
        if name == header::CONTENT_LENGTH {
            // A body, or a length to check: hyper's to judge.
            if value != "0" || headers.contains_key(header::CONTENT_LENGTH) {
                return Parsed::HandOff;
            }
        } else if name == header::TRANSFER_ENCODING
            || name == header::EXPECT
            || name == header::UPGRADE
        {
            return Parsed::HandOff;
        } else if name == header::CONNECTION {
            close |= has_token(&value, "close");
            keep_alive |= has_token(&value, "keep-alive");
        }
        headers.append(name, value);
    }
    let keep_alive = !close && (version == Version::HTTP_11 || keep_alive);
    let mut parts = http::Request::new(()).into_parts().0;
    parts.method = method;
    parts.uri = uri;
    parts.version = version;
    parts.headers = headers;
    Parsed::Head(Box::new(Head { parts, keep_alive }), len)
}

fn has_token(value: &HeaderValue, token: &str) -> bool {
    value.to_str().is_ok_and(|value| {
        value
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case(token))
    })
}

/// How a response body is framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    /// No body (`HEAD`, 204, 304).
    None,
    Length(u64),
    Chunked,
    /// Until the connection closes (HTTP/1.0 without a length).
    Close,
}

/// What became of a response.
enum Sent {
    /// It was sent; whether the connection may serve another request.
    Done(bool),
    /// The connection moved into the kernel to send it.
    Moved(Box<Pending>),
}

/// Writes `response`, or moves the connection into the kernel to send it.
///
/// # Errors
///
/// A failed write, or a body that failed or did not match its length: the connection is to be
/// dropped without another byte, so the client sees the body cut short.
async fn respond(
    io: &mut impl Stream,
    watch: &mut Watch<'_>,
    response: crate::handler::Response,
    method: &Method,
    version: Version,
    keep_alive: bool,
) -> io::Result<Sent> {
    let (mut parts, mut body) = response.into_parts();
    let status = parts.status;
    let declared = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(declared_length);
    let no_body = *method == Method::HEAD
        || status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED;
    let framing = if no_body {
        Framing::None
    } else if let Some(len) = declared.or_else(|| body.size_hint().exact()) {
        Framing::Length(len)
    } else if version == Version::HTTP_11 {
        Framing::Chunked
    } else {
        Framing::Close
    };
    let keep_alive = keep_alive
        && framing != Framing::Close
        && !parts
            .headers
            .get_all(header::CONNECTION)
            .iter()
            .any(|value| has_token(value, "close"));

    let headers = &mut parts.headers;
    let dated = frame(headers, framing, declared, version, keep_alive);
    let head = encode_head(version, status, headers, !dated);
    // A small file's span read without waiting after a copy of the head, both sent in one
    // write: two system calls for a small hit instead of a write, two checks of the cache and a
    // `sendfile`.
    let mut small_file = match framing {
        Framing::Length(len) if len < SMALL as u64 => body
            .file_span()
            .filter(|&(_, _, span)| span == len)
            .and_then(|(file, start, _)| {
                let mut buffer = spare();
                if let Some(end) = read_after(&head, file, start, len, &mut buffer) {
                    Some((buffer, end))
                } else {
                    give_back(buffer);
                    None
                }
            }),
        _ => None,
    };
    let span = match framing {
        Framing::Length(len) => body.file_span().is_some_and(|(_, _, span)| span == len),
        _ => false,
    };

    match framing {
        Framing::None => {
            io.write_all(&head).await?;
            // Dropped unsent, as hyper drops it: a whole body handed over counts as sent.
            drop(body);
        }
        Framing::Length(len) if small_file.is_some() => {
            if let Some((buffer, end)) = small_file.take() {
                io.write_all(&buffer[..end]).await?;
                give_back(buffer);
            }
            body.sent_elsewhere(len, true);
        }
        Framing::Length(len) if span && io.in_user_space() && len >= KERNEL_FROM => {
            // Boxed, as below: a connection moves once.
            Box::pin(io.move_to_kernel(watch.buffer)).await?;
            return Ok(Sent::Moved(Box::new(Pending {
                head,
                body,
                len,
                keep_alive,
            })));
        }
        Framing::Length(len) if span && !io.in_user_space() => {
            send_span(io, head, body, len).await?;
        }
        // Boxed: a hit never sends frame by frame, and in place this future made every
        // request's state, copied as each is started, two fifths larger.
        framing => Box::pin(send_body(io, watch, head, &mut body, framing)).await?,
    }
    push(io).await?;
    Ok(Sent::Done(keep_alive))
}

/// Sends what rustls has sealed and not yet written. A write rustls takes counts as written once
/// it holds the plaintext, even when the socket took none of the records it sealed; they go with
/// the next write, flush or close. After a response's last write, or before a wait for more of
/// its body, there may be no next write until the client gives up waiting or the idle connection
/// closes (the docs, *Kernel TLS*). Plain connections, and those the kernel encrypts, hold
/// nothing back: for them this is nothing at all.
async fn push(io: &mut impl Stream) -> io::Result<()> {
    if io.in_user_space() {
        io.flush().await?;
    }
    Ok(())
}

/// Writes `head`, then `body`, a file's span `len` long, with [`send_file`].
async fn send_span(io: &mut impl Stream, head: Vec<u8>, body: Body, len: u64) -> io::Result<()> {
    let span = body
        .file_span()
        .map(|(file, start, len)| (Arc::clone(file), start, len));
    io.write_all(&head).await?;
    let sent = match span {
        Some((file, start, len)) => send_file(io, &file, start, len).await,
        None => Ok(0),
    };
    let complete = sent.as_ref().is_ok_and(|&sent| sent == len);
    body.sent_elsewhere(*sent.as_ref().unwrap_or(&0), complete);
    sent.map(drop)
}

/// Sends a file body's span with `sendfile`; the bytes sent. Each window whose first and last
/// pages are in the page cache goes straight from it; one that is not is read on the blocking
/// pool and written instead, so a cold file never stalls this thread on the disk (the read also
/// brings the pages in, and the kernel reads ahead of a sequential reader).
async fn send_file(
    io: &mut impl Stream,
    file: &Arc<File>,
    start: u64,
    len: u64,
) -> io::Result<u64> {
    let end = start + len;
    let mut offset = start;
    while offset < end {
        let window = (end - offset).min(WINDOW);
        if cfg!(target_os = "linux") && cached(file, offset) && cached(file, offset + window - 1) {
            let count = usize::try_from(window).unwrap_or(usize::MAX);
            let sent = send_window(io, file, &mut offset, count).await?;
            if sent == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the file is shorter than its span",
                ));
            }
        } else {
            let step = usize::try_from(window.min(crate::file::STEP)).unwrap_or(0);
            let chunk = crate::file::read_at(file, offset, step).await?;
            io.write_all(&chunk).await?;
            offset += chunk.len() as u64;
        }
    }
    Ok(offset - start)
}

#[cfg(target_os = "linux")]
async fn send_window(
    io: &mut impl Stream,
    file: &File,
    offset: &mut u64,
    count: usize,
) -> io::Result<usize> {
    poll_fn(|cx| io.poll_send_file(cx, file, offset, count)).await
}

#[cfg(not(target_os = "linux"))]
async fn send_window(_: &mut impl Stream, _: &File, _: &mut u64, _: usize) -> io::Result<usize> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Whether the page holding `offset` is in the page cache: one byte read without waiting.
#[cfg(target_os = "linux")]
fn cached(file: &File, offset: u64) -> bool {
    use rustix::io::{IoSliceMut, ReadWriteFlags, preadv2};
    let mut byte = [0u8; 1];
    matches!(
        preadv2(
            file,
            &mut [IoSliceMut::new(&mut byte)],
            offset,
            ReadWriteFlags::NOWAIT
        ),
        Ok(1)
    )
}

#[cfg(not(target_os = "linux"))]
fn cached(_: &File, _: u64) -> bool {
    false
}

/// Sends a body frame by frame, framed as `framing`, its head with the first frame when that
/// is ready at once and small.
async fn send_body(
    io: &mut impl Stream,
    watch: &mut Watch<'_>,
    head: Vec<u8>,
    body: &mut Body,
    framing: Framing,
) -> io::Result<()> {
    let mut head = Some(head);
    let mut left = match framing {
        Framing::Length(len) => len,
        _ => u64::MAX,
    };
    loop {
        let frame = match poll_fn(|cx| Poll::Ready(Pin::new(&mut *body).poll_frame(cx))).await {
            Poll::Ready(frame) => frame,
            Poll::Pending => {
                // Nothing yet (a fetch on its way): the head goes out now.
                if let Some(head) = head.take() {
                    io.write_all(&head).await?;
                }
                // And everything written so far: the client may need it to go on.
                push(io).await?;
                let next = poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx));
                watching(io, watch.buffer, watch.limit, next)
                    .await
                    .ok_or_else(|| io::Error::from(io::ErrorKind::ConnectionAborted))?
            }
        };
        let data = match frame {
            None => break,
            Some(Err(error)) => {
                if let Some(head) = head.take() {
                    io.write_all(&head).await?;
                }
                return Err(error);
            }
            Some(Ok(frame)) => match frame.into_data() {
                Ok(data) => data,
                Err(_) => continue,
            },
        };
        if data.is_empty() {
            continue;
        }
        if data.len() as u64 > left {
            // More than the declared length: what fits goes, then the connection closes.
            let fits = data.slice(..usize::try_from(left).unwrap_or(0));
            write_frame(io, head.take(), fits, framing).await?;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the body is longer than its length",
            ));
        }
        left -= data.len() as u64;
        write_frame(io, head.take(), data, framing).await?;
    }
    match framing {
        Framing::Length(_) if left > 0 => {
            if let Some(head) = head.take() {
                io.write_all(&head).await?;
            }
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the body is shorter than its length",
            ))
        }
        Framing::Chunked => {
            let mut last = head.take().unwrap_or_default();
            last.extend_from_slice(b"0\r\n\r\n");
            io.write_all(&last).await
        }
        _ => match head.take() {
            Some(head) => io.write_all(&head).await,
            None => Ok(()),
        },
    }
}

/// Writes one frame of data, after `head` if it is still to go.
async fn write_frame(
    io: &mut impl Stream,
    head: Option<Vec<u8>>,
    data: Bytes,
    framing: Framing,
) -> io::Result<()> {
    let mut prefix = head.unwrap_or_default();
    let chunked = framing == Framing::Chunked;
    if chunked {
        prefix.extend_from_slice(format!("{:x}\r\n", data.len()).as_bytes());
    }
    let suffix: &[u8] = if chunked { b"\r\n" } else { b"" };
    if data.len() < SMALL {
        prefix.extend_from_slice(&data);
        prefix.extend_from_slice(suffix);
        return io.write_all(&prefix).await;
    }
    write_all_vectored(io, &mut [&prefix[..], &data[..], suffix]).await
}

/// Writes every byte of `parts`, in order, with as few writes as the socket allows.
async fn write_all_vectored(io: &mut impl Stream, parts: &mut [&[u8]]) -> io::Result<()> {
    let mut first = 0;
    while first < parts.len() {
        if parts[first].is_empty() {
            first += 1;
            continue;
        }
        let slices: Vec<IoSlice<'_>> = parts[first..].iter().map(|p| IoSlice::new(p)).collect();
        let mut written = io.write_vectored(&slices).await?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        while written > 0 && first < parts.len() {
            let part = &mut parts[first];
            let n = written.min(part.len());
            part.advance(n);
            written -= n;
            if part.is_empty() {
                first += 1;
            }
        }
    }
    Ok(())
}

thread_local! {
    /// The buffer a small file's span is sent from, kept by each thread from response to
    /// response (taken while one is sent, so another meanwhile makes its own).
    static SPARE: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

fn spare() -> Vec<u8> {
    SPARE.with(Cell::take)
}

fn give_back(buffer: Vec<u8>) {
    SPARE.with(|spare| spare.set(buffer));
}

/// `head`, then the `len` bytes at `start` of `file`, into `buffer`: their length, if all of them
/// were in the page cache. The file is read into `buffer` in place: it keeps its length from use
/// to use, so it is zeroed only where it grows, and a hit neither allocates nor zeroes a buffer
/// for its body.
fn read_after(
    head: &[u8],
    file: &File,
    start: u64,
    len: u64,
    buffer: &mut Vec<u8>,
) -> Option<usize> {
    let len = usize::try_from(len).ok()?;
    let end = head.len().checked_add(len)?;
    if buffer.len() < end {
        buffer.resize(end, 0);
    }
    if crate::file::cached(file, &mut buffer[head.len()..end], start) != Some(len) {
        return None;
    }
    buffer[..head.len()].copy_from_slice(head);
    Some(end)
}

/// A `Content-Length` as it may go out unchanged: digits only (`u64`'s parser takes a `+`).
fn declared_length(value: &HeaderValue) -> Option<u64> {
    let digits = value.as_bytes();
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// Sets the fields that frame a response in `headers`: its length or chunking, and
/// `Connection`. Says whether it has a `Date` already.
fn frame(
    headers: &mut http::HeaderMap,
    framing: Framing,
    declared: Option<u64>,
    version: Version,
    keep_alive: bool,
) -> bool {
    headers.remove(header::TRANSFER_ENCODING);
    match framing {
        // A handler's own length (a hit's) is kept as it is.
        Framing::Length(len) if declared == Some(len) => {}
        Framing::Length(len) => {
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
        }
        Framing::Chunked => {
            headers.remove(header::CONTENT_LENGTH);
            headers.insert(
                header::TRANSFER_ENCODING,
                HeaderValue::from_static("chunked"),
            );
        }
        Framing::Close => {
            headers.remove(header::CONTENT_LENGTH);
        }
        Framing::None => {}
    }
    headers.remove(header::CONNECTION);
    match (version, keep_alive) {
        (Version::HTTP_11, false) => {
            headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
        }
        (Version::HTTP_10, true) => {
            headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
        }
        _ => {}
    }
    // Written last by `encode_head` rather than inserted: the map need not grow for it.
    headers.contains_key(header::DATE)
}

/// The status line and fields.
fn encode_head(
    version: Version,
    status: StatusCode,
    headers: &http::HeaderMap,
    date: bool,
) -> Vec<u8> {
    let mut head = Vec::with_capacity(64 + headers.len() * 48);
    head.extend_from_slice(if version == Version::HTTP_10 {
        b"HTTP/1.0 "
    } else {
        b"HTTP/1.1 "
    });
    head.extend_from_slice(status.as_str().as_bytes());
    head.push(b' ');
    head.extend_from_slice(status.canonical_reason().unwrap_or("<none>").as_bytes());
    head.extend_from_slice(b"\r\n");
    for (name, value) in headers {
        head.extend_from_slice(name.as_str().as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    if date {
        head.extend_from_slice(b"date: ");
        with_date(|now| head.extend_from_slice(now));
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    head
}

/// Calls `then` with the `date` field's value: now, by the coarse wall clock (a second's
/// field needs no finer one), formatted once a second per thread.
fn with_date(then: impl FnOnce(&[u8])) {
    use std::cell::RefCell;
    thread_local! {
        static CACHED: RefCell<(u64, String)> = const { RefCell::new((0, String::new())) };
    }
    let now = cachedaddy_api::clock::wall();
    let second = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    CACHED.with(|cached| {
        let mut cached = cached.borrow_mut();
        if cached.0 != second || cached.1.is_empty() {
            *cached = (second, httpdate::fmt_http_date(now));
        }
        then(cached.1.as_bytes());
    });
}

#[cfg(test)]
mod tests;
