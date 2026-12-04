//! TCP connections to an upstream: resolve, keep the addresses this host can route, try them
//! in the spirit of happy eyeballs, and say what happened to every one.
//!
//! hyper-util's `HttpConnector` does the trying well (the first address's family first, each
//! address of it in turn with a share of the connect timeout, the other family started 300 ms
//! in or as soon as the first gives up) but reports one error, so a host whose IPv4 was blocked
//! and that has no IPv6 route was logged as "Network unreachable", the IPv6 attempt's. This
//! connector tries the same way and fails with every address and its error. It also leaves out,
//! before trying, the addresses this host has no route to (a UDP `connect`, which sends nothing,
//! asks the routing table), so a host with no global IPv6 route never tries an AAAA record.

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use http::Uri;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpSocket, TcpStream};

use crate::net::{AddrPrefix, embedded_ipv4, not_public_via};

/// How long the first family has before the other is tried too (RFC 8305's recommended
/// 250 ms rounded as hyper-util does).
pub(crate) const HAPPY_EYEBALLS: Duration = Duration::from_millis(300);

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Looks up a host's addresses.
pub(crate) type Resolve =
    Arc<dyn Fn(String, u16) -> BoxFuture<io::Result<Vec<SocketAddr>>> + Send + Sync>;

/// Whether this host has a route to an address: `Ok` if so, else why not.
pub(crate) type Route = Arc<dyn Fn(SocketAddr) -> io::Result<()> + Send + Sync>;

/// The system resolver, as `getaddrinfo` orders the answers (RFC 6724).
fn system_resolve() -> Resolve {
    Arc::new(|host, port| {
        Box::pin(async move {
            Ok(tokio::net::lookup_host((host.as_str(), port))
                .await?
                .collect())
        })
    })
}

/// Asks the routing table with a UDP socket's `connect`, which sends no packet.
fn system_route() -> Route {
    Arc::new(|address| {
        let any = match address {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        UdpSocket::bind(any)?.connect(address)
    })
}

/// What a guarded dialer (for a redirect or token realm on another host) may connect to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(crate) struct Guard {
    /// The non-public addresses it may still reach (`fetch.redirect_private`).
    pub(crate) allowed: Vec<AddrPrefix>,
    /// The site's NAT64 prefixes (`fetch.nat64_prefixes`): an address in one is judged as the
    /// IPv4 address it translates to.
    pub(crate) nat64: Vec<AddrPrefix>,
}

impl Guard {
    /// Why it refuses `address`, or `None` if it may be connected to.
    fn refuses(&self, address: IpAddr) -> Option<&'static str> {
        let kind = not_public_via(address, &self.nat64)?;
        // An allowed IPv4 prefix also allows that address behind a NAT64 prefix.
        let behind = match address {
            IpAddr::V6(v6) => crate::net::NAT64_WELL_KNOWN
                .iter()
                .chain(&self.nat64)
                .find_map(|prefix| embedded_ipv4(prefix, v6)),
            IpAddr::V4(_) => None,
        };
        let allowed = self.allowed.iter().any(|prefix| {
            prefix.contains(address) || behind.is_some_and(|v4| prefix.contains(IpAddr::V4(v4)))
        });
        (!allowed).then_some(kind)
    }
}

/// A connector for the upstream pools: plain TCP, the TLS layer on top.
#[derive(Clone)]
pub(crate) struct Dialer {
    connect_timeout: Duration,
    happy_eyeballs: Duration,
    resolve: Resolve,
    route: Route,
    /// For a redirect to another host: what it may still reach. `None` reaches any address,
    /// as the configured upstreams do.
    guard: Option<Arc<Guard>>,
}

impl std::fmt::Debug for Dialer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dialer")
            .field("connect_timeout", &self.connect_timeout)
            .finish_non_exhaustive()
    }
}

/// What became of one address.
#[derive(Debug)]
struct Attempt {
    address: SocketAddr,
    error: String,
}

/// A connection that could not be made: every address and what became of it.
#[derive(Debug)]
pub(crate) struct DialError {
    host: String,
    attempts: Vec<Attempt>,
    /// Why nothing was tried, when no address was.
    reason: Option<String>,
    /// Every address was one the guard refuses: the fetch is refused, not unreachable.
    pub(crate) refused: bool,
}

impl std::fmt::Display for DialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot connect to {}", self.host)?;
        if let Some(reason) = &self.reason {
            write!(f, ": {reason}")?;
        }
        for (i, attempt) in self.attempts.iter().enumerate() {
            let separator = if i == 0 { ": " } else { "; " };
            write!(f, "{separator}{} {}", attempt.address, attempt.error)?;
        }
        Ok(())
    }
}

impl std::error::Error for DialError {}

/// Whether `error` or one of its causes is a [`DialError`] the guard refused.
pub(crate) fn refused(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if error
            .downcast_ref::<DialError>()
            .is_some_and(|dial| dial.refused)
        {
            return true;
        }
        cause = error.source();
    }
    false
}

impl Dialer {
    /// A dialer giving each family `connect_timeout`, shared among its addresses; with a
    /// `guard`, one that connects to no address [`crate::net::not_public`] names unless the guard
    /// allows it.
    pub(crate) fn new(connect_timeout: Duration, guard: Option<Arc<Guard>>) -> Self {
        Self {
            connect_timeout,
            happy_eyeballs: HAPPY_EYEBALLS,
            resolve: system_resolve(),
            route: system_route(),
            guard,
        }
    }

