//! Connections to the bucket's host, driven by the task of the request that uses them.
//!
//! reqwest (hyper-util's pool) runs each connection as a task of its own: the request's task
//! hands it the request and is woken when the head arrives, and the connection task is woken by
//! the socket and passes every chunk of the body across a channel, so each read wakes two tasks,
//! often on two threads. On a small warm hit that was a tenth of the process's CPU in futex calls
//! and wake-ups. Here a request takes an idle HTTP/1.1 connection (or makes one) and its own task
//! polls the connection: while it waits for the head, then on every poll of the body, before the
//! body itself, so a chunk is read and handed over in one poll. A body read to its end puts the
//! connection back; one dropped part way closes it.
//!
//! It keeps what the reqwest client did: TLS on the store's provider and roots (the system's,
//! plus `ca_file`, each handshake counted), `connect_timeout` for the TCP and TLS handshakes,
//! `read_timeout` from the request's start until its head and then between reads of its body,
//! idle connections closed after 15 s, and new connections spread over the host's addresses in
//! turn. A request on a pooled connection the store had closed is sent once more on a new one.
//! With a proxy in the environment the store keeps reqwest, which honours it.

use std::future::{Future, poll_fn};
use std::io;
use std::net::SocketAddr;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::Bytes;
use http::header::{HOST, USER_AGENT};
use http::{HeaderValue, Uri};
use http_body::{Body, Frame, SizeHint};
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use object_store::client::{
    HttpError, HttpErrorKind, HttpRequest, HttpRequestBody, HttpResponse, HttpResponseBody,
};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep};
use tokio_rustls::TlsConnector;

/// How long an idle connection is kept: as the fetcher's upstream pool keeps its.
const POOL_IDLE: Duration = Duration::from_secs(15);

/// The environment variables that give reqwest (and `object_store`) a proxy.
const PROXY_VARIABLES: [&str; 7] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "AWS_PROXY_URL",
];

/// A TCP stream, or TLS over one.
trait Socket: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Socket for T {}

type Connection = http1::Connection<TokioIo<Box<dyn Socket>>, HttpRequestBody>;
type Sender = http1::SendRequest<HttpRequestBody>;

/// A connection no request is using.
struct Idle {
    sender: Sender,
    connection: Pin<Box<Connection>>,
    since: Instant,
}

/// The connections to one host (see the module's documentation).
pub(crate) struct Pool {
    /// The `Host` header: the authority, without the scheme's default port.
    host: HeaderValue,
    /// The name (an IPv6 address without its brackets) and port connected to.
    name: String,
    port: u16,
    /// TLS, unless the endpoint is plain HTTP.
    tls: Option<(TlsConnector, ServerName<'static>)>,
    connect_timeout: Duration,
    read_timeout: Duration,
    /// The address the next new connection starts from.
    next_address: AtomicUsize,
    idle: Mutex<Vec<Idle>>,
    /// The task closing connections idle for longer than [`POOL_IDLE`], started with the first.
    reaper: OnceLock<()>,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool")
            .field("host", &self.host)
            .field("tls", &self.tls.is_some())
            .finish_non_exhaustive()
    }
}

