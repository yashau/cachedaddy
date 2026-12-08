//! One listening socket: accepting under a connection cap, TLS, choosing HTTP/1.1 or HTTP/2,
//! timeouts, and draining.
//!
//! Each accepted connection is served by hyper directly (not hyper-util's auto builder, whose
//! protocol sniffing has no timeout and which hides HTTP/1's header size limit). The protocol
//! comes from TLS ALPN, or from the first bytes (HTTP/2's preface) on plain connections; the TLS
//! handshake and the sniffing must finish within `header_timeout`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use cachedaddy_api::BoxFuture;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::ResolvesServerCert;
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tokio::time::{Instant, Sleep};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

use crate::body::RequestBody;
use crate::handler::Response;
use crate::linger::Linger;
use crate::net::{AddrPrefix, allowed};
use crate::settings::{self, KeyExchange, TlsSource};
use cachedaddy_api::clock::Coarse;

/// A listener's TLS: the acceptor, its handshakes' counters, and kernel TLS's when its
/// connections may move into the kernel (`tls.kernel`, on Linux).
#[derive(Clone)]
pub(crate) struct Tls {
    acceptor: TlsAcceptor,
    handshakes: Arc<cachedaddy_tls::ServerHandshakes>,
    kernel: Option<Arc<cachedaddy_tls::kernel::Counts>>,
}

impl Tls {
    /// TLS answering with `resolver`'s certificate and accepting `kx`'s groups, its handshakes
    /// counted as `listener`'s; with `kernel`, its HTTP/1.1 connections move into the kernel's
    /// TLS where it can take them. The mode in effect is logged.
    fn new(
        resolver: Arc<dyn ResolvesServerCert>,
        kx: KeyExchange,
        listener: &str,
        kernel: bool,
    ) -> Self {
        match kx {
            KeyExchange::PqOnly => info!(
                listener,
                key_exchange = %kx,
                "TLS key exchange: X25519MLKEM768 only, over TLS 1.3; a client without it is refused"
            ),
            KeyExchange::PqFirst => info!(
                listener,
                key_exchange = %kx,
                "TLS key exchange: X25519MLKEM768 for clients that offer it, classical groups for the rest"
            ),
        }
        let kernel = (kernel && cfg!(target_os = "linux"))
            .then(|| cachedaddy_tls::kernel::Counts::for_listener(listener));
        Self {
            acceptor: acceptor(resolver, kx, kernel.is_some()),
            handshakes: cachedaddy_tls::ServerHandshakes::for_listener(listener),
            kernel,
        }
    }
}

pub(crate) mod h1;
mod kernel;
mod phase;

use phase::Phases;
pub(crate) use phase::Watch;

/// A listener's settings as connections use them. A reload swaps in new settings; connections
/// accepted after that use them, earlier ones keep theirs.
#[derive(Clone)]
pub(crate) struct Settings {
    /// The listener's configured address, which identifies it to the caches' `listeners`.
    pub(crate) address: SocketAddr,
    pub(crate) allow: Vec<AddrPrefix>,
    pub(crate) trusted_proxies: Vec<AddrPrefix>,
    pub(crate) forwarded_headers: settings::ForwardedHeaders,
    pub(crate) tls: Option<Tls>,
    /// `redirect_to_https`: a request no cache on this listener answers is redirected to a TLS
    /// listener that serves it, at `https_port` when set.
    pub(crate) redirect_to_https: bool,
    pub(crate) https_port: Option<u16>,
    pub(crate) max_header_size: usize,
    pub(crate) header_timeout: Duration,
    pub(crate) body_timeout: Duration,
    pub(crate) idle_timeout: Duration,
    pub(crate) auth_failures: settings::AuthFailures,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("address", &self.address)
            .field("allow", &self.allow)
            .field("trusted_proxies", &self.trusted_proxies)
            .field("forwarded_headers", &self.forwarded_headers)
            .field("tls", &self.tls.is_some())
            .field("redirect_to_https", &self.redirect_to_https)
            .field("https_port", &self.https_port)
            .field("max_header_size", &self.max_header_size)
            .field("header_timeout", &self.header_timeout)
            .field("body_timeout", &self.body_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("auth_failures", &self.auth_failures)
            .finish()
    }
}

