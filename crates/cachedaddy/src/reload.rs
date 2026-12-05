//! A reload on SIGHUP: what it may change in the running server, and applying a reloaded
//! configuration to it (or rejecting it, and keeping the running one).

use std::time::Duration;

use cachedaddy::config::{self, Loaded};
use cachedaddy::notify::Notifier;
use cachedaddy::serve;
use cachedaddy_core::evict::{Limits, built_in};
use cachedaddy_core::{Evictor, Server, Stats};
use tracing::{error, info, warn};

use crate::Logs;

/// What a reload changes.
pub(super) struct Running<'a> {
    pub(super) server: &'a Server,
    pub(super) evictor: &'a Evictor,
    /// The eviction limits started with: `[limits]` and `[eviction]` need a restart.
    pub(super) limits: &'a Limits,
    /// The stats history, which follows the caches; `[stats]` needs a restart.
    pub(super) stats: &'a Stats,
    /// The configuration started with, whose restart-only sections stay in force.
    pub(super) started: &'a config::Config,
    pub(super) notifier: &'a Notifier,
    /// The log level, which a reload's `[log] level` changes.
    pub(super) logs: &'a Logs,
}

/// The status line while serving.
pub(super) fn serving(caches: usize) -> String {
    match caches {
        1 => "serving 1 cache".to_owned(),
        _ => format!("serving {caches} caches"),
    }
}

/// Applies a reloaded configuration: the caches' protocols are built anew and the route table
/// swapped; listeners follow (see [`Server::reload`]); the shutdown grace period is taken; the
/// caches' own eviction limits (`max_size`, `max_idle`) apply, and `[log] level` (unless
/// `serve --log-level` set it). The rest needs a restart: the sections in
/// [`config::RESTART_ONLY`], and what [`Server::reload`] lists (`[admin]`, a kept listener's
/// `max_connections` and `ipv6_only`, `[docs] openapi` on the admin listener).
/// Returns the number of caches if it was applied, `None` (logged) if it was rejected.
pub(super) async fn reload(
    running: &Running<'_>,
    loaded: Loaded,
    grace: &mut Duration,
) -> Option<usize> {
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
