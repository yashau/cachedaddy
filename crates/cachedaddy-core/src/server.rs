//! The server: every client listener and the admin listener; reload and shutdown.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use cachedaddy_api::AuthScheme;
use socket2::{Domain, SockRef, Socket, Type};
use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::admin::{Admin, Health};
use crate::fetch::Endpoint;
use crate::handler::Handler;
use crate::listener::workers::Workers;
use crate::listener::{Certificates, Running, Settings};
use crate::metrics::Metrics;
use crate::route::RouteTable;
use crate::router::{Router, SharedRoutes};
use crate::settings;

/// Listening sockets handed over by systemd socket activation (`LISTEN_FDS`), matched to
/// listeners by address. A listener whose address has no inherited socket binds its own, with
/// `SO_REUSEPORT` if [`Inherited::sharing_ports`] asked for it.
#[derive(Debug, Default)]
pub struct Inherited {
    sockets: Vec<std::net::TcpListener>,
    reuse_port: bool,
}

impl Inherited {
    /// Takes the sockets systemd passed to this process, if it passed any, and clears the
    /// variables so no child inherits them. Call it before starting threads: it changes the
    /// environment.
    ///
    /// # Errors
    ///
    /// If a passed descriptor is not a listening TCP socket.
    pub fn from_env() -> std::io::Result<Self> {
        let mut fds = listenfd::ListenFd::from_env();
        let mut sockets = Vec::new();
        for index in 0..fds.len() {
            if let Some(socket) = fds.take_tcp_listener(index)? {
                sockets.push(socket);
            }
        }
        Ok(Self {
            sockets,
            reuse_port: false,
        })
    }

    /// The given sockets, as if inherited.
    #[must_use]
    pub fn from_sockets(sockets: Vec<std::net::TcpListener>) -> Self {
        Self {
            sockets,
            reuse_port: false,
        }
    }

    /// Binds every socket this server binds itself (client listeners, `[admin]`, `[internal]`,
    /// and those a reload adds) with `SO_REUSEPORT`, so another process of the same user can bind
    /// the same addresses while this one serves: the handover, where the new process listens
    /// beside the old one before the old one stops. Linux spreads new connections across every
    /// socket bound to an address; those queued on a socket that closes move to another one only
    /// with `net.ipv4.tcp_migrate_req = 1` (Linux 5.14), and are reset otherwise.
    #[must_use]
    pub fn sharing_ports(mut self) -> Self {
        self.reuse_port = true;
        self
    }

    /// No sockets, binding with `SO_REUSEPORT` if `reuse_port`.
    fn none(reuse_port: bool) -> Self {
        Self {
            sockets: Vec::new(),
            reuse_port,
        }
    }

    /// The inherited socket bound to `address`, if any.
    fn take(&mut self, address: SocketAddr) -> Option<std::net::TcpListener> {
        let index = self
            .sockets
            .iter()
            .position(|socket| socket.local_addr().is_ok_and(|local| local == address))?;
        Some(self.sockets.swap_remove(index))
    }

    /// The addresses of sockets no listener claimed.
    fn unclaimed(&self) -> Vec<SocketAddr> {
        self.sockets
            .iter()
            .filter_map(|s| s.local_addr().ok())
            .collect()
    }
}

/// Why the server could not start, or a reload was refused.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// A listener's address could not be bound.
    #[error("cannot listen on {address}: {source}")]
    Bind {
        /// The address.
        address: SocketAddr,
        /// Why.
        source: std::io::Error,
    },
    /// A listener's TLS certificate or key could not be loaded.
    #[error("{0}")]
    Tls(String),
    /// The connection workers' threads could not be started.
    #[error("cannot start the connection workers: {0}")]
    Workers(std::io::Error),
}

/// What a reload did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reloaded {
    /// Listeners started, by configured address.
    pub added: Vec<SocketAddr>,
    /// Listeners stopped (draining in the background), by configured address.
    pub removed: Vec<SocketAddr>,
    /// Listeners kept, with their socket and open connections, by configured address.
    pub kept: Vec<SocketAddr>,
    /// Changes that need a restart to take effect.
    pub needs_restart: Vec<String>,
}

/// How a shutdown ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drained {
    /// Connections still open when the grace period ran out, and cut.
    pub cut: usize,
    /// Fetches still running when the grace period ran out, and stopped (nothing of them is
    /// stored).
    pub stopped: usize,
}

