//! Startup: opening the stores, building every plugin, and starting the fetcher, the evictor,
//! ACME, the server and the internal listener, into what [`crate::process`] then serves.

use std::sync::Arc;
use std::time::Duration;

use cachedaddy::config::{self, Instances};
use cachedaddy::handover::{self, Releasable};
use cachedaddy::serve;
use cachedaddy_api::{CacheName, MetadataStore, Protocol};
use cachedaddy_core::evict::{Limits, built_in};
use cachedaddy_core::{
    Evictor, Fetcher, Inherited, Metrics, Options, Server, Stats, SystemClock, Telemetry,
    connection_memory,
};
use tracing::{error, info};

/// What a startup built: what serves, and what stops with it.
pub(super) struct Started {
    pub(super) instances: Instances,
    pub(super) acme: cachedaddy_acme::Manager,
    pub(super) fetcher: Arc<Fetcher>,
    pub(super) evictor: Evictor,
    pub(super) limits: Limits,
    pub(super) server: Server,
    pub(super) metrics: Arc<Metrics>,
    pub(super) stats: Arc<Stats>,
    /// The metadata store a handover releases, with `[handover]`.
    pub(super) store: Option<handover::Store>,
}

/// Opens the stores, builds every plugin and starts the server; `None` (logged) if any of it
/// fails.
pub(super) async fn start(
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
    server
        .health()
        .probe_metadata(Arc::clone(&instances.metadata));
    metrics.observe_metadata(Arc::clone(&instances.metadata));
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
