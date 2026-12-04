//! The `cachedaddy` command line.

mod meta;

use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use cachedaddy::config::{self, Instances, Loaded, LogFormat};
use cachedaddy::handover::{self, Control, HandoverError, Releasable, Takeover};
use cachedaddy::notify::Notifier;
use cachedaddy::registry::Registry;
use cachedaddy::{banner, logging, serve};
use cachedaddy_api::{CacheName, MetadataStore, Protocol};
use cachedaddy_core::evict::{Limits, built_in};
use cachedaddy_core::log_level::LogLevel;
use cachedaddy_core::{
    Evictor, Fetcher, Inherited, Metrics, Options, Server, Stats, SystemClock, Telemetry,
    connection_memory,
};
use clap::{Parser, Subcommand};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tracing::{error, info, warn};

#[derive(Debug, Parser)]
#[command(name = "cachedaddy", about = "An all-in-one, modular download cache")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Load the configuration and serve until SIGTERM or SIGINT.
    Serve {
        /// The configuration file.
        #[arg(long)]
        config: PathBuf,
        /// The log format, overriding `log.format`.
        #[arg(long, value_enum)]
        log_format: Option<LogFormat>,
        /// The log level, overriding `log.level` (also on a reload): `debug`, `info`, `warning`
        /// (or `warn`), `error`, `trace`, or `tracing` filter directives.
        #[arg(long, value_parser = log_level_arg)]
        log_level: Option<String>,
        /// Take over from the process serving with this configuration's `[handover] socket`:
        /// it drains once this one is ready (Linux).
        #[arg(long)]
        handover: bool,
    },
    /// Validate the configuration and print it resolved: defaults filled in, environment
    /// overrides applied, secrets redacted.
    CheckConfig {
        /// The configuration file.
        #[arg(long)]
        config: PathBuf,
    },
    /// Print the version.
    Version,
    /// Hash a client password for a `static` auth principal's `password_hash`: reads one line
    /// from standard input (the password, without its newline) and prints an Argon2id PHC string.
    #[cfg(feature = "auth-static")]
    HashPassword,
    /// Make a client token for a `static` auth principal: prints a random token on the first
    /// line, for the client, and its SHA-256 on the second, for `token_sha256`.
    #[cfg(feature = "auth-static")]
    NewToken,
    /// Move the metadata store through the portable dump (offline: stop the server first).
    Meta {
        #[command(subcommand)]
        command: MetaCommand,
    },
}