    /// The same, resolving and routing as told (for tests).
    #[cfg(test)]
    pub(crate) fn with(connect_timeout: Duration, resolve: Resolve, route: Route) -> Self {
        Self {
            connect_timeout,
            happy_eyeballs: HAPPY_EYEBALLS,
            resolve,
            route,
            guard: None,
        }
    }

    /// The same, guarded (for tests).
    #[cfg(test)]
    pub(crate) fn guarded(mut self, allowed: &[AddrPrefix]) -> Self {
        self.guard = Some(Arc::new(Guard {
            allowed: allowed.to_vec(),
            nat64: Vec::new(),
        }));
        self
    }

    /// The same, guarded with NAT64 prefixes (for tests).
    #[cfg(test)]
    pub(crate) fn guarded_via(mut self, allowed: &[AddrPrefix], nat64: &[AddrPrefix]) -> Self {
        self.guard = Some(Arc::new(Guard {
            allowed: allowed.to_vec(),
            nat64: nat64.to_vec(),
        }));
        self
    }

    async fn dial(self, uri: Uri) -> Result<TokioIo<TcpStream>, DialError> {
        let host = uri
            .host()
            .unwrap_or("")
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        let failed = |reason: String| DialError {
            host: host.clone(),
            attempts: Vec::new(),
            reason: Some(reason),
            refused: false,
        };
        let port = match (uri.port_u16(), uri.scheme_str()) {
            (Some(port), _) => port,
            (None, Some("https")) => 443,
            (None, Some("http")) => 80,
            _ => return Err(failed(format!("no port for {uri}"))),
        };
        let resolved = match host.parse::<IpAddr>() {
            Ok(ip) => vec![SocketAddr::new(ip, port)],
            Err(_) => (self.resolve)(host.clone(), port)
                .await
                .map_err(|error| failed(format!("cannot resolve it: {error}")))?,
        };
        if resolved.is_empty() {
            return Err(failed("it has no address".to_owned()));
        }
        let attempts = Mutex::new(Vec::new());
        let note = |address: SocketAddr, error: String| {
            tracing::debug!(%host, %address, %error, "an upstream address failed");
            attempts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(Attempt { address, error });
        };
        let mut usable = Vec::new();
        let mut guarded = 0;
        let count = resolved.len();
        for address in resolved {
            // Checked on the addresses connected to, after resolution, so a name that resolves
            // to a private address (or is rebound to one) is refused all the same.
            if let Some(guard) = &self.guard
                && let Some(kind) = guard.refuses(address.ip())
            {
                guarded += 1;
                note(
                    address,
                    format!(
                        "not tried: a {kind} address, which another host's redirect or token realm reaches \
                         only when fetch.redirect_private allows it"
                    ),
                );
                continue;
            }
            match (self.route)(address) {
                Ok(()) => usable.push(address),
                Err(error) => note(address, format!("not tried, no route: {error}")),
            }
        }
        let stream = self.race(&usable, &note).await;
        match stream {
            Some(stream) => {
                let _ = stream.set_nodelay(true);
                Ok(TokioIo::new(stream))
            }
            None => Err(DialError {
                host,
                attempts: attempts
                    .into_inner()
                    .unwrap_or_else(PoisonError::into_inner),
                reason: None,
                refused: guarded == count,
            }),
        }
    }

    /// The first family's addresses in turn, the other family's too once the first has had
    /// [`HAPPY_EYEBALLS`] or has given up; the first connection made wins.
    async fn race(
        &self,
        addresses: &[SocketAddr],
        note: &(impl Fn(SocketAddr, String) + Sync),
    ) -> Option<TcpStream> {
        let first = addresses.first()?.is_ipv6();
        let (preferred, fallback): (Vec<_>, Vec<_>) =
            addresses.iter().partition(|a| a.is_ipv6() == first);
        let mut preferred = pin!(self.in_turn(&preferred, note));
        if fallback.is_empty() {
            return preferred.await;
        }
        let mut fallback = pin!(self.in_turn(&fallback, note));
        tokio::select! {
            stream = &mut preferred => match stream {
                Some(stream) => return Some(stream),
                None => return fallback.await,
            },
            () = tokio::time::sleep(self.happy_eyeballs) => {}
        }
        tokio::select! {
            stream = &mut preferred => match stream {
                Some(stream) => Some(stream),
                None => fallback.await,
            },
            stream = &mut fallback => match stream {
                Some(stream) => Some(stream),
                None => preferred.await,
            },
        }
    }

    /// Each address in turn, each with its share of the connect timeout.
    async fn in_turn(
        &self,
        addresses: &[SocketAddr],
        note: &(impl Fn(SocketAddr, String) + Sync),
    ) -> Option<TcpStream> {
        let share = self
            .connect_timeout
            .checked_div(u32::try_from(addresses.len()).unwrap_or(u32::MAX))
            .unwrap_or(self.connect_timeout);
        for &address in addresses {
            match connect(address, share).await {
                Ok(stream) => return Some(stream),
                Err(error) => note(address, error),
            }
        }
        None
    }
}

async fn connect(address: SocketAddr, timeout: Duration) -> Result<TcpStream, String> {
    let socket = match address {
        SocketAddr::V4(_) => TcpSocket::new_v4(),
        SocketAddr::V6(_) => TcpSocket::new_v6(),
    }
    .map_err(|error| format!("cannot open a socket: {error}"))?;
    match tokio::time::timeout(timeout, socket.connect(address)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err(format!("no connection within {}ms", timeout.as_millis())),
    }
}

impl tower_service::Service<Uri> for Dialer {
    type Response = TokioIo<TcpStream>;
    type Error = DialError;
    type Future = BoxFuture<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        Box::pin(self.clone().dial(uri))
    }
}

#[cfg(test)]
mod tests;