impl Pool {
    /// A pool for the requests to `host` (the authority as the signer signs it, without a
    /// default port) over TLS with `tls` or plain HTTP; `None` if a proxy is set in the
    /// environment.
    pub(crate) fn new(
        host: &str,
        tls: Option<Arc<rustls::ClientConfig>>,
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> Option<Self> {
        if PROXY_VARIABLES
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
        {
            tracing::info!(
                "a proxy is set in the environment: the S3 store's connections go through reqwest, which honours it"
            );
            return None;
        }
        let (name, port) = split(host, if tls.is_some() { 443 } else { 80 })?;
        let name = name.trim_start_matches('[').trim_end_matches(']');
        let tls = match tls {
            Some(config) => Some((
                TlsConnector::from(config),
                ServerName::try_from(name).ok()?.to_owned(),
            )),
            None => None,
        };
        Some(Self {
            host: HeaderValue::from_str(host).ok()?,
            name: name.to_owned(),
            port,
            tls,
            connect_timeout,
            read_timeout,
            next_address: AtomicUsize::new(0),
            idle: Mutex::new(Vec::new()),
            reaper: OnceLock::new(),
        })
    }

    /// Sends `request`, signed and for this pool's host, and returns its response, whose body
    /// drives the connection.
    pub(crate) async fn send(
        self: &Arc<Self>,
        request: HttpRequest,
    ) -> Result<HttpResponse, HttpError> {
        let (mut parts, body) = request.into_parts();
        let origin = parts
            .uri
            .path_and_query()
            .map_or("/", http::uri::PathAndQuery::as_str);
        parts.uri = Uri::try_from(origin).map_err(|e| HttpError::new(HttpErrorKind::Unknown, e))?;
        parts.headers.insert(HOST, self.host.clone());
        parts
            .headers
            .entry(USER_AGENT)
            .or_insert(HeaderValue::from_static(concat!(
                "cachedaddy/",
                env!("CARGO_PKG_VERSION")
            )));
        let request = http::Request::from_parts(parts, body);
        if let Some(idle) = self.take() {
            // A pooled connection the store closed fails before any answer: once more, on a new
            // connection. The body is in memory, so the copy costs a reference count.
            let again = copy(&request);
            match self.exchange(idle.sender, idle.connection, request).await {
                Err(error) if error.kind() == HttpErrorKind::Request => {
                    tracing::debug!(%error, "a pooled S3 connection was closed: sending again");
                    let (sender, connection) = self.connect().await?;
                    return self.exchange(sender, connection, again).await;
                }
                answer => return answer,
            }
        }
        let (sender, connection) = self.connect().await?;
        self.exchange(sender, connection, request).await
    }

    /// The newest idle connection that is still open and ready, closing older and closed ones.
    fn take(&self) -> Option<Idle> {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        let mut context = Context::from_waker(Waker::noop());
        while let Some(mut candidate) = idle.pop() {
            if candidate.since.elapsed() >= POOL_IDLE {
                // Older ones are further down: all of them are past it.
                idle.clear();
                return None;
            }
            // Polled once, without waiting: reads a close (or anything else) the store sent while
            // it was idle.
            if candidate
                .connection
                .as_mut()
                .poll(&mut context)
                .is_pending()
                && candidate.sender.is_ready()
            {
                return Some(candidate);
            }
        }
        None
    }

    /// A new connection: the host's addresses tried in turn, from the next one along, within
    /// `connect_timeout` for the TCP and TLS handshakes together.
    async fn connect(self: &Arc<Self>) -> Result<(Sender, Pin<Box<Connection>>), HttpError> {
        self.start_reaper();
        let connected = tokio::time::timeout(self.connect_timeout, async {
            let addresses: Vec<SocketAddr> =
                tokio::net::lookup_host((self.name.as_str(), self.port))
                    .await
                    .map_err(|e| HttpError::new(HttpErrorKind::Connect, e))?
                    .collect();
            if addresses.is_empty() {
                return Err(HttpError::new(
                    HttpErrorKind::Connect,
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("{} has no address", self.name),
                    ),
                ));
            }
            let first = self.next_address.fetch_add(1, Ordering::Relaxed);
            let mut failure = None;
            for i in 0..addresses.len() {
                match TcpStream::connect(addresses[(first + i) % addresses.len()]).await {
                    Ok(stream) => {
                        stream
                            .set_nodelay(true)
                            .map_err(|e| HttpError::new(HttpErrorKind::Connect, e))?;
                        let socket: Box<dyn Socket> = match &self.tls {
                            Some((connector, name)) => Box::new(
                                connector
                                    .connect(name.clone(), stream)
                                    .await
                                    .map_err(|e| HttpError::new(HttpErrorKind::Connect, e))?,
                            ),
                            None => Box::new(stream),
                        };
                        return http1::handshake(TokioIo::new(socket))
                            .await
                            .map_err(|e| HttpError::new(HttpErrorKind::Connect, e));
                    }
                    Err(error) => failure = Some(error),
                }
            }
            Err(HttpError::new(
                HttpErrorKind::Connect,
                failure.expect("an address was tried"),
            ))
        })
        .await
        .map_err(|e| HttpError::new(HttpErrorKind::Timeout, e))??;
        Ok((connected.0, Box::pin(connected.1)))
    }