impl Settings {
    /// A client listener's settings; reads its certificate and key, or takes the certificate
    /// ACME keeps from `certificates`, if it has TLS.
    pub(crate) fn client(
        listener: &settings::Listener,
        certificates: &Certificates,
    ) -> Result<Self, String> {
        let tls = match &listener.tls {
            Some(tls) => {
                let failed = |error: String| format!("listener {}: TLS: {error}", listener.address);
                let resolver = match tls.source().map_err(|error| failed(error.to_owned()))? {
                    TlsSource::Files { cert, key } => files(cert, key).map_err(failed)?,
                    TlsSource::Certificate(name) => {
                        Arc::clone(certificates.get(name).ok_or_else(|| {
                            failed(format!(
                                "the certificate {name:?} is not running; a new [[certificate]] \
                                 needs a restart"
                            ))
                        })?)
                    }
                };
                Some(Tls::new(
                    resolver,
                    tls.key_exchange,
                    &listener.name(),
                    tls.kernel,
                ))
            }
            None => None,
        };
        Ok(Self::with_tls(listener, tls))
    }

    /// The internal listener's settings: TLS from its files, if it has them, post-quantum only
    /// (both ends are cachedaddy); default limits.
    pub(crate) fn internal(internal: &settings::Internal) -> Result<Self, String> {
        let mut listener = settings::Listener::new(internal.address);
        listener.allow.clone_from(&internal.allow);
        let tls = match &internal.tls {
            Some(tls) => {
                let failed = |error: String| format!("[internal] TLS: {error}");
                let resolver = files(&tls.cert, &tls.key).map_err(failed)?;
                Some(Tls::new(
                    resolver,
                    KeyExchange::PqOnly,
                    "internal",
                    tls.kernel,
                ))
            }
            None => None,
        };
        Ok(Self::with_tls(&listener, tls))
    }

    /// The admin listener's settings: plain HTTP, default limits.
    pub(crate) fn admin(admin: &settings::Admin) -> Self {
        let mut listener = settings::Listener::new(admin.address);
        listener.allow.clone_from(&admin.allow);
        Self::with_tls(&listener, None)
    }

    fn with_tls(listener: &settings::Listener, tls: Option<Tls>) -> Self {
        Self {
            address: listener.address,
            allow: listener.allow.clone(),
            trusted_proxies: listener.trusted_proxies.clone(),
            forwarded_headers: listener.forwarded_headers,
            tls,
            redirect_to_https: listener.redirect_to_https,
            https_port: listener.https_port,
            max_header_size: usize::try_from(listener.max_header_size.0).unwrap_or(usize::MAX),
            header_timeout: listener.header_timeout.0,
            body_timeout: listener.body_timeout.0,
            idle_timeout: listener.idle_timeout.0,
            auth_failures: listener.auth_failures,
        }
    }
}

/// Certificates kept outside the configuration's files (ACME), by name: each a rustls resolver
/// whose certificate may change while listeners run, so a renewal reaches every new handshake
/// without touching a listener or its open connections.
pub type Certificates = BTreeMap<String, Arc<dyn ResolvesServerCert>>;

/// The certificate and key in PEM files, as a resolver that always answers with them.
fn files(cert: &Path, key: &Path) -> Result<Arc<dyn ResolvesServerCert>, String> {
    let certs = CertificateDer::pem_file_iter(cert)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|error| format!("cannot read the certificate {}: {error}", cert.display()))?;
    if certs.is_empty() {
        return Err(format!("no certificate in {}", cert.display()));
    }
    let key = PrivateKeyDer::from_pem_file(key)
        .map_err(|error| format!("cannot read the key {}: {error}", key.display()))?;
    // Only the key's loading is the provider's; its groups do not matter here.
    let provider = cachedaddy_tls::provider(KeyExchange::PqFirst);
    let certified = CertifiedKey::from_der(certs, key, &provider)
        .map_err(|error| format!("the certificate and key do not fit: {error}"))?;
    Ok(Arc::new(SingleCertAndKey::from(certified)))
}

