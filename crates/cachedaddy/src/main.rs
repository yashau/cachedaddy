//! The `cachedaddy` command line.

use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::task::Poll;

use cachedaddy::config::{self, Loaded, LogFormat};
use cachedaddy::registry::Registry;
use cachedaddy::{banner, logging};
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
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Serve { config, log_format } => serve(&config, log_format),
        Command::CheckConfig { config } => check_config(&config),
        Command::Version => {
            println!("{}", banner());
            ExitCode::SUCCESS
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
    if let Err(error) = logging::init(log_format.unwrap_or(log.format), &log.level) {
        eprintln!("cannot start logging: {error}");
        return ExitCode::FAILURE;
    }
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
    runtime.block_on(run(path, &registry, loaded))
}

async fn run(path: &Path, registry: &Registry, loaded: Loaded) -> ExitCode {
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
    for exporter in &config.exporter {
        info!(name = %exporter.name, r#type = exporter.type_name, "exporter ready");
    }
    for cache in &config.cache {
        let common = &cache.common;
        let hosts: Vec<String> = common.hosts.iter().map(ToString::to_string).collect();
        info!(
            name = %common.name,
            r#type = common.type_name,
            hosts = hosts.join(","),
            path_prefix = %common.path_prefix,
            "cache ready"
        );
    }
    for listener in &config.listener {
        warn!(
            address = %listener.address,
            tls = listener.tls.is_some(),
            "listener configured but not started: this build does not serve requests yet"
        );
    }
    info!(
        caches = instances.caches.len(),
        "running; waiting for SIGTERM or SIGINT"
    );
    match wait(path, registry).await {
        Ok(signal) => info!(signal, "stopping"),
        Err(error) => {
            error!(%error, "cannot watch signals");
            return ExitCode::FAILURE;
        }
    }
    drop(instances);
    ExitCode::SUCCESS
}

/// Waits for SIGTERM or SIGINT and names it. On SIGHUP, loads and validates the configuration
/// again and logs the result; applying a valid one is not built yet, so the running configuration
/// stays.
async fn wait(path: &Path, registry: &Registry) -> std::io::Result<&'static str> {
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
            Ok(_) => warn!(
                "SIGHUP: the configuration is valid, but applying it without a restart is not built yet; the running configuration stays"
            ),
            Err(error) => {
                error!(%error, "SIGHUP: reload rejected; the running configuration stays");
            }
        }
    }
}
