//! `cachedaddy serve` as a process: the runtime and logging, the signals it answers, a
//! handover to or from another process, and its life in order (start, hand over, serve, reload
//! on SIGHUP, drain).

use std::future::poll_fn;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use cachedaddy::config::{self, Loaded, LogFormat};
use cachedaddy::handover::{self, Control, HandoverError, Takeover};
use cachedaddy::notify::Notifier;
use cachedaddy::registry::Registry;
use cachedaddy::{logging, serve};
use cachedaddy_core::{Inherited, Server, Telemetry};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tracing::{error, info, warn};

use crate::reload::{Running, reload, serving};
use crate::startup::{Started, start};
use crate::{Logs, load};

pub(super) fn serve(
    path: &Path,
    log_format: Option<LogFormat>,
    log_level: Option<String>,
    take_over: bool,
) -> ExitCode {
    // Socket activation changes the environment, so it is read before any thread starts; an
    // error is reported once logging is up.
    let inherited = Inherited::from_env();
    let notifier = Notifier::from_env();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("cannot start the runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    // The runtime is dropped when this returns, which waits for blocking work still running: a
    // store a stopped startup was opening finishes opening and is closed.
    runtime.block_on(async {
        // First, as soon as the runtime can take them: until then a signal's default action ends
        // the process. From here on SIGTERM and SIGINT stop it cleanly at any point.
        let signals = match Signals::new() {
            Ok(signals) => signals,
            Err(error) => {
                eprintln!("cannot watch signals: {error}");
                return ExitCode::FAILURE;
            }
        };
        let registry = Registry::compiled_in();
        // Logging starts once the configuration says how; until then, errors go to stderr.
        let loaded = match load(path, &registry) {
            Ok(loaded) => loaded,
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        };
        let log = &loaded.config.log;
        let telemetry = Telemetry::new();
        let exporters = !loaded.config.exporter.is_empty();
        // `flush` is held to the end: dropping it writes the lines still buffered.
        let (level, flush) = match logging::init(
            log_format.unwrap_or(log.format),
            log_level.as_deref().unwrap_or(&log.level),
            log.access,
            &telemetry,
            exporters,
            log.overflow,
        ) {
            Ok(level) => level,
            Err(error) => {
                eprintln!("cannot start logging: {error}");
                return ExitCode::FAILURE;
            }
        };
        let logs = Logs {
            level,
            cli: log_level,
            dropped: flush.as_ref().map(logging::Flush::dropped),
        };
        let inherited = match inherited {
            Ok(inherited) => inherited,
            Err(error) => {
                error!(%error, "cannot use the sockets systemd passed");
                return ExitCode::FAILURE;
            }
        };
        let notifier = notifier.unwrap_or_else(|error| {
            warn!(%error, "cannot tell systemd the service's state");
            Notifier::default()
        });
        run(
            path, &registry, loaded, inherited, signals, notifier, telemetry, &logs, take_over,
        )
        .await
    })
}

/// What [`wait`] returns when a handover asks this process to drain.
const HANDED_OVER: &str = "handover";

/// SIGTERM, SIGINT and SIGHUP, caught from the start of [`serve`] to its end.
struct Signals {
    terminate: Signal,
    interrupt: Signal,
    hangup: Signal,
}

impl Signals {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    /// Waits for the next of them and names it.
    async fn next(&mut self) -> &'static str {
        poll_fn(|cx| {
            if self.terminate.poll_recv(cx).is_ready() {
                Poll::Ready("SIGTERM")
            } else if self.interrupt.poll_recv(cx).is_ready() {
                Poll::Ready("SIGINT")
            } else if self.hangup.poll_recv(cx).is_ready() {
                Poll::Ready("SIGHUP")
            } else {
                Poll::Pending
            }
        })
        .await
    }
}

/// A handover in progress or possible: `[handover]` set.
struct Handover {
    settings: config::Handover,
    /// This process's control socket.
    control: Arc<Control>,
    /// Taking over from the process serving now (`serve --handover`), until it drains.
    takeover: Option<Takeover>,
}

/// Prepares `[handover]`: warns if queued connections would be reset, binds this process's
/// control socket and, with `take_over`, asks the serving process to release its store. `None`
/// without `[handover]`; the exit code if the process should stop (logged).
async fn prepare_handover(
    config: &config::Config,
    take_over: bool,
    signals: &mut Signals,
) -> Result<Option<Handover>, ExitCode> {
    let Some(settings) = config.handover.clone() else {
        if take_over {
            error!("--handover needs `[handover] socket` in the configuration");
            return Err(ExitCode::FAILURE);
        }
        return Ok(None);
    };
    if let Some(warning) = handover::check_migration() {
        warn!("{warning}");
    }
    let bound = if take_over {
        Control::bind_beside(&settings.socket).map_err(HandoverError::from)
    } else {
        Control::bind(&settings.socket).await
    };
    let control = match bound {
        Ok(control) => Arc::new(control),
        Err(error) => {
            error!(%error, "cannot start");
            return Err(ExitCode::FAILURE);
        }
    };
    let mut asked = None;
    if take_over {
        info!(socket = %settings.socket.display(), "taking over from the serving process");
        let asking = handover::take_over(&settings.socket, settings.timeout.0);
        let taken = tokio::select! {
            taken = asking => taken,
            signal = signals.next() => {
                info!(signal, "stopping before taking over");
                control.remove();
                return Err(ExitCode::SUCCESS);
            }
        };
        match taken {
            Ok(taken) => asked = Some(taken),
            Err(error) => {
                error!(%error, "cannot take over");
                control.remove();
                return Err(ExitCode::FAILURE);
            }
        }
    }
    Ok(Some(Handover {
        settings,
        control,
        takeover: asked,
    }))
}