/// What the server serves.
pub struct Spec {
    /// The client listeners.
    pub listeners: Vec<settings::Listener>,
    /// The admin listener.
    pub admin: settings::Admin,
    /// The auth schemes `admin.auth` names, built (R43); empty leaves the admin endpoints to
    /// `admin.allow` alone.
    pub admin_auth: Vec<Arc<dyn AuthScheme>>,
    /// The caches.
    pub routes: RouteTable,
    /// The certificates ACME keeps, by name, for listeners whose `tls.certificate` names one.
    /// They live as long as the server: a reload's listeners take them from here.
    pub certificates: Certificates,
}

impl fmt::Debug for Spec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Spec")
            .field("listeners", &self.listeners)
            .field("admin", &self.admin)
            .field("admin_auth", &self.admin_auth.len())
            .field("caches", &self.routes.len())
            .field(
                "certificates",
                &self.certificates.keys().collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// Every listener, serving.
#[derive(Debug)]
pub struct Server {
    listeners: tokio::sync::Mutex<Vec<Running>>,
    admin: Running,
    admin_configured: settings::Admin,
    /// The internal listener, once started.
    internal: OnceLock<Running>,
    admin_service: Arc<Admin>,
    routes: SharedRoutes,
    router: Arc<Router>,
    health: Arc<Health>,
    certificates: Certificates,
    /// Whether sockets are bound with `SO_REUSEPORT` ([`Inherited::sharing_ports`]).
    reuse_port: bool,
    /// What serves the client and internal listeners' connections; with none, the runtime the
    /// server started on ([`Server::start_without_workers`]).
    workers: Option<Arc<Workers>>,
}

/// The backlog of a socket bound here: tokio's own for [`TcpListener::bind`].
const BACKLOG: i32 = 1024;

/// Opens a listening socket on `address` with `make` (the system's `socket`, or a test's):
/// `SO_REUSEADDR`, as [`TcpListener::bind`] sets it; `SO_REUSEPORT` if `reuse_port`; and on
/// IPv6, `IPV6_V6ONLY` as `v6_only` says rather than as the system's default
/// (`net.ipv6.bindv6only`) would leave it, so `[::]` takes IPv4 clients too unless the
/// listener is IPv6-only. A `[::]` the system cannot open a socket for (IPv6 turned off in the
/// kernel) listens on `0.0.0.0` instead, with a warning, so one configuration serves hosts with
/// and without IPv6.
fn open(
    address: SocketAddr,
    v6_only: bool,
    reuse_port: bool,
    make: impl Fn(Domain) -> std::io::Result<Socket>,
) -> std::io::Result<std::net::TcpListener> {
    let (address, socket) = match make(Domain::for_address(address)) {
        Err(error)
            if address.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED)
                && !v6_only
                && error.raw_os_error() == Some(rustix::io::Errno::AFNOSUPPORT.raw_os_error()) =>
        {
            let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), address.port());
            warn!(%address, %error, "this host has no IPv6; listening on {v4} instead");
            (v4, make(Domain::IPV4)?)
        }
        socket => (address, socket?),
    };
    if address.is_ipv6() {
        socket.set_only_v6(v6_only)?;
    }
    socket.set_reuse_address(true)?;
    if reuse_port {
        socket.set_reuse_port(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(BACKLOG)?;
    Ok(socket.into())
}

fn tcp_socket(domain: Domain) -> std::io::Result<Socket> {
    Socket::new(domain, Type::STREAM, Some(socket2::Protocol::TCP))
}

/// Binds `address` (IPv6-only if `v6_only`), or takes the socket systemd passed for it, whose
/// `IPV6_V6ONLY` must then agree when it is `[::]`: it is fixed once a socket is bound.
fn bind(
    address: SocketAddr,
    v6_only: bool,
    inherited: &mut Inherited,
) -> Result<TcpListener, StartError> {
    let failed = |source| StartError::Bind { address, source };
    let socket = match inherited.take(address) {
        Some(socket) => {
            // Only on `[::]` does the flag say anything: Linux makes a socket bound to a
            // particular IPv6 address IPv6-only whatever was asked.
            if address.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED) {
                let passed = SockRef::from(&socket).only_v6().map_err(failed)?;
                if passed != v6_only {
                    let (passed, wanted) = if passed {
                        ("IPv6-only (BindIPv6Only=ipv6-only)", "both families")
                    } else {
                        ("both families (BindIPv6Only=both)", "IPv6 alone")
                    };
                    return Err(failed(std::io::Error::other(format!(
                        "systemd passed a socket taking {passed}, but the listener is configured \
                         for {wanted}: set BindIPv6Only= in the socket unit to match ipv6_only"
                    ))));
                }
            }
            socket.set_nonblocking(true).map_err(failed)?;
            info!(%address, "using the socket passed by systemd");
            socket
        }
        None => open(address, v6_only, inherited.reuse_port, tcp_socket).map_err(failed)?,
    };
    TcpListener::from_std(socket).map_err(failed)
}

