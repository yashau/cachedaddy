//! Structured logs to stdout through `tracing`, and the exporters' layer beside them.

use std::io::IsTerminal;

use cachedaddy_core::Telemetry;
use cachedaddy_core::telemetry::{ACCESS, SPANS};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _};

use crate::config::LogFormat;

/// Installs the process's log subscriber: `format` to stdout, filtered by `level` (a level or
/// `tracing` filter directives, already validated with the configuration) and, unless `access`,
/// without the access lines; and `telemetry`'s layer for the exporters, which sees what `level`
/// passes (the access lines too: each exporter chooses its own). `exporters` says whether any
/// exporter is configured: without one, the core's spans are never created. The spans never
/// reach stdout, whose lines stay as they are. Panics are logged too, as error lines (target
/// `cachedaddy::panic`).
///
/// # Errors
///
/// If `level` does not parse, or a subscriber is already installed.
pub fn init(
    format: LogFormat,
    level: &str,
    access: bool,
    telemetry: &Telemetry,
    exporters: bool,
) -> Result<(), String> {
    let stdout_filter = stdout_filter(level, access)?;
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
    let events = EnvFilter::try_new(level).map_err(|error| error.to_string())?;
    tracing_subscriber::registry()
        .with(stdout)
        .with(telemetry.layer(events, exporters))
        .try_init()
        .map_err(|error| error.to_string())?;
    cachedaddy_core::telemetry::log_panics();
    Ok(())
}

/// stdout's filter: `level`, never the core's spans, and the access lines only if `access`.
/// Static directives, so a line left out costs nothing at its call site.
fn stdout_filter(level: &str, access: bool) -> Result<EnvFilter, String> {
    let off = |target: &str| {
        format!("{target}=off")
            .parse()
            .map_err(|error| format!("{error}"))
    };
    let mut filter = EnvFilter::try_new(level)
        .map_err(|error| error.to_string())?
        .add_directive(off(SPANS)?);
    if !access {
        filter = filter.add_directive(off(ACCESS)?);
    }
    Ok(filter)
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::Layer as _;
    use tracing_subscriber::fmt::MakeWriter;
    use tracing_subscriber::layer::SubscriberExt as _;

    use super::{ACCESS, stdout_filter};

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Buffer {
        type Writer = Self;
        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    /// What stdout writes with `[log] level` and `[log] access` for an access line and another.
    fn stdout(level: &str, access: bool) -> String {
        let buffer = Buffer::default();
        let layer = tracing_subscriber::fmt::layer()
            .json()
            .with_writer(buffer.clone())
            .with_filter(stdout_filter(level, access).unwrap());
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: ACCESS, status = 200_u16, "request");
            tracing::info!(target: "cachedaddy::serve", "listening");
        });
        let bytes = buffer.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn stdout_gets_the_access_lines_unless_told_not_to() {
        let all = stdout("info", true);
        assert!(all.contains(r#""target":"cachedaddy::access""#), "{all}");
        assert!(all.contains("listening"), "{all}");
        let without = stdout("info", false);
        assert!(!without.contains("cachedaddy::access"), "{without}");
        assert!(without.contains("listening"), "{without}");
        // More specific directives do not bring them back.
        let directives = stdout("info,cachedaddy=debug", false);
        assert!(!directives.contains("cachedaddy::access"), "{directives}");
        assert!(directives.contains("listening"), "{directives}");
    }
}
