//! Structured logs to stdout through `tracing`, and the exporters' layer beside them, at a level
//! that can change while the process runs (a reload, or `POST /log-level` for a while).

use std::io::IsTerminal;
use std::sync::Arc;

use cachedaddy_core::Telemetry;
use cachedaddy_core::log_level::{self, LogLevel};
use cachedaddy_core::telemetry::{ACCESS, AccessFloor, SPANS};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _, reload};

use crate::config::{LogFormat, LogOverflow};

mod json;
mod out;

use out::Stdout;
pub use out::{Dropped, Flush};

/// Installs the process's log subscriber: `format` to stdout, filtered by `level` (a mode, or
/// `tracing` filter directives; see [`log_level::filter`]) and, unless `access`, without the
/// access lines; and `telemetry`'s layer for the exporters, which sees what `level` passes (the
/// access lines too: each exporter chooses its own). Access lines follow the level, each at the
/// level its status gives ([`AccessFloor`]). `exporters` says whether any exporter is
/// configured: without one, the core's spans are never created. The spans never reach stdout,
/// whose lines stay as they are. Panics are logged too, as error lines (target
/// `cachedaddy::panic`). Returns the level, to change while the process runs, and for JSON
/// lines, which reach stdout through a writer thread ([`out`]), the [`Flush`] to keep until the
/// process is done: dropping it writes what is left. A JSON line that finds the writer's buffer
/// full does as `overflow` says; a pretty one is written directly, and waits.
///
/// # Errors
///
/// If `level` is not a level, the writer thread cannot start, or a subscriber is already
/// installed.
pub fn init(
    format: LogFormat,
    level: &str,
    access: bool,
    telemetry: &Telemetry,
    exporters: bool,
    overflow: LogOverflow,
) -> Result<(Arc<LogLevel>, Option<Flush>), String> {
    let (writer, flush) = match format {
        LogFormat::Json => {
            let (out, flush) = out::Out::stdout(overflow).map_err(|error| error.to_string())?;
            (Stdout::Gathered(out), Some(flush))
        }
        LogFormat::Pretty => (Stdout::Direct, None),
    };
    let (subscriber, level) = subscriber(format, level, access, telemetry, exporters, writer)?;
    subscriber.try_init().map_err(|error| error.to_string())?;
    cachedaddy_core::telemetry::log_panics();
    Ok((level, flush))
}

/// The subscriber [`init`] installs, writing to `writer`, and its level.
fn subscriber<W>(
    format: LogFormat,
    level: &str,
    access: bool,
    telemetry: &Telemetry,
    exporters: bool,
    writer: W,
) -> Result<(impl tracing::Subscriber + Send + Sync, Arc<LogLevel>), String>
where
    W: for<'w> MakeWriter<'w> + Clone + Send + Sync + 'static,
{
    let directives = log_level::filter(level)?;
    let floor = AccessFloor::new();
    let (stdout, events) = filters(&directives, access, &floor)?;
    // Both filters can be swapped while the process runs; a level left out still costs nothing
    // at its call site, since the swap rebuilds the call sites' interest.
    let (to_stdout, stdout_handle) = reload::Layer::new(stdout);
    let (events, events_handle) = reload::Layer::new(events);
    let (to_stdout, events) = (floor.filter(to_stdout), floor.filter(events));
    let stdout = match format {
        LogFormat::Json => tracing_subscriber::fmt::layer()
            .json()
            .event_format(json::Lines::new(writer.clone()))
            .with_writer(writer)
            .with_filter(to_stdout)
            .boxed(),
        LogFormat::Pretty => tracing_subscriber::fmt::layer()
            .pretty()
            .with_ansi(std::io::stdout().is_terminal())
            .with_writer(writer)
            .with_filter(to_stdout)
            .boxed(),
    };
    let subscriber = tracing_subscriber::registry()
        .with(stdout)
        .with(telemetry.layer(events, exporters));
    let apply = move |directives: &str| -> Result<(), String> {
        let (stdout, events) = filters(directives, access, &floor)?;
        stdout_handle
            .reload(stdout)
            .map_err(|error| error.to_string())?;
        events_handle
            .reload(events)
            .map_err(|error| error.to_string())
    };
    Ok((subscriber, LogLevel::new(level, Box::new(apply))))
}