impl Server {
    /// Binds every listener (using inherited sockets where their address matches) and starts
    /// serving. Startup is done (`/startupz` answers 200) when this returns.
    ///
    /// # Errors
    ///
    /// The first listener that cannot be bound or whose TLS files cannot be loaded; nothing is
    /// left listening.
    pub fn start(
        spec: Spec,
        handler: Arc<dyn Handler>,
        metrics: Arc<Metrics>,
        inherited: Inherited,
    ) -> Result<Self, StartError> {
        let workers = Workers::start().map_err(StartError::Workers)?;
        Self::start_with(spec, handler, metrics, inherited, Some(workers))
    }

    /// [`Server::start`] with no connection workers: every connection is served on the runtime
    /// this is called on. For the instruction-count benchmark (`crates/cachedaddy-bench`), whose
    /// counts hold only while one current-thread runtime does all the work; a server needs the
    /// workers to spread its sends over the CPUs (the docs, *Connection workers*).
    ///
    /// # Errors
    ///
    /// As [`Server::start`].
    pub fn start_without_workers(
        spec: Spec,
        handler: Arc<dyn Handler>,
        metrics: Arc<Metrics>,
        inherited: Inherited,
    ) -> Result<Self, StartError> {
        Self::start_with(spec, handler, metrics, inherited, None)
    }

    fn start_with(
        spec: Spec,
        handler: Arc<dyn Handler>,
        metrics: Arc<Metrics>,
        mut inherited: Inherited,
        workers: Option<Arc<Workers>>,
    ) -> Result<Self, StartError> {
        let Spec {
            listeners,
            admin,
            admin_auth,
            routes,
            certificates,
        } = spec;
        let reuse_port = inherited.reuse_port;
        let mut prepared = Vec::new();
        for listener in &listeners {
            prepared.push((
                listener,
                Settings::client(listener, &certificates, &routes).map_err(StartError::Tls)?,
            ));
        }
        let health = Arc::new(Health::default());
        let docs = routes.docs();
        let shared: SharedRoutes = Arc::new(RwLock::new(Arc::new(routes)));
        let router = Arc::new(Router {
            routes: Arc::clone(&shared),
            handler,
            metrics: Arc::clone(&metrics),
            failures: Arc::default(),
        });
        let admin_socket = bind(admin.address, false, &mut inherited)?;
        let admin_service = Arc::new(Admin::new(
            Arc::clone(&health),
            metrics,
            admin_auth,
            admin.auth_failures,
            docs,
        ));
        let admin_running = Running::start(
            admin_socket,
            admin.address,
            settings::Listener::new(admin.address).max_connections,
            Settings::admin(&admin),
            Arc::clone(&admin_service) as _,
            // On the shared runtime: probes and metrics answer however busy the workers are.
            None,
        )
        .map_err(|source| StartError::Bind {
            address: admin.address,
            source,
        })?;
        let mut running = Vec::new();
        for (listener, settings) in prepared {
            let socket = bind(listener.address, listener.ipv6_only, &mut inherited)?;
            let mut started = Running::start(
                socket,
                listener.address,
                listener.max_connections,
                settings,
                Arc::clone(&router) as _,
                workers.clone(),
            )
            .map_err(|source| StartError::Bind {
                address: listener.address,
                source,
            })?;
            started.ipv6_only = listener.ipv6_only;
            running.push(started);
        }
        for address in inherited.unclaimed() {
            warn!(%address, "systemd passed a socket no listener is configured for; closing it");
        }
        health.set_started();
        Ok(Self {
            listeners: tokio::sync::Mutex::new(running),
            admin: admin_running,
            admin_configured: admin,
            internal: OnceLock::new(),
            admin_service,
            routes: shared,
            router,
            health,
            certificates,
            reuse_port,
            workers,
        })
    }

    /// The bound address of each client listener, in configuration order.
    pub async fn addresses(&self) -> Vec<SocketAddr> {
        self.listeners
            .lock()
            .await
            .iter()
            .map(|l| l.local)
            .collect()
    }