/// Builds a TLS acceptor answering with `resolver`'s certificate, accepting `kx`'s key exchange
/// groups, offering HTTP/2 and HTTP/1.1 by ALPN; its connections' secrets extractable for the
/// kernel with `kernel`.
fn acceptor(resolver: Arc<dyn ResolvesServerCert>, kx: KeyExchange, kernel: bool) -> TlsAcceptor {
    let mut config = cachedaddy_tls::server_builder(kx)
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    config.enable_secret_extraction = kernel;
    TlsAcceptor::from(Arc::new(config))
}

/// One accepted connection, as services see it.
#[derive(Debug)]
pub(crate) struct Conn {
    /// The socket peer.
    pub(crate) peer: SocketAddr,
    /// Whether it arrived over TLS.
    pub(crate) tls: bool,
    /// The listener's settings when it was accepted.
    pub(crate) settings: Arc<Settings>,
}

/// What answers the requests on a listener: the router, or the admin endpoints.
pub(crate) trait Service: Send + Sync + 'static {
    /// Answers one request. Every failure is a response; the connection never sees an error.
    fn call(
        &self,
        conn: &Conn,
        request: http::Request<RequestBody>,
    ) -> BoxFuture<'static, Response>;
}

/// Where a listener is in its life, in the order it goes through them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Phase {
    /// Accepting and serving.
    Running,
    /// Not accepting; open connections finish their requests and close.
    Draining,
    /// Every connection is cut.
    Abort,
}

/// Counts what is still running on a listener: its accept loop and each connection.
#[derive(Debug, Default)]
struct Tracker {
    active: AtomicUsize,
    idle: Notify,
}

struct Guard(Arc<Tracker>);

impl Tracker {
    fn enter(self: &Arc<Self>) -> Guard {
        self.active.fetch_add(1, Ordering::AcqRel);
        Guard(Arc::clone(self))
    }

