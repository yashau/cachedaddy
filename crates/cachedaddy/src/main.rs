//! The `cachedaddy` command line.

mod meta;

use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use cachedaddy::config::{self, Loaded, LogFormat};
use cachedaddy::registry::Registry;
use cachedaddy::{banner, logging, serve};
use cachedaddy_core::evict::{Limits, built_in};
use cachedaddy_core::{
    Evictor, Fetcher, Inherited, Metrics, Options, Server, Telemetry, connection_memory,
};
use clap::{Parser, Subcommand};
use tokio::signal::unix::{SignalKind, signal};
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
        Command::Serve { config, log_format } => serve(&config, log_format),
        Command::CheckConfig { config } => check_config(&config),
        Command::Meta { command } => meta_command(command),
        Command::Version => {
            println!("{}", banner());
            ExitCode::SUCCESS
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
                "{done} {} blobs and {} entries",
                counts.blobs, counts.entries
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

fn serve(path: &Path, log_format: Option<LogFormat>) -> ExitCode {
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
    if let Err(error) = logging::init(
        log_format.unwrap_or(log.format),
        &log.level,
        &telemetry,
        exporters,
    ) {
        eprintln!("cannot start logging: {error}");
        return ExitCode::FAILURE;
    }
    // Socket activation changes the environment, so it is read before any thread starts.
    let inherited = match Inherited::from_env() {
        Ok(inherited) => inherited,
        Err(error) => {
            error!(%error, "cannot use the sockets systemd passed");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            error!(%error, "cannot start the runtime");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(run(path, &registry, loaded, inherited, telemetry))
}

async fn run(
    path: &Path,
    registry: &Registry,
    loaded: Loaded,
    inherited: Inherited,
    telemetry: Telemetry,
) -> ExitCode {
    let Loaded { config, plugins } = loaded;
    info!(version = env!("CARGO_PKG_VERSION"), config = %path.display(), "starting");
    let instances = match plugins.build().await {
        Ok(instances) => instances,
        Err(error) => {
            error!(%error, "cannot start");
            return ExitCode::FAILURE;
        }
    };
    info!(r#type = config.blob.type_name, "blob store ready");
    info!(r#type = config.metadata.type_name, "metadata store ready");
    info!(r#type = config.coordination.type_name, "coordinator ready");
    let metrics = match serve::telemetry(&telemetry, &config, &instances.exporters) {
        Ok(metrics) => metrics,
        Err(error) => {
            error!(%error, "cannot start metrics");
            return ExitCode::FAILURE;
        }
    };
    let flushed = Arc::clone(&metrics);
    let spec = match serve::spec(&config, &instances.caches, &instances.validators) {
        Ok(spec) => spec,
        Err(error) => {
            error!(%error, "cannot route the caches");
            return ExitCode::FAILURE;
        }
    };
    let fetcher = match Fetcher::new(
        Arc::clone(&instances.blob),
        Arc::clone(&instances.metadata),
        Arc::clone(&instances.coordinator),
        &metrics,
        Options {
            spool: config.spool.path.clone(),
            memory: config.limits.memory.0,
            set_aside: connection_memory(&config.listener),
            touch_interval: config.touches.interval.0,
            upstream_roots: None,
        },
    ) {
        Ok(fetcher) => Arc::new(fetcher),
        Err(error) => {
            error!(%error, "cannot start");
            return ExitCode::FAILURE;
        }
    };
    let Some((evictor, limits)) = evictor(&config, &fetcher, &metrics).await else {
        return ExitCode::FAILURE;
    };
    let server = match Server::start(spec, Arc::clone(&fetcher) as _, metrics, inherited).await {
        Ok(server) => server,
        Err(error) => {
            error!(%error, "cannot start");
            return ExitCode::FAILURE;
        }
    };
    server.health().probe_blob(Arc::clone(&instances.blob));
    for address in server.addresses().await {
        info!(%address, "listening");
    }
    info!(address = %server.admin_address(), "admin listener serving /livez, /readyz, /startupz, /metrics");
    // Both in the background: serving starts at once (R39).
    evictor.spawn();
    evictor.spawn_reconcile();
    info!(
        caches = instances.caches.len(),
        "running; waiting for SIGTERM or SIGINT"
    );
    let mut grace = config.shutdown.grace.0;
    let running = Running {
        server: &server,
        evictor: &evictor,
        limits: &limits,
        started: &config,
    };
    let signal = match wait(path, registry, &running, &mut grace).await {
        Ok(signal) => signal,
        Err(error) => {
            error!(%error, "cannot watch signals");
            return ExitCode::FAILURE;
        }
    };
    info!(signal, grace = ?grace, "stopping: draining in-flight requests");
    let stopping = tokio::time::Instant::now();
    drain(server, grace).await;
    evictor.shutdown().await;
    drop(evictor);
    // The last touches go to the metadata store before it closes.
    fetcher.shutdown().await;
    drop(fetcher);
    drop(instances);
    serve::flush(&telemetry, &flushed, stopping + grace).await;
    info!("stopped");
    ExitCode::SUCCESS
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

/// Waits for SIGTERM or SIGINT and names it. On SIGHUP, loads the configuration again and, if it
/// is valid, applies it (see [`reload`]); a bad one is rejected and the running one stays.
async fn wait(
    path: &Path,
    registry: &Registry,
    running: &Running<'_>,
    grace: &mut Duration,
) -> std::io::Result<&'static str> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut hangup = signal(SignalKind::hangup())?;
    loop {
        let received = poll_fn(|cx| {
            if terminate.poll_recv(cx).is_ready() {
                Poll::Ready("SIGTERM")
            } else if interrupt.poll_recv(cx).is_ready() {
                Poll::Ready("SIGINT")
            } else if hangup.poll_recv(cx).is_ready() {
                Poll::Ready("SIGHUP")
            } else {
                Poll::Pending
            }
        })
        .await;
        if received != "SIGHUP" {
            return Ok(received);
        }
        match load(path, registry) {
            Ok(loaded) => reload(running, loaded, grace).await,
            Err(error) => {
                error!(%error, "SIGHUP: reload rejected; the running configuration stays");
            }
        }
    }
}

/// The evictor for `config`, not started yet, and the limits it enforces; `None` (logged) if
/// its policies cannot be built.
async fn evictor(
    config: &config::Config,
    fetcher: &Fetcher,
    metrics: &Metrics,
) -> Option<(Evictor, Limits)> {
    let limits = serve::eviction_limits(config);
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
    /// The configuration started with, whose restart-only sections stay in force.
    started: &'a config::Config,
}

/// Applies a reloaded configuration: the caches' protocols are built anew and the route table
/// swapped; listeners follow (see [`Server::reload`]); the shutdown grace period is taken; the
/// caches' own eviction limits (`max_size`, `max_idle`) apply. The rest (logging, `[limits]`,
/// `[eviction]`, storage, exporters, `[admin]`) needs a restart.
async fn reload(running: &Running<'_>, loaded: Loaded, grace: &mut Duration) {
    let server = running.server;
    let Loaded { config, plugins } = loaded;
    let protocols = match config::build_caches(plugins.caches).await {
        Ok(protocols) => protocols,
        Err(error) => {
            error!(%error, "SIGHUP: reload rejected; the running configuration stays");
            return;
        }
    };
    let validators = match config::build_validators(plugins.validators).await {
        Ok(validators) => validators,
        Err(error) => {
            error!(%error, "SIGHUP: reload rejected; the running configuration stays");
            return;
        }
    };
    let spec = match serve::spec(&config, &protocols, &validators) {
        Ok(spec) => spec,
        Err(error) => {
            error!(%error, "SIGHUP: reload rejected; the running configuration stays");
            return;
        }
    };
    let caches = spec.routes.len();
    match server
        .reload(spec.listeners, &spec.admin, spec.routes, *grace)
        .await
    {
        Ok(reloaded) => {
            *grace = config.shutdown.grace.0;
            let limits = Limits {
                max_size: running.limits.max_size,
                low_water: running.limits.low_water,
                ..serve::eviction_limits(&config)
            };
            match built_in(&limits).await {
                Ok(policies) => running
                    .evictor
                    .reconfigure(policies, serve::eviction_caches(&config)),
                Err(error) => {
                    error!(%error, "SIGHUP: the caches' eviction limits stay as they were");
                }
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
        }
        Err(error) => error!(%error, "SIGHUP: reload rejected; the running configuration stays"),
    }
}