    /// Starts the internal listener other replicas stream this one's fetches from, serving
    /// `endpoint` ([`crate::Fetcher::stream_between_replicas`]). It stops at shutdown once
    /// this replica's fetches are done, after the client listeners. Returns its bound address.
    ///
    /// # Errors
    ///
    /// If its address cannot be bound, its TLS files cannot be loaded, or it was started
    /// already.
    pub fn start_internal(&self, endpoint: Endpoint) -> Result<SocketAddr, StartError> {
        self.start_internal_from(endpoint, Inherited::none(self.reuse_port))
    }

    /// [`Server::start_internal`] on the socket in `inherited` bound to its address, if there
    /// is one, else on one bound as there. A caller that must know the port before the endpoint
    /// names it (other replicas dial the address it advertises) binds the socket first and
    /// hands it over, so no other process can take the port in between.
    ///
    /// # Errors
    ///
    /// As [`Server::start_internal`].
    pub fn start_internal_from(
        &self,
        endpoint: Endpoint,
        mut inherited: Inherited,
    ) -> Result<SocketAddr, StartError> {
        let address = endpoint.settings.address;
        let settings = Settings::internal(&endpoint.settings).map_err(StartError::Tls)?;
        let socket = bind(address, false, &mut inherited)?;
        let running = Running::start(
            socket,
            address,
            settings::Listener::new(address).max_connections,
            settings,
            Arc::new(endpoint),
            self.workers.clone(),
        )
        .map_err(|source| StartError::Bind { address, source })?;
        let local = running.local;
        self.internal
            .set(running)
            .map_err(|_| StartError::Tls("the internal listener is running already".to_owned()))?;
        Ok(local)
    }

    /// The internal listener's bound address, if it runs.
    #[must_use]
    pub fn internal_address(&self) -> Option<SocketAddr> {
        self.internal.get().map(|running| running.local)
    }

    /// The admin listener's bound address.
    #[must_use]
    pub fn admin_address(&self) -> SocketAddr {
        self.admin.local
    }

    /// The health the probes report.
    #[must_use]
    pub fn health(&self) -> &Arc<Health> {
        &self.health
    }

    /// Lets the admin listener's `/purge` drop entries with `purger` (the evictor's). Until it
    /// is set, `/purge` answers 503. Set once; a later call is ignored.
    pub fn set_purger(&self, purger: crate::evict::Purger) {
        self.admin_service.set_purger(purger);
    }

    /// Lets the admin listener's `/log-level` change `level` (the process's). Until it is set,
    /// `/log-level` answers 503. Set once; a later call is ignored.
    pub fn set_log_level(&self, level: Arc<crate::log_level::LogLevel>) {
        self.admin_service.set_log_level(level);
    }

    /// Applies a reloaded configuration. Everything new is prepared first (certificates read,
    /// new addresses bound); if any of it fails, nothing changes. Then, at once: the route table
    /// is swapped, so every request from then on is routed by the new one; listeners whose
    /// address is unchanged keep their socket and open connections and take the new settings for
    /// connections they accept from now on; new addresses start; removed ones stop accepting and
    /// drain within `grace` in the background.
    ///
    /// A changed `max_connections` on a kept listener, and any change to `[admin]`, need a
    /// restart; they are listed in [`Reloaded::needs_restart`]. With `[admin]` unchanged, the
    /// admin listener takes `admin_auth`, the same schemes rebuilt (so a rotated secret applies).
    ///
    /// # Errors
    ///
    /// The first listener that cannot be bound or whose TLS files cannot be loaded.
    pub async fn reload(
        &self,
        listeners: Vec<settings::Listener>,
        admin: &settings::Admin,
        admin_auth: Vec<Arc<dyn AuthScheme>>,
        routes: RouteTable,
        grace: Duration,
    ) -> Result<Reloaded, StartError> {
        let mut running = self.listeners.lock().await;
        let mut prepared = Vec::new();
        for listener in &listeners {
            prepared.push((
                listener,
                Settings::client(listener, &self.certificates, &routes).map_err(StartError::Tls)?,
            ));
        }
        let mut sockets = Vec::new();
        for (listener, _) in &prepared {
            if !running.iter().any(|r| r.configured == listener.address) {
                let socket = bind(
                    listener.address,
                    listener.ipv6_only,
                    &mut Inherited::none(self.reuse_port),
                )?;
                sockets.push((listener.address, socket));
            }
        }
        let mut report = Reloaded::default();
        if admin == &self.admin_configured {
            self.admin_service.set_auth(admin_auth);
        } else {
            report
                .needs_restart
                .push("[admin] changed: the admin listener keeps its old settings".to_owned());
        }
        if routes.docs().openapi != self.admin_service.docs().openapi {
            report.needs_restart.push(
                "[docs] openapi changed: the client listeners follow it now, the admin listener \
                 on a restart"
                    .to_owned(),
            );
        }
        *self
            .routes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(routes);
        let mut next = Vec::new();
        for (listener, settings) in prepared {
            if let Some(index) = running
                .iter()
                .position(|r| r.configured == listener.address)
            {
                let kept = running.swap_remove(index);
                kept.update(settings);
                if kept.ipv6_only != listener.ipv6_only {
                    report.needs_restart.push(format!(
                        "listener {}: ipv6_only stays {}",
                        listener.address, kept.ipv6_only
                    ));
                }
                if kept.max_connections != listener.max_connections {
                    report.needs_restart.push(format!(
                        "listener {}: max_connections stays {}",
                        listener.address, kept.max_connections
                    ));
                }
                report.kept.push(listener.address);
                next.push(kept);
            } else if let Some(index) = sockets
                .iter()
                .position(|(address, _)| *address == listener.address)
            {
                let (_, socket) = sockets.swap_remove(index);
                let mut started = Running::start(
                    socket,
                    listener.address,
                    listener.max_connections,
                    settings,
                    Arc::clone(&self.router) as _,
                    self.workers.clone(),
                )
                .map_err(|source| StartError::Bind {
                    address: listener.address,
                    source,
                })?;
                started.ipv6_only = listener.ipv6_only;
                report.added.push(listener.address);
                next.push(started);
            }
        }
        for removed in running.drain(..) {
            report.removed.push(removed.configured);
            tokio::spawn(async move {
                let cut = removed.stop(grace).await;
                if cut > 0 {
                    warn!(address = %removed.configured, cut, "removed listener: connections cut after the grace period");
                }
            });
        }
        *running = next;
        Ok(report)
    }