    async fn wait_idle(&self) {
        loop {
            let mut notified = pin!(self.idle.notified());
            notified.as_mut().enable();
            if self.active.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if self.0.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

/// A listener that is serving.
#[derive(Debug)]
pub(crate) struct Running {
    /// The address as configured (which may have port 0).
    pub(crate) configured: SocketAddr,
    /// The address it is bound to.
    pub(crate) local: SocketAddr,
    /// The cap it was started with; a change needs a restart.
    pub(crate) max_connections: usize,
    /// Whether it was bound IPv6-only; a change needs a restart.
    pub(crate) ipv6_only: bool,
    settings: Arc<RwLock<Arc<Settings>>>,
    phase: Phases,
    tracker: Arc<Tracker>,
}

impl Running {
    /// Starts accepting on `listener`.
    pub(crate) fn start(
        listener: TcpListener,
        configured: SocketAddr,
        max_connections: usize,
        settings: Settings,
        service: Arc<dyn Service>,
    ) -> io::Result<Self> {
        let local = listener.local_addr()?;
        let settings = Arc::new(RwLock::new(Arc::new(settings)));
        let phase = Phases::new();
        let tracker = Arc::new(Tracker::default());
        let accept = Accept {
            listener,
            settings: Arc::clone(&settings),
            slots: Arc::new(Semaphore::new(max_connections)),
            phase: phase.watch(),
            tracker: Arc::clone(&tracker),
            service,
        };
        let guard = tracker.enter();
        tokio::spawn(async move {
            accept.run().await;
            drop(guard);
        });
        Ok(Self {
            configured,
            local,
            max_connections,
            ipv6_only: false,
            settings,
            phase,
            tracker,
        })
    }

    /// Uses `settings` for connections accepted from now on.
    pub(crate) fn update(&self, settings: Settings) {
        let mut current = self
            .settings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *current = Arc::new(settings);
    }

    /// Stops accepting (the socket closes) and asks every connection to finish its requests and
    /// close.
    pub(crate) fn drain(&self) {
        self.phase.set(Phase::Draining);
    }

    /// Cuts every connection.
    pub(crate) fn abort(&self) {
        self.phase.set(Phase::Abort);
    }

    /// Open connections, and the accept loop if it is still running.
    pub(crate) fn active(&self) -> usize {
        self.tracker.active.load(Ordering::Acquire)
    }

    /// Waits until the accept loop and every connection have ended.
    pub(crate) async fn idle(&self) {
        self.tracker.wait_idle().await;
    }

    /// Drains, waits up to `grace`, then cuts what is left. Returns how many connections were
    /// cut.
    pub(crate) async fn stop(&self, grace: Duration) -> usize {
        self.drain();
        if tokio::time::timeout(grace, self.idle()).await.is_ok() {
            return 0;
        }
        let cut = self.active();
        self.abort();
        // Cut connections end at their next poll; this only waits for that.
        let _ = tokio::time::timeout(Duration::from_secs(5), self.idle()).await;
        cut
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.phase.set(Phase::Abort);
    }
}

/// Waits until `phase` leaves [`Phase::Running`].
async fn stopping(phase: &Watch) {
    phase.reached(Phase::Draining).await;
}

struct Accept {
    listener: TcpListener,
    settings: Arc<RwLock<Arc<Settings>>>,
    slots: Arc<Semaphore>,
    phase: Watch,
    tracker: Arc<Tracker>,
    service: Arc<dyn Service>,
}

impl Accept {
    async fn run(self) {
        loop {
            let slot = tokio::select! {
                biased;
                () = stopping(&self.phase) => return,
                slot = Arc::clone(&self.slots).acquire_owned() => match slot {
                    Ok(slot) => slot,
                    Err(_) => return,
                },
            };
            let (stream, peer) = tokio::select! {
                biased;
                () = stopping(&self.phase) => return,
                accepted = self.listener.accept() => match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        // Out of file descriptors, most likely; wait rather than spin.
                        warn!(%error, address = ?self.listener.local_addr().ok(), "cannot accept a connection");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                },
            };
            let settings = Arc::clone(
                &self
                    .settings
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            // A proxy may carry clients the allowlist admits, so its own address is checked per
            // request, against the forwarded client address.
            let ip = peer.ip();
            if !allowed(&settings.allow, ip)
                && !settings.trusted_proxies.iter().any(|p| p.contains(ip))
            {
                debug!(%peer, "connection refused by the listener's allowlist");
                continue;
            }
            let guard = self.tracker.enter();
            let connection = Connection {
                stream,
                peer,
                settings,
                service: Arc::clone(&self.service),
                phase: self.phase.subscribe(),
            };
            tokio::spawn(async move {
                connection.run().await;
                drop((slot, guard));
            });
        }
    }
}

/// Any byte stream a connection can run over: TCP, or TLS over TCP.
trait Io: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

const H2_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

struct Connection {
    stream: TcpStream,
    peer: SocketAddr,
    settings: Arc<Settings>,
    service: Arc<dyn Service>,
    phase: Watch,
}

impl Connection {
    async fn run(self) {
        let _ = self.stream.set_nodelay(true);
        let settings = Arc::clone(&self.settings);
        // While draining, its close waits until the client has every byte (see `linger`).
        let stream = Linger::new(self.stream, settings.idle_timeout, self.phase.clone());
        let stream = IdleIo::new(stream, settings.idle_timeout);
        let conn = |tls| {
            Arc::new(Conn {
                peer: self.peer,
                tls,
                settings: Arc::clone(&settings),
            })
        };
        let Some(tls) = &settings.tls else {
            plain(
                stream,
                Vec::new(),
                None,
                conn(false),
                &self.service,
                &self.phase,
            )
            .await;
            return;
        };
        let setup = tokio::time::timeout(settings.header_timeout, setup(stream, tls));
        let setup = tokio::select! {
            biased;
            () = stopping(&self.phase) => return,
            setup = setup => setup,
        };
        let ready = match setup {
            Ok(Ok(ready)) => ready,
            Ok(Err(error)) => {
                debug!(peer = %self.peer, %error, "connection closed before its first request");
                return;
            }
            Err(_) => {
                debug!(peer = %self.peer, "connection closed: no request head in time");
                return;
            }
        };
        match ready {
            Ready::Hyper(io, http2) => {
                let service = Arc::clone(&self.service);
                hyper_serve(io, http2, conn(true), service, &self.phase, self.peer).await;
            }
            Ready::Kernel(stream, seen, alpn) => {
                plain(
                    stream,
                    seen,
                    alpn.map(|_| false),
                    conn(true),
                    &self.service,
                    &self.phase,
                )
                .await;
            }
        }
    }
}

/// Serves a connection whose socket carries plaintext (plain HTTP, or TLS the kernel encrypts):
/// `seen` is what was read of it already; `http2` the protocol if ALPN told (else the first
/// bytes do). HTTP/2 goes to hyper; HTTP/1 is served by `h1` until a request needs hyper.
async fn plain(
    mut stream: IdleIo<Linger>,
    seen: Vec<u8>,
    http2: Option<bool>,
    conn: Arc<Conn>,
    service: &Arc<dyn Service>,
    phase: &Watch,
) {
    let peer = conn.peer;
    let (seen, http2) = match http2 {
        Some(http2) => (seen, http2),
        None => {
            let sniff =
                tokio::time::timeout(conn.settings.header_timeout, sniff_from(seen, &mut stream));
            let sniffed = tokio::select! {
                biased;
                () = stopping(phase) => return,
                sniffed = sniff => sniffed,
            };
            match sniffed {
                Ok(Ok(sniffed)) => sniffed,
                Ok(Err(error)) => {
                    debug!(%peer, %error, "connection closed before its first request");
                    return;
                }
                Err(_) => {
                    debug!(%peer, "connection closed: no request head in time");
                    return;
                }
            }
        }
    };
    let seen = if http2 {
        seen
    } else {
        let ended = tokio::select! {
            biased;
            () = phase.reached(Phase::Abort) => return,
            ended = h1::serve(&mut stream, seen, &conn, service, phase) => ended,
        };
        match ended {
            h1::Ended::Closed => return,
            h1::Ended::HandOff(rest) => rest,
        }
    };
    let io = Prefixed::new(seen, Box::new(stream) as Box<dyn Io>);
    hyper_serve(io, http2, conn, Arc::clone(service), phase, peer).await;
}

/// A TLS connection after its handshake: served by hyper over rustls (HTTP/2 by ALPN), or with
/// its records in the kernel, as a plain one ([`plain`]): the plaintext rustls read already, and
/// whether ALPN agreed HTTP/2, if it agreed anything.
enum Ready {
    Hyper(Prefixed<Box<dyn Io>>, bool),
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Kernel(IdleIo<Linger>, Vec<u8>, Option<bool>),
}

/// Serves the rest of a connection with hyper.
async fn hyper_serve(
    io: Prefixed<Box<dyn Io>>,
    http2: bool,
    conn: Arc<Conn>,
    service: Arc<dyn Service>,
    phase: &Watch,
    peer: SocketAddr,
) {
    let settings = Arc::clone(&conn.settings);
    let service = hyper::service::service_fn(move |request: http::Request<Incoming>| {
        let response = service.call(&conn, request.map(RequestBody::Hyper));
        async move { Ok::<_, Infallible>(response.await) }
    });
    let io = TokioIo::new(io);
    if http2 {
        let mut builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
        builder
            .timer(TokioTimer::new())
            .max_header_list_size(u32::try_from(settings.max_header_size).unwrap_or(u32::MAX));
        drive(builder.serve_connection(io, service), phase, peer).await;
    } else {
        let mut builder = hyper::server::conn::http1::Builder::new();
        builder
            .timer(TokioTimer::new())
            .header_read_timeout(settings.header_timeout)
            .max_header_size(settings.max_header_size);
        drive(builder.serve_connection(io, service), phase, peer).await;
    }
}

/// The TLS handshake, then the connection's records into the kernel where it can take them,
/// else the protocol: by ALPN, or by the first bytes.
async fn setup(stream: IdleIo<Linger>, tls: &Tls) -> io::Result<Ready> {
    let support = cachedaddy_tls::kernel::support();
    // Read a record at a time only for a connection that may move.
    let bounded = tls.kernel.is_some() && support.why_unavailable().is_none();
    let mut stream = match tls
        .acceptor
        .accept(kernel::Records::new(stream, bounded))
        .await
    {
        Ok(stream) => stream,
        Err(error) => {
            if tls.handshakes.failed(&error) {
                debug!(
                    "TLS handshake refused: the client offers no key exchange group this \
                     listener accepts (under pq-only, no X25519MLKEM768)"
                );
            }
            return Err(error);
        }
    };
    tls.handshakes.completed(stream.get_ref().1);
    let alpn = stream.get_ref().1.alpn_protocol().map(|p| p == b"h2");
    if let Some(counts) = &tls.kernel {
        match cachedaddy_tls::kernel::eligible(support, stream.get_ref().1) {
            #[cfg(target_os = "linux")]
            Ok(()) => return kernel::into_kernel(stream, Arc::clone(counts), alpn).await,
            #[cfg(not(target_os = "linux"))]
            Ok(()) => {}
            Err(why) => counts.fell_back(why),
        }
    }
    stream.get_mut().0.unbound();
    let mut io: Box<dyn Io> = Box::new(stream);
    if let Some(http2) = alpn {
        return Ok(Ready::Hyper(Prefixed::new(Vec::new(), io), http2));
    }
    let (seen, http2) = sniff_from(Vec::new(), &mut io).await?;
    Ok(Ready::Hyper(Prefixed::new(seen, io), http2))
}

/// Reads the first bytes after `seen` (read already), as many as tell HTTP/2's preface from
/// anything else: the bytes, and whether they are the preface.
async fn sniff_from(
    mut seen: Vec<u8>,
    io: &mut (impl AsyncRead + Unpin),
) -> io::Result<(Vec<u8>, bool)> {
    let mut filled = seen.len();
    let known = filled.min(H2_PREFACE.len());
    if seen[..known] != H2_PREFACE[..known] {
        return Ok((seen, false));
    }
    if filled >= H2_PREFACE.len() {
        return Ok((seen, true));
    }
    seen.resize(H2_PREFACE.len(), 0);
    while filled < seen.len() {
        let read = io.read(&mut seen[filled..]).await?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        filled += read;
        if seen[..filled] != H2_PREFACE[..filled] {
            seen.truncate(filled);
            return Ok((seen, false));
        }
    }
    Ok((seen, true))
}

/// A hyper connection that can be asked to finish gracefully.
trait Graceful: Future<Output = hyper::Result<()>> {
    fn graceful(self: Pin<&mut Self>);
}

impl<I, S> Graceful for hyper::server::conn::http1::Connection<I, S>
where
    S: hyper::service::HttpService<Incoming>,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    I: hyper::rt::Read + hyper::rt::Write + Unpin,
    S::ResBody: http_body::Body + 'static,
    <S::ResBody as http_body::Body>::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    fn graceful(self: Pin<&mut Self>) {
        self.graceful_shutdown();
    }
}

impl<I, S, E, B> Graceful for hyper::server::conn::http2::Connection<I, S, E>
where
    S: hyper::service::HttpService<Incoming, ResBody = B>,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    I: hyper::rt::Read + hyper::rt::Write + Unpin,
    B: http_body::Body + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    E: hyper::rt::bounds::Http2ServerConnExec<S::Future, B>,
{
    fn graceful(self: Pin<&mut Self>) {
        self.graceful_shutdown();
    }
}

/// Runs a connection to its end, finishing gracefully when the listener drains and dropping it
/// when the listener aborts.
async fn drive(conn: impl Graceful, phase: &Watch, peer: SocketAddr) {
    let mut conn = pin!(conn);
    let mut draining = false;
    loop {
        let next = match phase.now() {
            Phase::Abort => return,
            Phase::Draining => {
                if !draining {
                    draining = true;
                    conn.as_mut().graceful();
                }
                Phase::Abort
            }
            Phase::Running => Phase::Draining,
        };
        tokio::select! {
            ended = conn.as_mut() => {
                if let Err(error) = ended {
                    debug!(%peer, %error, "connection ended with an error");
                }
                return;
            }
            () = phase.reached(next) => {}
        }
    }
}

/// Closes a connection on which nothing moves either way for `timeout`.
///
/// Bytes that move only note the time: the timer keeps the deadline it was set to, and when it
/// fires before the true one (something moved since) it is set again, so a busy connection
/// touches the runtime's timers once a timeout rather than on every read and write.
struct IdleIo<T> {
    inner: T,
    timeout: Duration,
    /// When bytes last moved, by the coarse clock: noted on every read and write.
    moved: Coarse,
    timer: Pin<Box<Sleep>>,
}

impl<T> IdleIo<T> {
    fn new(inner: T, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            moved: Coarse::now(),
            timer: Box::pin(tokio::time::sleep(timeout)),
        }
    }

    fn moved(&mut self) {
        self.moved = Coarse::now();
    }

    fn expired<R>(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<R>> {
        loop {
            ready!(self.timer.as_mut().poll(cx));
            let idle = self.moved.elapsed();
            if idle >= self.timeout {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the connection was idle too long",
                )));
            }
            self.timer
                .as_mut()
                .reset(Instant::now() + self.timeout.saturating_sub(idle));
        }
    }
}