    /// Sends `request` on a connection and waits for its head, polling the connection, within
    /// `read_timeout` from now.
    async fn exchange(
        self: &Arc<Self>,
        mut sender: Sender,
        mut connection: Pin<Box<Connection>>,
        request: http::Request<HttpRequestBody>,
    ) -> Result<HttpResponse, HttpError> {
        let mut response = pin!(sender.send_request(request));
        let mut deadline = pin!(tokio::time::sleep(self.read_timeout));
        let mut open = true;
        let head = poll_fn(|cx| {
            // The connection first: what it reads in this poll reaches the response at once.
            if open && let Poll::Ready(ended) = connection.as_mut().poll(cx) {
                open = false;
                if let Err(error) = ended {
                    return Poll::Ready(Err(failed(&error, error_kind(&error))));
                }
            }
            if let Poll::Ready(answer) = response.as_mut().poll(cx) {
                return Poll::Ready(answer.map_err(|e| failed(&e, error_kind(&e))));
            }
            if deadline.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(HttpError::new(
                    HttpErrorKind::Timeout,
                    io::Error::new(io::ErrorKind::TimedOut, "no answer within read_timeout"),
                )));
            }
            Poll::Pending
        })
        .await?;
        let (parts, body) = head.into_parts();
        let driven = Driven {
            ended: body.is_end_stream(),
            hint: body.size_hint(),
            drive: Mutex::new(Drive {
                body,
                connection: open.then_some(connection),
                sender: Some(sender),
                pool: Arc::downgrade(self),
                read_timeout: self.read_timeout,
                deadline: Box::pin(tokio::time::sleep(self.read_timeout)),
                last_read: Instant::now(),
            }),
        };
        Ok(HttpResponse::from_parts(
            parts,
            HttpResponseBody::new(driven),
        ))
    }

    /// Keeps `connection` for the next request.
    fn put(&self, sender: Sender, connection: Pin<Box<Connection>>) {
        self.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Idle {
                sender,
                connection,
                since: Instant::now(),
            });
    }

    /// Starts the task that closes connections idle for longer than [`POOL_IDLE`]: they would
    /// otherwise stay open, unpolled, until the next request. It ends with the pool.
    fn start_reaper(self: &Arc<Self>) {
        self.reaper.get_or_init(|| {
            let pool = Arc::downgrade(self);
            tokio::spawn(reap(pool));
        });
    }
}

async fn reap(pool: Weak<Pool>) {
    loop {
        tokio::time::sleep(POOL_IDLE).await;
        let Some(pool) = pool.upgrade() else { return };
        pool.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|idle| idle.since.elapsed() < POOL_IDLE);
    }
}

/// A response's body, which polls its connection before itself (see the module's
/// documentation). The mutex only makes it `Sync`, as `HttpResponseBody` wants: it is reached
/// with `get_mut`, never locked.
struct Driven {
    drive: Mutex<Drive>,
    /// Whether the body has ended (or never had one).
    ended: bool,
    /// The body's size as its head gave it.
    hint: SizeHint,
}

struct Drive {
    body: Incoming,
    /// `None` once it ended.
    connection: Option<Pin<Box<Connection>>>,
    sender: Option<Sender>,
    pool: Weak<Pool>,
    read_timeout: Duration,
    /// When the body has gone `read_timeout` without a byte, unless `last_read` moved it on.
    deadline: Pin<Box<Sleep>>,
    last_read: Instant,
}