#[derive(Debug, Subcommand)]
enum MetaCommand {
    /// Write the metadata store named by `[metadata]` as a dump. Never overwrites a file.
    Export {
        /// The configuration file.
        #[arg(long)]
        config: PathBuf,
        /// The dump to write; `-` or absent is standard output.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Read a dump into a new metadata store at the path `[metadata]` names. Never overwrites a
    /// store.
    Import {
        /// The configuration file.
        #[arg(long)]
        config: PathBuf,
        /// The dump to read; `-` is standard input.
        #[arg(long)]
        input: PathBuf,
    },
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Serve {
            config,
            log_format,
            log_level,
            handover,
        } => serve(&config, log_format, log_level, handover),
        Command::CheckConfig { config } => check_config(&config),
        Command::Meta { command } => meta_command(command),
        Command::Version => {
            println!("{}", banner());
            ExitCode::SUCCESS
        }
        #[cfg(feature = "auth-static")]
        Command::HashPassword => hash_password(),
        #[cfg(feature = "auth-static")]
        Command::NewToken => match cachedaddy_auth_static::new_token() {
            Ok((token, digest)) => {
                println!("{token}\n{digest}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("cannot make a token: {error}");
                ExitCode::FAILURE
            }
        },
    }
}

/// `hash-password`: one line from standard input, hashed.
#[cfg(feature = "auth-static")]
fn hash_password() -> ExitCode {
    let mut line = String::new();
    if let Err(error) = std::io::stdin().read_line(&mut line) {
        eprintln!("cannot read the password: {error}");
        return ExitCode::FAILURE;
    }
    let password = line.strip_suffix('\n').map_or(line.as_str(), |rest| {
        rest.strip_suffix('\r').unwrap_or(rest)
    });
    if password.is_empty() {
        eprintln!(
            "no password: write it on standard input, e.g. `cachedaddy hash-password < file`"
        );
        return ExitCode::FAILURE;
    }
    match cachedaddy_auth_static::hash_password(password) {
        Ok(hash) => {
            println!("{hash}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cannot hash the password: {error}");
            ExitCode::FAILURE
        }
    }
}

fn meta_command(command: MetaCommand) -> ExitCode {
    let (config, import, target) = match command {
        MetaCommand::Export { config, output } => {
            (config, false, meta::Target::from_arg(output.as_deref()))
        }
        MetaCommand::Import { config, input } => {
            (config, true, meta::Target::from_arg(Some(&input)))
        }
    };
    let loaded = match load(&config, &Registry::compiled_in()) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let backend = &loaded.config.metadata;
    let (done, result) = if import {
        ("imported", meta::import_from(backend, &target))
    } else {
        ("exported", meta::export_to(backend, &target))
    };
    match result {
        Ok(counts) => {
            // Standard error: an export's standard output is the dump.
            eprintln!(
                "{done} {} blobs, {} entries, {} state documents and {} stats rows",
                counts.blobs, counts.entries, counts.state, counts.stats
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "cannot {}: {error}",
                if import { "import" } else { "export" }
            );
            ExitCode::FAILURE
        }
    }
}

fn load(path: &Path, registry: &Registry) -> Result<Loaded, config::LoadError> {
    config::load(path, std::env::vars_os(), registry)
}

fn check_config(path: &Path) -> ExitCode {
    let loaded = match load(path, &Registry::compiled_in()) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    // Standard error, so standard output stays the configuration.
    for warning in &loaded.warnings {
        eprintln!("warning: {warning}");
    }
    match config::render(&loaded.config) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cannot print the configuration: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `serve --log-level`: a level, checked as `[log] level` is.
fn log_level_arg(level: &str) -> Result<String, String> {
    cachedaddy_core::log_level::filter(level).map(|_| level.to_owned())
}

/// The log level the process runs at, and `serve --log-level`, which wins over `[log] level`
/// whenever it is read.
struct Logs {
    level: Arc<LogLevel>,
    cli: Option<String>,
}

impl Logs {
    /// The level to log at when the configuration says `configured`.
    fn wanted<'a>(&'a self, configured: &'a str) -> &'a str {
        self.cli.as_deref().unwrap_or(configured)
    }
}

fn serve(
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
        // `_flush` is held to the end: dropping it writes the lines still buffered.
        let (level, _flush) = match logging::init(
            log_format.unwrap_or(log.format),
            log_level.as_deref().unwrap_or(&log.level),
            log.access,
            &telemetry,
            exporters,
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

/// What a startup built: what serves, and what stops with it.
struct Started {
    instances: Instances,
    acme: cachedaddy_acme::Manager,
    fetcher: Arc<Fetcher>,
    evictor: Evictor,
    limits: Limits,
    server: Server,
    metrics: Arc<Metrics>,
    stats: Arc<Stats>,
    /// The metadata store a handover releases, with `[handover]`.
    store: Option<handover::Store>,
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

/// Opens the stores, builds every plugin and starts the server; `None` (logged) if any of it
/// fails.
async fn start(
    config: &config::Config,
    plugins: config::Plugins,
    inherited: Inherited,
    telemetry: &Telemetry,
    take_over: bool,
) -> Option<Started> {
    let (instances, store, inherited) = build(config, plugins, inherited, take_over).await?;
    info!(r#type = config.blob.type_name, "blob store ready");
    info!(r#type = config.metadata.type_name, "metadata store ready");
    info!(r#type = config.coordination.type_name, "coordinator ready");
    let metrics = match serve::telemetry(telemetry, config, &instances.exporters) {
        Ok(metrics) => metrics,
        Err(error) => {
            error!(%error, "cannot start metrics");
            return None;
        }
    };
    let mut spec = match serve::spec(
        config,
        &instances.caches,
        &instances.validators,
        &instances.auth,
    ) {
        Ok(spec) => spec,
        Err(error) => {
            error!(%error, "cannot route the caches");
            return None;
        }
    };
    let acme = acme(config, &instances, &metrics).await?;
    spec.certificates = acme.certificates();
    let fetcher = match Fetcher::new(
        Arc::clone(&instances.blob),
        Arc::clone(&instances.metadata),
        Arc::clone(&instances.coordinator),
        &metrics,
        Options {
            spool: config.spool.path.clone(),
            memory: config.limits.memory.0,
            // The stats accumulator's bound too (R28): `max_groups` rows a cache, at most.
            set_aside: connection_memory(&config.listener)
                + cachedaddy_core::stats::memory_bound(&config.stats, config.cache.len()),
            touch_interval: config.touches.interval.0,
            upstream_roots: None,
        },
    ) {
        Ok(fetcher) => Arc::new(fetcher),
        Err(error) => {
            error!(%error, "cannot start");
            return None;
        }
    };
    let (evictor, limits) = evictor(config, &instances.caches, &fetcher, &metrics).await?;
    let stats = Stats::new(
        &metrics,
        Arc::clone(&instances.metadata),
        config.stats.clone(),
        serve::eviction_caches(config),
        Arc::new(SystemClock),
    );
    let server = match Server::start(
        spec,
        Arc::clone(&fetcher) as _,
        Arc::clone(&metrics),
        inherited,
    ) {
        Ok(server) => server,
        Err(error) => {
            error!(%error, "cannot start");
            return None;
        }
    };
    if let Some(settings) = &config.internal {
        internal(settings, &fetcher, &server)?;
    }
    server.health().probe_blob(Arc::clone(&instances.blob));
    server.set_purger(evictor.purger());
    for address in server.addresses().await {
        info!(%address, "listening");
    }
    info!(
        address = %server.admin_address(),
        openapi = config.docs.openapi,
        "admin listener serving /livez, /readyz, /startupz, /metrics, /stats, /stats/top, /purge, \
         and with openapi /openapi.json and /openapi"
    );
    Some(Started {
        instances,
        acme,
        fetcher,
        evictor,
        limits,
        server,
        metrics,
        stats,
        store,
    })
}

/// Builds every plugin. With `[handover]`, the metadata store is one a handover can release
/// (returned with what opens it again; taking over, opening it waits while the old process's
/// last calls still hold it), and listeners share their ports. `None` (logged) if any of it fails.
async fn build(
    config: &config::Config,
    plugins: config::Plugins,
    inherited: Inherited,
    take_over: bool,
) -> Option<(Instances, Option<handover::Store>, Inherited)> {
    let (built, store, inherited) = match &config.handover {
        None => (plugins.build().await, None, inherited),
        Some(settings) => {
            let reopen = handover::opener(plugins.metadata_section.clone());
            let patience = if take_over {
                settings.timeout.0
            } else {
                Duration::ZERO
            };
            let metadata = match handover::open(&reopen, patience).await {
                Ok(metadata) => metadata,
                Err(error) => {
                    error!(%error, section = "metadata", "cannot start");
                    return None;
                }
            };
            let releasable = Arc::new(Releasable::new(metadata));
            let built = plugins
                .build_using(Arc::clone(&releasable) as Arc<dyn MetadataStore>)
                .await;
            let store = handover::Store {
                releasable,
                opener: reopen,
            };
            (built, Some(store), inherited.sharing_ports())
        }
    };
    match built {
        Ok(instances) => Some((instances, store, inherited)),
        Err(error) => {
            error!(%error, "cannot start");
            None
        }
    }
}

/// Streams between replicas: the fetcher streams other replicas' fetches, and the internal
/// listener serves this one's; `None` (logged) if it cannot start. Called once the client
/// listeners run, before startup is reported to systemd.
fn internal(settings: &config::Internal, fetcher: &Fetcher, server: &Server) -> Option<()> {
    let started = match fetcher.stream_between_replicas(settings) {
        Ok(endpoint) => server.start_internal(endpoint).map_err(|e| e.to_string()),
        Err(error) => Err(error),
    };
    match started {
        Ok(address) => {
            info!(%address, owner = settings.owner(), "internal listener serving other replicas");
            Some(())
        }
        Err(error) => {
            error!(%error, "cannot stream between replicas");
            None
        }
    }
}

/// ACME for `config`'s certificates (see [`serve::acme`]); `None` (logged) if it cannot start.
async fn acme(
    config: &config::Config,
    instances: &config::Instances,
    metrics: &Metrics,
) -> Option<cachedaddy_acme::Manager> {
    serve::acme(config, instances, metrics)
        .await
        .map_err(|error| error!(%error, "cannot start ACME"))
        .ok()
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

/// The evictor for `config`, not started yet, and the limits it enforces; `None` (logged) if
/// its policies cannot be built.
async fn evictor(
    config: &config::Config,
    protocols: &[(CacheName, Arc<dyn Protocol>)],
    fetcher: &Fetcher,
    metrics: &Metrics,
) -> Option<(Evictor, Limits)> {
    let limits = serve::eviction_limits(config, protocols);
    let policies = match built_in(&limits).await {
        Ok(policies) => policies,
        Err(error) => {
            error!(%error, "cannot start eviction");
            return None;
        }
    };
    let evictor = Evictor::new(
        fetcher,
        metrics,
        config.eviction,
        policies,
        serve::eviction_caches(config),
    );
    Some((evictor, limits))
}

/// What a reload changes.
struct Running<'a> {
    server: &'a Server,
    evictor: &'a Evictor,
    /// The eviction limits started with: `[limits]` and `[eviction]` need a restart.
    limits: &'a Limits,
    /// The stats history, which follows the caches; `[stats]` needs a restart.
    stats: &'a Stats,
    /// The configuration started with, whose restart-only sections stay in force.
    started: &'a config::Config,
    notifier: &'a Notifier,
    /// The log level, which a reload's `[log] level` changes.
    logs: &'a Logs,
}

/// The status line while serving.
fn serving(caches: usize) -> String {
    match caches {
        1 => "serving 1 cache".to_owned(),
        _ => format!("serving {caches} caches"),
    }
}

/// Applies a reloaded configuration: the caches' protocols are built anew and the route table
/// swapped; listeners follow (see [`Server::reload`]); the shutdown grace period is taken; the
/// caches' own eviction limits (`max_size`, `max_idle`) apply, and `[log] level` (unless
/// `serve --log-level` set it). The rest (the log format, `[limits]`,
/// `[eviction]`, storage, exporters, `[admin]`) needs a restart.
/// Returns the number of caches if it was applied, `None` (logged) if it was rejected.
async fn reload(running: &Running<'_>, loaded: Loaded, grace: &mut Duration) -> Option<usize> {
    let server = running.server;
    let Loaded {
        config,
        plugins,
        warnings,
    } = loaded;
    for warning in warnings {
        warn!(key = warning.key, "SIGHUP: {}", warning.message);
    }
    let protocols = match config::build_caches(plugins.caches).await {
        Ok(protocols) => protocols,
        Err(error) => {
            error!(%error, "SIGHUP: reload rejected; the running configuration stays");
            return None;
        }
    };
    let validators = match config::build_validators(plugins.validators).await {
        Ok(validators) => validators,
        Err(error) => {
            error!(%error, "SIGHUP: reload rejected; the running configuration stays");
            return None;
        }
    };
    let schemes = match config::build_auth(plugins.auth).await {
        Ok(schemes) => schemes,
        Err(error) => {
            error!(%error, "SIGHUP: reload rejected; the running configuration stays");
            return None;
        }
    };
    let spec = match serve::spec(&config, &protocols, &validators, &schemes) {
        Ok(spec) => spec,
        Err(error) => {
            error!(%error, "SIGHUP: reload rejected; the running configuration stays");
            return None;
        }
    };
    let caches = spec.routes.len();
    match server
        .reload(
            spec.listeners,
            &spec.admin,
            spec.admin_auth,
            spec.routes,
            *grace,
        )
        .await
    {
        Ok(reloaded) => {
            *grace = config.shutdown.grace.0;
            let limits = Limits {
                max_size: running.limits.max_size,
                low_water: running.limits.low_water,
                ..serve::eviction_limits(&config, &protocols)
            };
            match built_in(&limits).await {
                Ok(policies) => running
                    .evictor
                    .reconfigure(policies, serve::eviction_caches(&config)),
                Err(error) => {
                    error!(%error, "SIGHUP: the caches' eviction limits stay as they were");
                }
            }
            running.stats.reconfigure(serve::eviction_caches(&config));
            let logs = running.logs;
            let level = logs.wanted(&config.log.level);
            let announce = |was: &str| warn!(level, was, "SIGHUP: log level changed");
            if let Err(error) = logs.level.configure(level, announce) {
                error!(%error, "SIGHUP: the log level stays as it was");
            }
            info!(
                caches,
                added = ?reloaded.added,
                removed = ?reloaded.removed,
                kept = ?reloaded.kept,
                "SIGHUP: configuration applied"
            );
            for change in reloaded.needs_restart {
                warn!(change, "SIGHUP: this change needs a restart");
            }
            let unapplied = config::restart_only_changes(running.started, &config);
            if !unapplied.is_empty() {
                warn!(
                    sections = ?unapplied,
                    "SIGHUP: these sections changed and apply only after a restart"
                );
            }
            Some(caches)
        }
        Err(error) => {
            error!(%error, "SIGHUP: reload rejected; the running configuration stays");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::{Cli, Command, Logs};

    #[test]
    fn serve_log_level_overrides_the_configured_one_and_is_checked() {
        let parsed = Cli::try_parse_from([
            "cachedaddy",
            "serve",
            "--config",
            "c.toml",
            "--log-level",
            "warning",
        ])
        .unwrap();
        let Command::Serve { log_level, .. } = parsed.command else {
            panic!("not serve");
        };
        assert_eq!(log_level.as_deref(), Some("warning"));
        let logs = Logs {
            level: cachedaddy_core::log_level::LogLevel::new("warning", Box::new(|_| Ok(()))),
            cli: log_level,
        };
        // On every reload too.
        assert_eq!(logs.wanted("debug"), "warning");
        let unset = Logs { cli: None, ..logs };
        assert_eq!(unset.wanted("debug"), "debug");
        let error = Cli::try_parse_from([
            "cachedaddy",
            "serve",
            "--config",
            "c.toml",
            "--log-level",
            "loud",
        ])
        .unwrap_err()
        .to_string();
        assert!(error.contains("not a level"), "{error}");
    }
}
