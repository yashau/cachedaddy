//! Structured logs to stdout through `tracing`, and the exporters' layer beside them.

use std::io::IsTerminal;

use cachedaddy_core::Telemetry;
use cachedaddy_core::telemetry::SPANS;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _};

use crate::config::LogFormat;

/// Installs the process's log subscriber: `format` to stdout, filtered by `level` (a level or
/// `tracing` filter directives, already validated with the configuration), and `telemetry`'s
/// layer for the exporters, which sees the same events. `exporters` says whether any exporter is
/// configured: without one, the core's spans are never created. The spans never reach stdout,
/// whose lines stay as they are. Panics are logged too, as error lines (target
/// `cachedaddy::panic`).
///
/// # Errors
///
/// If `level` does not parse, or a subscriber is already installed.
pub fn init(
    format: LogFormat,
    level: &str,
    telemetry: &Telemetry,
    exporters: bool,
) -> Result<(), String> {
    let filter = || EnvFilter::try_new(level).map_err(|error| error.to_string());
    let spans_off = format!("{SPANS}=off")
        .parse()
        .map_err(|error| format!("{error}"))?;
    let stdout_filter = filter()?.add_directive(spans_off);
    let stdout = match format {
        LogFormat::Json => tracing_subscriber::fmt::layer()
            .json()
            .with_writer(std::io::stdout)
            .with_filter(stdout_filter)
            .boxed(),
        LogFormat::Pretty => tracing_subscriber::fmt::layer()
            .pretty()
            .with_ansi(std::io::stdout().is_terminal())
            .with_writer(std::io::stdout)
            .with_filter(stdout_filter)
            .boxed(),
    };
    tracing_subscriber::registry()
        .with(stdout)
        .with(telemetry.layer(filter()?, exporters))
        .try_init()
        .map_err(|error| error.to_string())?;
    cachedaddy_core::telemetry::log_panics();
    Ok(())
}