fn env_filter(directives: &str) -> Result<EnvFilter, String> {
    EnvFilter::try_new(directives).map_err(|error| error.to_string())
}

/// stdout's filter and the exporters' for `directives`, with `floor` following them: below
/// `info`, both pass the access lines' call site for `floor` to weigh each line.
fn filters(
    directives: &str,
    access: bool,
    floor: &AccessFloor,
) -> Result<(EnvFilter, EnvFilter), String> {
    let events = match floor.follow(directives) {
        Some(lines) => format!("{directives},{lines}"),
        None => directives.to_owned(),
    };
    let stdout = stdout_filter(if access { &events } else { directives }, access)?;
    Ok((stdout, env_filter(&events)?))
}

/// stdout's filter: `directives`, never the core's spans, and the access lines only if
/// `access`. Static directives, so a line left out costs nothing at its call site.
fn stdout_filter(directives: &str, access: bool) -> Result<EnvFilter, String> {
    let off = |target: &str| {
        format!("{target}=off")
            .parse()
            .map_err(|error| format!("{error}"))
    };
    let mut filter = env_filter(directives)?.add_directive(off(SPANS)?);
    if !access {
        filter = filter.add_directive(off(ACCESS)?);
    }
    Ok(filter)
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use cachedaddy_core::Telemetry;
    use tracing_subscriber::fmt::MakeWriter;

    use super::{ACCESS, subscriber};
    use crate::config::LogFormat;

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Buffer {
        /// What was written since the last take.
        fn take(&self) -> String {
            String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
        }
    }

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

    /// One line at each level and an access line; what stdout wrote of them, by message.
    fn lines(buffer: &Buffer) -> Vec<&'static str> {
        tracing::trace!("a trace line");
        tracing::debug!("a debug line");
        tracing::info!("an info line");
        tracing::warn!("a warning line");
        tracing::error!("an error line");
        tracing::info!(target: ACCESS, status = 200_u16, "an access line");
        let text = buffer.take();
        [
            "a trace line",
            "a debug line",
            "an info line",
            "a warning line",
            "an error line",
            "an access line",
        ]
        .into_iter()
        .filter(|message| text.contains(message))
        .collect()
    }

    /// What stdout writes at `level`, with `[log] access` as given.
    fn written(level: &str, access: bool) -> Vec<&'static str> {
        let buffer = Buffer::default();
        let telemetry = Telemetry::new();
        let (subscriber, _level) = subscriber(
            LogFormat::Json,
            level,
            access,
            &telemetry,
            false,
            buffer.clone(),
        )
        .unwrap();
        tracing::subscriber::with_default(subscriber, || lines(&buffer))
    }

    #[test]
    fn each_mode_writes_its_level_and_the_more_severe() {
        let (error, warning) = (
            vec!["an error line"],
            vec!["a warning line", "an error line"],
        );
        let info = vec![
            "an info line",
            "a warning line",
            "an error line",
            "an access line",
        ];
        let mut debug = vec!["a debug line"];
        debug.extend(&info);
        let mut trace = vec!["a trace line"];
        trace.extend(&debug);
        assert_eq!(written("error", true), error);
        assert_eq!(written("warning", true), warning);
        assert_eq!(written("warn", true), warning);
        assert_eq!(written("info", true), info);
        assert_eq!(written("debug", true), debug);
        assert_eq!(written("trace", true), trace);
        // Directives, the advanced form: warnings, and the access lines at info.
        assert_eq!(
            written("warn,cachedaddy::access=info", true),
            ["a warning line", "an error line", "an access line"]
        );
    }

    #[test]
    fn stdout_gets_the_access_lines_unless_told_not_to() {
        let without = written("info", false);
        assert_eq!(without, ["an info line", "a warning line", "an error line"]);
        // More specific directives do not bring them back.
        assert!(!written("info,cachedaddy::access=debug", false).contains(&"an access line"));
        assert!(written("debug", false).contains(&"a debug line"));
    }

    /// One access line per status class, as the router writes them; which stdout wrote.
    fn access_lines(buffer: &Buffer) -> Vec<&'static str> {
        let line = |status: Option<u16>, complete: bool, result: &str, message: &str| {
            tracing::info!(target: ACCESS, status, complete, result, "{message}");
        };
        let cases = [
            (Some(200), true, "hit", "a 200"),
            (Some(304), true, "revalidated", "a 304"),
            (Some(404), true, "negative", "a 404"),
            (Some(401), true, "unauthorized", "a 401"),
            (Some(500), true, "error", "a 500"),
            (Some(503), true, "unavailable", "a 503"),
            (Some(200), false, "miss", "a body cut short"),
            (None, false, "client_gone", "a client gone"),
        ];
        for (status, complete, result, message) in cases {
            line(status, complete, result, message);
        }
        let text = buffer.take();
        cases
            .into_iter()
            .map(|case| case.3)
            .filter(|message| text.contains(message))
            .collect()
    }

    /// The access lines stdout writes at `level`, with `[log] access` as given.
    fn access_written(level: &str, access: bool) -> Vec<&'static str> {
        let buffer = Buffer::default();
        let telemetry = Telemetry::new();
        let (subscriber, _level) = subscriber(
            LogFormat::Json,
            level,
            access,
            &telemetry,
            false,
            buffer.clone(),
        )
        .unwrap();
        tracing::subscriber::with_default(subscriber, || access_lines(&buffer))
    }

    /// The failed requests' lines: a 5xx, a body cut short, a client that left.
    const FAILED: [&str; 4] = ["a 500", "a 503", "a body cut short", "a client gone"];

    #[test]
    fn access_lines_follow_the_level() {
        let all = [
            "a 200",
            "a 304",
            "a 404",
            "a 401",
            "a 500",
            "a 503",
            "a body cut short",
            "a client gone",
        ];
        for level in ["info", "debug", "trace"] {
            assert_eq!(access_written(level, true), all, "{level}");
        }
        let mut refused = vec!["a 404", "a 401"];
        refused.extend(FAILED);
        for level in ["warning", "warn"] {
            assert_eq!(access_written(level, true), refused, "{level}");
        }
        assert_eq!(access_written("error", true), FAILED);
        assert_eq!(access_written("off", true), Vec::<&str>::new());
        // Directives decide for themselves.
        assert_eq!(access_written("warn,cachedaddy::access=info", true), all);
        assert_eq!(
            access_written("info,cachedaddy::access=warn", true),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn access_false_leaves_out_every_access_line_at_every_level() {
        for level in ["error", "warning", "info", "debug"] {
            assert_eq!(access_written(level, false), Vec::<&str>::new(), "{level}");
        }
    }

    #[tokio::test]
    async fn access_lines_follow_a_level_changed_while_running() {
        let buffer = Buffer::default();
        let telemetry = Telemetry::new();
        let (subscriber, level) = subscriber(
            LogFormat::Json,
            "info",
            true,
            &telemetry,
            false,
            buffer.clone(),
        )
        .unwrap();
        let _guard = tracing::subscriber::set_default(subscriber);
        assert!(access_lines(&buffer).contains(&"a 200"));
        assert!(level.configure("error", |_| {}).unwrap());
        assert_eq!(access_lines(&buffer), FAILED);
        assert!(level.configure("info", |_| {}).unwrap());
        assert!(access_lines(&buffer).contains(&"a 200"));
    }

    #[tokio::test]
    async fn the_level_changes_while_the_process_runs() {
        let buffer = Buffer::default();
        let telemetry = Telemetry::new();
        let (subscriber, level) = subscriber(
            LogFormat::Json,
            "info",
            true,
            &telemetry,
            false,
            buffer.clone(),
        )
        .unwrap();
        let _guard = tracing::subscriber::set_default(subscriber);
        assert!(!lines(&buffer).contains(&"a debug line"));
        // `POST /log-level` for a while.
        level
            .set_for("debug", Duration::from_secs(600), |_| {})
            .unwrap();
        assert!(lines(&buffer).contains(&"a debug line"));
        // A reload's new `[log] level`.
        assert!(level.configure("warning", |_| {}).unwrap());
        assert_eq!(lines(&buffer), ["a warning line", "an error line"]);
    }

    #[test]
    fn a_bad_level_is_refused() {
        let telemetry = Telemetry::new();
        let error = subscriber(
            LogFormat::Json,
            "debgu",
            true,
            &telemetry,
            false,
            Buffer::default(),
        )
        .err()
        .unwrap();
        assert!(error.contains("not a level"), "{error}");
    }
}
