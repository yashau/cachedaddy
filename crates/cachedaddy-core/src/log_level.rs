//! The process's log level while it runs: `[log] level` as configured (a mode, or `tracing`
//! filter directives), changed by a reload, or for a while by `POST /log-level` on the admin
//! listener, which goes back to the configured level when its time is up.

use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, SystemTime};

use tracing::warn;
use tracing_subscriber::EnvFilter;

/// The documented modes, least to most verbose apart from `trace`, which is for developers.
pub const MODES: [&str; 5] = ["error", "warning", "info", "debug", "trace"];

/// The longest a temporary level may last.
pub const MAX_FOR: Duration = Duration::from_hours(24);

/// The `tracing` filter for a `[log] level`: a mode (`debug`, `info`, `warning` or its alias
/// `warn`, `error`, or `trace`), else filter directives (`info,cachedaddy_core::fetch=debug`, an
/// advanced use).
///
/// # Errors
///
/// If it is neither, saying why.
pub fn filter(level: &str) -> Result<String, String> {
    let directives = match level {
        "warning" | "warn" => "warn",
        "error" | "info" | "debug" | "trace" | "off" => level,
        // A bare word is a mode misspelt more often than a target meant to log everything.
        _ if !level.contains(['=', ',']) => {
            return Err(format!(
                "not a level: {level:?} is not one of {} (`warn` also works), nor `tracing` filter \
                 directives such as `info,cachedaddy_core::fetch=debug`",
                MODES.join(", ")
            ));
        }
        _ => level,
    };
    // `tracing`'s directive parser slices each directive at positions it found in a trimmed
    // copy, so whitespace misplaces the slice and a character beyond ASCII next to it panics.
    // Directives are ASCII words and punctuation; refuse anything else before it gets there.
    if let Some(c) = directives.chars().find(|c| !c.is_ascii_graphic()) {
        return Err(format!(
            "not a level: `tracing` filter directives hold only visible ASCII characters, not \
             {c:?}"
        ));
    }
    EnvFilter::try_new(directives).map_err(|error| {
        format!(
            "not a level ({}) or `tracing` filter directives: {error}",
            MODES.join(", ")
        )
    })?;
    Ok(directives.to_owned())
}

/// Applies `tracing` filter directives to the process's logging (the binary's reload handles).
pub type Apply = dyn Fn(&str) -> Result<(), String> + Send + Sync;

/// What the level is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The level in force.
    pub level: String,
    /// The configured one (`[log] level`, or `serve --log-level`).
    pub configured: String,
    /// When a temporary level ends, if one is in force.
    pub until: Option<SystemTime>,
}

#[derive(Debug)]
struct State {
    configured: String,
    level: String,
    until: Option<SystemTime>,
    /// Counts changes, so a temporary level's end applies only if nothing changed since.
    generation: u64,
}

/// The process's log level, and the way to change it.
pub struct LogLevel {
    state: Mutex<State>,
    apply: Box<Apply>,
}

