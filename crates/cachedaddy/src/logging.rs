//! Structured logs to stdout through `tracing`.

use std::io::IsTerminal;

use tracing_subscriber::EnvFilter;

use crate::config::LogFormat;

/// Installs the process's log subscriber: `format` to stdout, filtered by `level` (a level or
/// `tracing` filter directives, already validated with the configuration).
///
/// # Errors
///
/// If `level` does not parse, or a subscriber is already installed.
pub fn init(format: LogFormat, level: &str) -> Result<(), String> {
    let filter = EnvFilter::try_new(level).map_err(|error| error.to_string())?;
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stdout);
    let installed = match format {
        LogFormat::Json => builder.json().try_init(),
        LogFormat::Pretty => builder
            .pretty()
            .with_ansi(std::io::stdout().is_terminal())
            .try_init(),
    };
    installed.map_err(|error| error.to_string())
}
