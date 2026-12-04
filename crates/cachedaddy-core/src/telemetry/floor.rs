//! Access lines follow the process's log level. They are `info` lines, but against a level below
//! `info` each counts at the level its status gives ([`Access::level`]): at `warning` only failed
//! requests' and other 4xx lines pass, at `error` only failed requests'. The `[log] level`
//! filter cannot see a status, so at those levels it passes the access lines' call site and
//! [`Floored`] weighs each line by its fields.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use cachedaddy_api::Level;
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Metadata};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, Filter};

use super::layer::{ACCESS, Access};

/// The least severe access line the process's level passes, shared by stdout's filter and the
/// exporters' (each a [`Floored`]); changed with the level.
#[derive(Debug, Clone)]
pub struct AccessFloor(Arc<AtomicU8>);

impl Default for AccessFloor {
    fn default() -> Self {
        Self(Arc::new(AtomicU8::new(Level::Info as u8)))
    }
}

impl AccessFloor {
    /// Every access line passes, until [`AccessFloor::follow`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Follows `directives`, a `[log] level` as [`crate::log_level::filter`] gives it: the
    /// modes `error` and `warn` keep the access lines below their level out; any other level,
    /// or filter directives, leaves them to the directives. Returns the directive that passes
    /// the access lines' call site to this filter, if the level needs one.
    #[must_use]
    pub fn follow(&self, directives: &str) -> Option<String> {
        let floor = match directives {
            "error" => Level::Error,
            "warn" => Level::Warn,
            _ => Level::Info,
        };
        self.0.store(floor as u8, Ordering::Relaxed);
        (floor < Level::Info).then(|| format!("{ACCESS}=info"))
    }

    /// `inner` (the `[log] level` filter), with the access lines weighed against this floor.
    #[must_use]
    pub fn filter<F>(&self, inner: F) -> Floored<F> {
        Floored {
            inner,
            floor: self.clone(),
        }
    }

    /// Whether an access line passes: one comparison when every line does.
    fn passes(&self, event: &Event<'_>) -> bool {
        let floor = self.0.load(Ordering::Relaxed);
        if floor >= Level::Info as u8 || event.metadata().target() != ACCESS {
            return true;
        }
        let mut line = Access::default();
        event.record(&mut line);
        line.level() as u8 <= floor
    }
}

/// A filter that leaves out the access lines below the [`AccessFloor`], and is otherwise its
/// inner one.
#[derive(Debug)]
pub struct Floored<F> {
    inner: F,
    floor: AccessFloor,
}

impl<S, F: Filter<S>> Filter<S> for Floored<F> {
    fn enabled(&self, meta: &Metadata<'_>, cx: &Context<'_, S>) -> bool {
        self.inner.enabled(meta, cx)
    }

    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        self.inner.callsite_enabled(meta)
    }

    fn event_enabled(&self, event: &Event<'_>, cx: &Context<'_, S>) -> bool {
        self.floor.passes(event) && self.inner.event_enabled(event, cx)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        self.inner.max_level_hint()
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, cx: Context<'_, S>) {
        self.inner.on_new_span(attrs, id, cx);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, cx: Context<'_, S>) {
        self.inner.on_record(id, values, cx);
    }

    fn on_enter(&self, id: &Id, cx: Context<'_, S>) {
        self.inner.on_enter(id, cx);
    }

    fn on_exit(&self, id: &Id, cx: Context<'_, S>) {
        self.inner.on_exit(id, cx);
    }

    fn on_close(&self, id: Id, cx: Context<'_, S>) {
        self.inner.on_close(id, cx);
    }
}