impl Body for Driven {
    type Data = Bytes;
    type Error = HttpError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, HttpError>>> {
        let this = self.get_mut();
        let drive = this.drive.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(connection) = &mut drive.connection
            && let Poll::Ready(ended) = connection.as_mut().poll(cx)
        {
            drive.connection = None;
            if let Err(error) = ended
                && !this.ended
            {
                return Poll::Ready(Some(Err(failed(&error, error_kind(&error)))));
            }
        }
        match Pin::new(&mut drive.body).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                drive.last_read = Instant::now();
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(error))) => {
                Poll::Ready(Some(Err(failed(&error, body_error_kind(&error)))))
            }
            Poll::Ready(None) => {
                this.ended = true;
                Poll::Ready(None)
            }
            Poll::Pending => {
                // The deadline moves on only when it fires: nothing per read but the clock.
                while drive.deadline.as_mut().poll(cx).is_ready() {
                    let due = drive.last_read + drive.read_timeout;
                    if due <= Instant::now() {
                        return Poll::Ready(Some(Err(HttpError::new(
                            HttpErrorKind::Timeout,
                            io::Error::new(
                                io::ErrorKind::TimedOut,
                                "no byte of the body within read_timeout",
                            ),
                        ))));
                    }
                    drive.deadline.as_mut().reset(due);
                }
                Poll::Pending
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.ended
    }

    fn size_hint(&self) -> SizeHint {
        self.hint
    }
}

impl Drop for Driven {
    fn drop(&mut self) {
        let ended = self.ended;
        let drive = self.drive.get_mut().unwrap_or_else(PoisonError::into_inner);
        // A body read to its end (or one with none, a `HeadObject`'s) leaves the connection
        // ready for the next request; one dropped part way would need the rest read first.
        if !(ended || drive.body.is_end_stream()) {
            return;
        }
        let (Some(mut connection), Some(sender), Some(pool)) = (
            drive.connection.take(),
            drive.sender.take(),
            drive.pool.upgrade(),
        ) else {
            return;
        };
        // Once more, so the connection takes in the end of the message and is ready again.
        let mut context = Context::from_waker(Waker::noop());
        if connection.as_mut().poll(&mut context).is_pending() && sender.is_ready() {
            pool.put(sender, connection);
        }
    }
}

/// A copy of a request whose body is in memory, for sending once more.
pub(crate) fn copy(request: &http::Request<HttpRequestBody>) -> http::Request<HttpRequestBody> {
    let mut again = http::Request::new(request.body().clone());
    *again.method_mut() = request.method().clone();
    *again.uri_mut() = request.uri().clone();
    *again.version_mut() = request.version();
    *again.headers_mut() = request.headers().clone();
    again
}

/// `host` (`name[:port]`, the name possibly a bracketed IPv6 address) as a name and a port.
fn split(host: &str, default: u16) -> Option<(&str, u16)> {
    match host.rsplit_once(':') {
        Some((name, port)) if !name.is_empty() && !port.contains(']') => {
            if name.starts_with('[') && !name.ends_with(']') {
                // An IPv6 address without a port: its last group is not one.
                Some((host, default))
            } else {
                Some((name, port.parse().ok()?))
            }
        }
        _ => Some((host, default)),
    }
}

/// What `object_store` retries a failure of `error` as, before the response's head.
fn error_kind(error: &hyper::Error) -> HttpErrorKind {
    if error.is_timeout() {
        HttpErrorKind::Timeout
    } else if error.is_closed()
        || error.is_incomplete_message()
        || error.is_body_write_aborted()
        || error.is_canceled()
    {
        HttpErrorKind::Request
    } else {
        io_kind(error).unwrap_or(HttpErrorKind::Unknown)
    }
}

/// What a failure of a response's body is: an interruption (`object_store` resumes a read
/// with a ranged request) or a timeout.
fn body_error_kind(error: &hyper::Error) -> HttpErrorKind {
    if error.is_timeout() {
        HttpErrorKind::Timeout
    } else {
        io_kind(error).unwrap_or(HttpErrorKind::Interrupted)
    }
}

fn io_kind(error: &hyper::Error) -> Option<HttpErrorKind> {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            return match io.kind() {
                io::ErrorKind::TimedOut => Some(HttpErrorKind::Timeout),
                io::ErrorKind::ConnectionAborted
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::UnexpectedEof => Some(HttpErrorKind::Interrupted),
                _ => None,
            };
        }
        source = cause.source();
    }
    None
}

fn failed(error: &hyper::Error, kind: HttpErrorKind) -> HttpError {
    HttpError::new(kind, io::Error::other(super::chain(error)))
}

#[cfg(test)]
mod tests;