impl IdleIo<Linger> {
    /// [`Linger::spent`]: whether the next response should be the connection's last.
    pub(crate) fn spent(&mut self) -> bool {
        self.inner.spent()
    }
}

#[cfg(target_os = "linux")]
impl IdleIo<Linger> {
    /// [`Linger::poll_send_file`], within the idle timeout.
    fn poll_send_file(
        &mut self,
        cx: &mut Context<'_>,
        file: &std::fs::File,
        offset: &mut u64,
        count: usize,
    ) -> Poll<io::Result<usize>> {
        match self.inner.poll_send_file(cx, file, offset, count) {
            Poll::Ready(Ok(sent)) => {
                if sent > 0 {
                    self.moved();
                }
                Poll::Ready(Ok(sent))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => self.expired(cx),
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for IdleIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                if buf.filled().len() > before {
                    self.moved();
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => self.expired(cx),
        }
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for IdleIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(written)) => {
                if written > 0 {
                    self.moved();
                }
                Poll::Ready(Ok(written))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => self.expired(cx),
        }
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.inner).poll_write_vectored(cx, bufs) {
            Poll::Ready(Ok(written)) => {
                if written > 0 {
                    self.moved();
                }
                Poll::Ready(Ok(written))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => self.expired(cx),
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.inner).poll_flush(cx) {
            Poll::Pending => self.expired(cx),
            done @ Poll::Ready(_) => done,
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Replays the bytes read to choose the protocol, then reads on.
struct Prefixed<T> {
    prefix: Vec<u8>,
    read: usize,
    inner: T,
}

impl<T> Prefixed<T> {
    fn new(prefix: Vec<u8>, inner: T) -> Self {
        Self {
            prefix,
            read: 0,
            inner,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Prefixed<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.read < self.prefix.len() {
            let rest = &self.prefix[self.read..];
            let n = rest.len().min(buf.remaining());
            buf.put_slice(&rest[..n]);
            self.read += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Prefixed<T> {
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

#[cfg(all(test, target_os = "linux"))]
mod ktls_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tls_tests;