impl std::fmt::Debug for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogLevel")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl LogLevel {
    /// The level `configured` (already in force), changed through `apply`.
    #[must_use]
    pub fn new(configured: &str, apply: Box<Apply>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                configured: configured.to_owned(),
                level: configured.to_owned(),
                until: None,
                generation: 0,
            }),
            apply,
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the level is now.
    #[must_use]
    pub fn status(&self) -> Status {
        let state = self.state();
        Status {
            level: state.level.clone(),
            configured: state.configured.clone(),
            until: state.until,
        }
    }

    /// A reload's level. If it differs from the configured one it applies now, ending a
    /// temporary level; otherwise nothing changes (a temporary level runs on). `announce` is
    /// called with the level in force before the change applies, so a line it logs is seen even
    /// when the new level would hide it. Returns whether it changed.
    ///
    /// # Errors
    ///
    /// If it is not a level, or cannot be applied; nothing changes then.
    pub fn configure(&self, level: &str, announce: impl FnOnce(&str)) -> Result<bool, String> {
        let mut state = self.state();
        if state.configured == level {
            return Ok(false);
        }
        let directives = filter(level)?;
        announce(&state.level);
        (self.apply)(&directives)?;
        level.clone_into(&mut state.configured);
        level.clone_into(&mut state.level);
        state.until = None;
        state.generation += 1;
        Ok(true)
    }

    /// `level` for `duration`, then the configured level again. Must run in the runtime.
    /// `announce` is called with the level in force once the request is found good, before it
    /// applies (as for [`LogLevel::configure`]).
    ///
    /// # Errors
    ///
    /// If it is not a level, the duration is zero or longer than [`MAX_FOR`], or the level
    /// cannot be applied; nothing changes then.
    pub fn set_for(
        self: &Arc<Self>,
        level: &str,
        duration: Duration,
        announce: impl FnOnce(&str),
    ) -> Result<Status, String> {
        if duration.is_zero() || duration > MAX_FOR {
            return Err(format!(
                "`for` must be longer than 0s and at most {}h",
                MAX_FOR.as_secs() / 3600
            ));
        }
        let directives = filter(level)?;
        let generation = {
            let mut state = self.state();
            announce(&state.level);
            (self.apply)(&directives)?;
            level.clone_into(&mut state.level);
            state.until = Some(SystemTime::now() + duration);
            state.generation += 1;
            state.generation
        };
        let this: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(duration).await;
            if let Some(this) = this.upgrade() {
                this.expire(generation);
            }
        });
        Ok(self.status())
    }

    /// Ends the temporary level set as `generation`, if nothing changed since.
    fn expire(&self, generation: u64) {
        let mut state = self.state();
        if state.generation != generation {
            return;
        }
        let configured = state.configured.clone();
        let result = filter(&configured).and_then(|directives| (self.apply)(&directives));
        match result {
            Ok(()) => {
                // Logged once the configured level is back: it is the operator's to show or not.
                warn!(level = %configured, was = %state.level, "log level back to the configured one: the temporary level's time is up");
                state.level = configured;
                state.until = None;
                state.generation += 1;
            }
            Err(error) => {
                warn!(%error, "cannot put the configured log level back");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::{LogLevel, filter};

    #[test]
    fn modes_and_the_alias_become_filters_and_directives_pass() {
        assert_eq!(filter("warning").unwrap(), "warn");
        assert_eq!(filter("warn").unwrap(), "warn");
        for mode in ["error", "info", "debug", "trace"] {
            assert_eq!(filter(mode).unwrap(), mode);
        }
        assert_eq!(
            filter("info,cachedaddy_core::fetch=debug").unwrap(),
            "info,cachedaddy_core::fetch=debug"
        );
        assert!(filter("").unwrap_err().contains("warning"));
        assert!(filter("debgu").unwrap_err().contains("not a level"));
        assert!(
            filter("info,cachedaddy=loud")
                .unwrap_err()
                .contains("not a level")
        );
    }

    #[test]
    fn directives_beyond_visible_ascii_are_refused_before_tracing_parses_them() {
        // The `config` fuzz target's crash: `tracing`'s parser panicked on the BOM after a
        // directive that starts with a space.
        let crash = "dLLLLLLLLLfilesystem blobs, tde rbeme reference is design.ECTIONS\u{feff}=10";
        assert!(filter(crash).unwrap_err().contains("visible ASCII"));
        // Its second find: a bare word with spaces, then the BOM before a `[`.
        let crash = "debue token can, so the cache is limited to the s on one node: \
                     filesystem(<cache>/<repo>.git/info/lfs), so nothing else is set on the \
                     client.\u{feff}[listener]]";
        assert!(filter(crash).unwrap_err().contains("visible ASCII"));
        // Any character beyond ASCII next to where the parser slices, after any whitespace:
        // two, three and four bytes long, before `=`, `[`, `{` and `,`.
        for c in ['\u{e9}', '\u{feff}', '\u{1f600}'] {
            for after in ["=debug", "[s]", "[s{f}]", ",info"] {
                for before in [" ", "\t", "\u{a0}", ""] {
                    let level = format!("info,{before}ab{c}{after}");
                    assert!(
                        filter(&level).unwrap_err().contains("visible ASCII"),
                        "{level:?}"
                    );
                }
            }
        }
        for level in [
            "info, cachedaddy=debug",
            "info,caf\u{e9}=debug",
            "info,a=debug\t",
        ] {
            assert!(
                filter(level).unwrap_err().contains("visible ASCII"),
                "{level:?}"
            );
        }
    }

    fn recording() -> (Arc<LogLevel>, Arc<Mutex<Vec<String>>>) {
        let applied = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&applied);
        let level = LogLevel::new(
            "info",
            Box::new(move |directives| {
                seen.lock().unwrap().push(directives.to_owned());
                Ok(())
            }),
        );
        (level, applied)
    }

    #[tokio::test(start_paused = true)]
    async fn a_temporary_level_reverts_when_its_time_is_up() {
        let (level, applied) = recording();
        let status = level
            .set_for("debug", Duration::from_secs(600), |_| {})
            .unwrap();
        assert_eq!(
            (status.level.as_str(), status.configured.as_str()),
            ("debug", "info")
        );
        assert!(status.until.is_some());
        tokio::time::sleep(Duration::from_secs(599)).await;
        assert_eq!(level.status().level, "debug");
        tokio::time::sleep(Duration::from_secs(2)).await;
        let status = level.status();
        assert_eq!((status.level.as_str(), status.until), ("info", None));
        assert_eq!(*applied.lock().unwrap(), ["debug", "info"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_later_change_outlives_an_earlier_ones_end() {
        let (level, applied) = recording();
        level
            .set_for("debug", Duration::from_secs(60), |_| {})
            .unwrap();
        level
            .set_for("warning", Duration::from_secs(600), |_| {})
            .unwrap();
        tokio::time::sleep(Duration::from_secs(61)).await;
        assert_eq!(level.status().level, "warning");
        assert_eq!(*applied.lock().unwrap(), ["debug", "warn"]);
        // A reload with a new level ends the temporary one at once.
        assert!(level.configure("error", |_| {}).unwrap());
        assert_eq!(level.status().level, "error");
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(level.status().level, "error");
        assert_eq!(*applied.lock().unwrap(), ["debug", "warn", "error"]);
        // The same level again changes nothing.
        assert!(!level.configure("error", |_| {}).unwrap());
    }

    #[tokio::test]
    async fn a_bad_level_or_duration_changes_nothing() {
        let (level, applied) = recording();
        assert!(level.set_for("[", Duration::from_secs(60), |_| {}).is_err());
        assert!(level.set_for("debug", Duration::ZERO, |_| {}).is_err());
        assert!(
            level
                .set_for("debug", Duration::from_hours(25), |_| {})
                .is_err()
        );
        assert!(level.configure("[", |_| {}).is_err());
        assert_eq!(level.status().level, "info");
        assert!(applied.lock().unwrap().is_empty());
    }
}