/// Resolves if the serving process gives up on this one taking over; never without one.
async fn aborted(takeover: Option<&mut Takeover>) {
    match takeover {
        Some(takeover) => takeover.aborted().await,
        None => std::future::pending().await,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "what serve sets up before the configuration is read, passed on once"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the process's life in order: start, hand over, serve, drain"
)]
async fn run(
    path: &Path,
    registry: &Registry,
    loaded: Loaded,
    inherited: Inherited,
    mut signals: Signals,
    notifier: Notifier,
    telemetry: Telemetry,
    logs: &Logs,
    take_over: bool,
) -> ExitCode {
    let Loaded {
        config,
        plugins,
        warnings,
    } = loaded;
    info!(version = env!("CARGO_PKG_VERSION"), config = %path.display(), "starting");
    // Before any client is built: each takes it then.
    cachedaddy_tls::set_outbound(config.outbound.key_exchange);
    info!(
        key_exchange = %config.outbound.key_exchange,
        "outbound TLS: {}",
        match config.outbound.key_exchange {
            cachedaddy_tls::KeyExchange::PqOnly =>
                "X25519MLKEM768 only; a server without it is refused",
            cachedaddy_tls::KeyExchange::PqFirst =>
                "X25519MLKEM768 first; a server without it gets a classical group, counted and warned of",
        }
    );
    // Probed now, so the first TLS connection does not wait for it; while it is unavailable, a
    // reload probes again (the docs, *Kernel TLS*).
    info!(
        "kernel TLS: {}",
        cachedaddy_tls::kernel::summary(cachedaddy_tls::kernel::support())
    );
    for warning in warnings {
        warn!(key = warning.key, "{}", warning.message);
    }
    notifier.status("starting");
    let notifier = Arc::new(notifier);
    if let Some(interval) = notifier.watchdog() {
        let notifier = Arc::clone(&notifier);
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(interval);
            loop {
                ticks.tick().await;
                notifier.watchdog_ping();
            }
        });
    }
    let mut handover = match prepare_handover(&config, take_over, &mut signals).await {
        Ok(handover) => handover,
        Err(code) => return code,
    };
    // SIGTERM or SIGINT stops the startup where it is: it is dropped, so what it has opened
    // closes. A SIGHUP is kept for once it has started, as the files it asks to read again may
    // have changed after the startup read them.
    let mut startup = Box::pin(start(&config, plugins, inherited, &telemetry, take_over));
    let mut reload_pending = false;
    let started = loop {
        let signal = tokio::select! {
            started = &mut startup => {
                let Some(started) = started else {
                    // Taking over: the serving process hears this one end and serves on.
                    if let Some(handover) = &handover {
                        handover.control.remove();
                    }
                    return ExitCode::FAILURE;
                };
                break started;
            }
            () = aborted(handover.as_mut().and_then(|h| h.takeover.as_mut())) => {
                error!("the serving process gave up waiting for this one to start, and serves on; stopping");
                drop(startup);
                if let Some(handover) = &handover {
                    handover.control.remove();
                }
                return ExitCode::FAILURE;
            }
            signal = signals.next() => signal,
        };
        if signal == "SIGHUP" {
            if !reload_pending {
                info!("SIGHUP during startup: the configuration is loaded again once started");
            }
            reload_pending = true;
        } else {
            info!(signal, "stopping during startup: closing what is open");
            notifier.stopping(&format!("{signal} during startup: closing what is open"));
            drop(startup);
            if let Some(handover) = &handover {
                handover.control.remove();
            }
            info!("stopped");
            return ExitCode::SUCCESS;
        }
    };
    let Started {
        instances,
        acme,
        fetcher,
        evictor,
        limits,
        server,
        metrics,
        stats,
        store,
    } = started;
    server.set_log_level(Arc::clone(&logs.level));
    if let Some(dropped) = logs.dropped.clone() {
        metrics.observe_log_dropped(move || dropped.count());
    }
    // Taking over: the old process drains now; if it gave up instead, this one stops.
    let mut stop = None;
    if let Some(handover) = &mut handover
        && let Some(takeover) = handover.takeover.take()
    {
        match takeover.drain(handover.settings.timeout.0).await {
            Ok(drained) => {
                match drained {
                    handover::Drained::Draining => {
                        info!("taken over: the old process drains; this one serves");
                    }
                    handover::Drained::Gone => {
                        warn!("taken over: the old process had already gone; this one serves");
                    }
                }
                match Arc::get_mut(&mut handover.control).map(Control::install) {
                    Some(Ok(())) => {}
                    Some(Err(error)) => {
                        warn!(%error, "cannot move the control socket into place: a later handover cannot find this process");
                    }
                    None => unreachable!("the control socket is not shared before serving"),
                }
            }
            Err(error) => {
                error!(%error, "the handover failed; stopping");
                stop = Some("handover failed");
            }
        }
    }
    // Serves handovers from now on: one that asks this process to drain stops it.
    let (handed_over, mut handed_over_rx) = tokio::sync::mpsc::channel(1);
    let control_task = match (&handover, store) {
        (Some(handover), Some(store)) if stop.is_none() => {
            let control = Arc::clone(&handover.control);
            let timeout = handover.settings.timeout.0;
            Some(tokio::spawn(async move {
                control.serve(&store, timeout).await;
                let _ = handed_over.send(()).await;
            }))
        }
        _ => None,
    };
    // In the background: serving starts at once (R39).
    evictor.spawn();
    evictor.spawn_reconcile();
    stats.spawn();
    info!(
        caches = instances.caches.len(),
        "running; waiting for SIGTERM or SIGINT"
    );
    notifier.ready(&serving(instances.caches.len()));
    let mut grace = config.shutdown.grace.0;
    let running = Running {
        server: &server,
        evictor: &evictor,
        limits: &limits,
        stats: &stats,
        started: &config,
        notifier: &notifier,
        logs,
    };
    let signal = match stop {
        Some(reason) => reason,
        None => {
            wait(
                path,
                registry,
                &running,
                &mut signals,
                &mut handed_over_rx,
                reload_pending,
                &mut grace,
            )
            .await
        }
    };
    // No handover once draining. The socket goes, unless this drain is a handover's: the process
    // taking over renames its own over the path now, and removing it here could race that rename
    // (seen on the test VMs: the path gone after a handover) and remove the new process's.
    if let Some(task) = control_task {
        task.abort();
    }
    if let Some(handover) = &handover
        && signal != HANDED_OVER
    {
        handover.control.remove();
    }
    info!(signal, grace = ?grace, "stopping: draining in-flight requests");
    let stopping = tokio::time::Instant::now();
    notifier.stopping(&format!(
        "{signal}: draining in-flight requests (grace {grace:?})"
    ));
    drain(server, grace).await;
    acme.shutdown().await;
    evictor.shutdown().await;
    drop(evictor);
    // The last requests' and evictions' counts go to the metadata store before it closes.
    stats.shutdown().await;
    drop(stats);
    // The last touches go to the metadata store before it closes.
    fetcher.shutdown().await;
    drop(fetcher);
    drop(instances);
    serve::flush(&telemetry, &metrics, stopping + grace).await;
    info!("stopped");
    if stop.is_some() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Drains the server within `grace` (see [`Server::shutdown`]) and says what it had to cut.