    /// Shuts down: readiness drops, every client listener stops accepting and its connections
    /// finish their requests; then the handler's own work (fetches whose clients have left or
    /// have every byte) runs to its commits; all of it within `grace`. Whatever is left then is
    /// cut and stopped. The internal listener serves other replicas until then, and finishes
    /// its streams within what is left of `grace` (at least a second); the admin listener stops
    /// last, so probes see the whole drain.
    pub async fn shutdown(self, grace: Duration) -> Drained {
        let deadline = tokio::time::Instant::now() + grace;
        self.health.set_draining();
        let running = std::mem::take(&mut *self.listeners.lock().await);
        for listener in &running {
            listener.drain();
        }
        let handler = Arc::clone(&self.router.handler);
        let drained = tokio::time::timeout(grace, async {
            for listener in &running {
                listener.idle().await;
            }
            // No connection is left to start new work: wait for what is still running.
            handler.idle().await;
        })
        .await;
        let mut cut = 0;
        let mut stopped = 0;
        if drained.is_err() {
            for listener in &running {
                cut += listener.stop(Duration::ZERO).await;
            }
            stopped = handler.abort().await;
        }
        if let Some(internal) = self.internal.get() {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            cut += internal.stop(left.max(Duration::from_secs(1))).await;
        }
        self.admin.stop(Duration::from_secs(1)).await;
        // Nothing is left that a client waits for: what still runs on a worker is dropped.
        if let Some(workers) = self.workers.clone() {
            let _ = tokio::task::spawn_blocking(move || workers.stop()).await;
        }
        Drained { cut, stopped }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use socket2::Domain;

    use super::{open, tcp_socket};

    #[test]
    fn the_ipv6_wildcard_falls_back_to_ipv4_on_a_host_without_ipv6() {
        // As socket(2) answers with IPv6 turned off in the kernel (ipv6.disable=1).
        let no_ipv6 = |domain: Domain| {
            if domain == Domain::IPV6 {
                Err(std::io::Error::from_raw_os_error(
                    rustix::io::Errno::AFNOSUPPORT.raw_os_error(),
                ))
            } else {
                tcp_socket(domain)
            }
        };
        let any6: SocketAddr = "[::]:0".parse().unwrap();
        let socket = open(any6, false, false, no_ipv6).unwrap();
        assert!(socket.local_addr().unwrap().ip().is_unspecified());
        assert!(socket.local_addr().unwrap().is_ipv4());
        // Not for an IPv6-only listener, nor a particular address: those need IPv6.
        assert!(open(any6, true, false, no_ipv6).is_err());
        assert!(open("[2001:db8::1]:0".parse().unwrap(), false, false, no_ipv6).is_err());
    }
}