async fn drain(server: Server, grace: Duration) {
    let drained = server.shutdown(grace).await;
    if drained.cut > 0 {
        warn!(cut = drained.cut, "connections cut after the grace period");
    }
    if drained.stopped > 0 {
        warn!(
            stopped = drained.stopped,
            "fetches stopped after the grace period; nothing of them is stored"
        );
    }
}

/// Waits for SIGTERM or SIGINT, or a handover that asks this process to drain (`handed_over`),
/// and names it. On SIGHUP, loads the configuration again and, if it is valid, applies it (see
/// [`reload`]); a bad one is rejected and the running one stays. With `reload_pending` (a SIGHUP
/// came during startup), does that once first.
async fn wait(
    path: &Path,
    registry: &Registry,
    running: &Running<'_>,
    signals: &mut Signals,
    handed_over: &mut tokio::sync::mpsc::Receiver<()>,
    mut reload_pending: bool,
    grace: &mut Duration,
) -> &'static str {
    loop {
        if !std::mem::take(&mut reload_pending) {
            let received = tokio::select! {
                received = signals.next() => received,
                // `None`: no handover serves (none configured, or it stopped).
                Some(()) = handed_over.recv() => HANDED_OVER,
            };
            if received != "SIGHUP" {
                return received;
            }
        }
        running
            .notifier
            .reloading("SIGHUP: reloading the configuration");
        // A `tls` module loaded since startup is found, and used from the next connection on
        // (the docs, *Kernel TLS*); with kernel TLS found already, nothing is probed.
        if let Some(found) = cachedaddy_tls::kernel::probe_again() {
            info!(
                "kernel TLS, probed again on reload: {}",
                cachedaddy_tls::kernel::summary(found)
            );
        }
        let applied = match load(path, registry) {
            Ok(loaded) => reload(running, loaded, grace).await,
            Err(error) => {
                error!(%error, "SIGHUP: reload rejected; the running configuration stays");
                None
            }
        };
        // systemd's reload succeeds either way; the status says which it was.
        running.notifier.ready(&match applied {
            Some(caches) => format!("{}; configuration reloaded", serving(caches)),
            None => "reload rejected (see the log); the running configuration stays".to_owned(),
        });
    }
}
