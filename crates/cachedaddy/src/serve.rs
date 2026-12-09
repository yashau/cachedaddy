//! From a loaded configuration and its built plugins to what the core serves.

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_acme::{Manager, Setup};
use cachedaddy_api::{AuthScheme, CacheName, Exporter, InstanceName, JobTokenValidator, Protocol};
use cachedaddy_core::evict::{CacheLimits, Limits};
use cachedaddy_core::{Certificates, ExporterSpec, Metrics, Route, RouteTable, Spec, Telemetry};
use tokio::time::Instant;

use crate::config::{Config, Instances};

/// A cache's built job-token validator, by cache.
pub type Validators = [(CacheName, Arc<dyn JobTokenValidator>)];

/// The built `[[auth]]` schemes, by name.
pub type Schemes = [(InstanceName, Arc<dyn AuthScheme>)];

/// The route table for `config`'s caches, each with its built protocol, validator and auth
/// schemes.
///
/// # Errors
///
/// If a cache's `deny_file` cannot be read or holds a bad entry. Also if a cache has no built
/// protocol, names an auth scheme that was not built, two caches claim one host and prefix, or
/// a `deny` entry is bad: loading checks those, so any of them is a bug.
pub fn routes(
    config: &Config,
    protocols: &[(CacheName, Arc<dyn Protocol>)],
    validators: &Validators,
    schemes: &Schemes,
) -> Result<RouteTable, String> {
    let mut routes = Vec::new();
    for cache in &config.cache {
        let common = &cache.common;
        let protocol = protocols
            .iter()
            .find(|(name, _)| *name == common.name)
            .map(|(_, protocol)| Arc::clone(protocol))
            .ok_or_else(|| format!("cache {} was not built", common.name))?;
        let protocol_names = Arc::clone(&protocol);
        routes.push(Route {
            name: common.name.clone(),
            ecosystem: common.type_name.clone(),
            hosts: common.hosts.clone(),
            path_prefix: common.path_prefix.clone(),
            listeners: listener_addresses(config, common)?,
            allow: common.allow.clone(),
            max_request_body: common.max_request_body.0,
            protocol,
            auth: common
                .auth
                .iter()
                .map(|name| {
                    schemes
                        .iter()
                        .find(|(built, _)| built == name)
                        .map(|(_, scheme)| (name.as_str().to_owned(), Arc::clone(scheme)))
                        .ok_or_else(|| format!("auth scheme {name} was not built"))
                })
                .collect::<Result<_, _>>()?,
            anonymous_from: common.anonymous_from.clone(),
            // A writing cache without one refuses every token.
            validator: validators
                .iter()
                .find(|(name, _)| *name == common.name)
                .map(|(_, validator)| Arc::clone(validator)),
            fetch: common.fetch.clone(),
            min_age: {
                let normalise = |name: &str| protocol_names.package_name(name);
                cachedaddy_core::min_age::Policy::new(
                    common.min_age.as_ref(),
                    &config.min_age,
                    normalise,
                )
                .map(Arc::new)
            },
            deny: deny_list(common, protocol_names.as_ref())?,
            uploads_cap: uploads_cap(
                common.max_size.map(|size| size.0),
                config.limits.max_size.map(|size| size.0),
                protocol_names.retention(),
            ),
            http_version: common.http_version,
            labels: cachedaddy_core::Labels::default(),
        });
    }
    let secure = config
        .listener
        .iter()
        .filter(|listener| listener.tls.is_some())
        .map(|listener| listener.address)
        .collect();
    Ok(RouteTable::new(routes)?
        .with_docs(config.docs)
        .with_secure(secure)
        .with_cache_status(config.cache_status))
}

/// The configured addresses of the listeners a cache's `listeners` names, which is how the core
/// knows a listener (its address is also what keeps it across a reload, so a renamed listener's
/// open connections follow the new names at once); `None`, every listener, when left out.
///
/// # Errors
///
/// If it names a listener that does not exist: loading checks that, so it is a bug.
fn listener_addresses(
    config: &Config,
    common: &crate::config::CacheCommon,
) -> Result<Option<Vec<std::net::SocketAddr>>, String> {
    let Some(names) = &common.listeners else {
        return Ok(None);
    };
    names
        .iter()
        .map(|name| {
            config
                .listener
                .iter()
                .find(|listener| listener.name() == *name)
                .map(|listener| listener.address)
                .ok_or_else(|| format!("cache {}: no listener is named {name:?}", common.name))
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

/// A cache's denylist from its `deny` and its `deny_file`, read now (at startup, and again on
/// every reload); `None` when both are empty.
///
/// # Errors
///
/// If the file cannot be read, or an entry is not `<package>@<version>` or `<package>@*`.
fn deny_list(
    common: &crate::config::CacheCommon,
    protocol: &dyn Protocol,
) -> Result<Option<Arc<cachedaddy_core::deny::DenyList>>, String> {
    let mut entries = common.deny.clone();
    if let Some(path) = &common.deny_file {
        let text = std::fs::read_to_string(path).map_err(|error| {
            format!(
                "cache {}: cannot read its deny_file {}: {error}",
                common.name,
                path.display()
            )
        })?;
        entries.extend(cachedaddy_core::deny::file_entries(&text));
    }
    let list = cachedaddy_core::deny::DenyList::new(
        entries,
        |name| protocol.package_name(name),
        |version| protocol.version_name(version),
    )
    .map_err(|error| format!("cache {}: deny: {error}", common.name))?;
    if let Some(list) = &list {
        tracing::info!(cache = %common.name, packages = list.len(), tag = list.tag(), "denylist loaded");
    }
    Ok(list.map(Arc::new))
}

/// The built schemes `names` name, in order.
///
/// # Errors
///
/// If one was not built; loading checks every name, so that is a bug.
pub fn resolve(
    names: &[InstanceName],
    schemes: &Schemes,
) -> Result<Vec<Arc<dyn AuthScheme>>, String> {
    names
        .iter()
        .map(|name| {
            schemes
                .iter()
                .find(|(built, _)| built == name)
                .map(|(_, scheme)| Arc::clone(scheme))
                .ok_or_else(|| format!("auth scheme {name} was not built"))
        })
        .collect()
}

/// A writing cache's cap on the bytes its uploads in progress hold: its retention's
/// `uploads_share` (per cent) of its `max_size` (or, in the global budget without one, of
/// `[limits] max_size`) and of its size per repository. `None` for a cache that is not writing.
fn uploads_cap(
    max_size: Option<u64>,
    global: Option<u64>,
    retention: Option<cachedaddy_api::Retention>,
) -> Option<cachedaddy_core::UploadsCap> {
    let retention = retention?;
    let share = u64::from(retention.uploads_share?);
    let part = |size: u64| size / 100 * share + size % 100 * share / 100;
    let size = max_size.or(global.filter(|_| retention.in_global_budget));
    Some(cachedaddy_core::UploadsCap {
        cache: size.map(part),
        repository: retention.max_size_per_repository.map(part),
    })
}

/// The limits the evictor's built-in policies enforce for `config`: each cache's `max_size` and
/// `max_idle`, a writing cache's retention ([`cachedaddy_api::Protocol::retention`]: its
/// default idle age, its size per repository, whether the global budget leaves it alone),
/// `[limits] max_size` and `[eviction] low_water`.
#[must_use]
pub fn eviction_limits(config: &Config, protocols: &[(CacheName, Arc<dyn Protocol>)]) -> Limits {
    Limits {
        caches: config
            .cache
            .iter()
            .map(|cache| {
                let retention = protocols
                    .iter()
                    .find(|(name, _)| *name == cache.common.name)
                    .and_then(|(_, protocol)| protocol.retention());
                CacheLimits {
                    name: cache.common.name.clone(),
                    ecosystem: cache.common.type_name.clone(),
                    max_size: cache.common.max_size.map(|size| size.0),
                    max_idle: cache
                        .common
                        .max_idle
                        .map(|idle| idle.0)
                        .or_else(|| retention.and_then(|r| r.max_idle)),
                    max_size_per_repository: retention.and_then(|r| r.max_size_per_repository),
                    outside_budget: retention.is_some_and(|r| !r.in_global_budget),
                    uploads: retention.is_some(),
                }
            })
            .collect(),
        max_size: config.limits.max_size.map(|size| size.0),
        low_water: config.eviction.low_water,
    }
}

/// Each cache and its ecosystem, whose storage the evictor reports.
#[must_use]
pub fn eviction_caches(config: &Config) -> Vec<(CacheName, String)> {
    config
        .cache
        .iter()
        .map(|cache| (cache.common.name.clone(), cache.common.type_name.clone()))
        .collect()
}

/// Starts the configured exporters on `telemetry` and the metrics they read too.
///
/// # Errors
///
/// If an exporter's `ca_file` cannot be read, or the metrics cannot start.
pub fn telemetry(
    telemetry: &Telemetry,
    config: &Config,
    built: &[(InstanceName, Arc<dyn Exporter>)],
) -> Result<Arc<Metrics>, String> {
    telemetry.start(exporters(config, built))?;
    for exporter in &config.exporter {
        tracing::info!(name = %exporter.name, r#type = exporter.type_name, "exporter ready");
    }
    Metrics::with_telemetry(telemetry).map(Arc::new)
}

/// At shutdown: the last metrics collection, then what the exporters hold, sent by `deadline`
/// (the end of the grace period), given a second at least.
pub async fn flush(telemetry: &Telemetry, metrics: &Metrics, deadline: Instant) {
    metrics.flush().await;
    telemetry
        .shutdown(deadline.max(Instant::now() + Duration::from_secs(1)))
        .await;
}

/// The configured exporters, built, as the core's telemetry starts them.
#[must_use]
pub fn exporters(
    config: &Config,
    built: &[(InstanceName, Arc<dyn Exporter>)],
) -> Vec<ExporterSpec> {
    config
        .exporter
        .iter()
        .zip(built)
        .map(|(section, (name, plugin))| ExporterSpec {
            name: name.as_str().to_owned(),
            plugin: Arc::clone(plugin),
            settings: section.export.clone(),
        })
        .collect()
}

/// What the core serves for `config`. Listeners naming a certificate ACME keeps need its
/// resolver in [`Spec::certificates`], which the caller sets from [`acme`]'s manager.
///
/// # Errors
///
/// As [`routes`].
pub fn spec(
    config: &Config,
    protocols: &[(CacheName, Arc<dyn Protocol>)],
    validators: &Validators,
    schemes: &Schemes,
) -> Result<Spec, String> {
    Ok(Spec {
        listeners: config.listener.clone(),
        admin: config.admin.clone(),
        admin_auth: resolve(&config.admin.auth, schemes)?,
        routes: routes(config, protocols, validators, schemes)?,
        certificates: Certificates::new(),
    })
}

/// What the core serves for `config` with every plugin of [`Instances`] built: [`spec`] at
/// startup.
///
/// # Errors
///
/// As [`routes`].
pub fn spec_of(config: &Config, instances: &Instances) -> Result<Spec, String> {
    spec(
        config,
        &instances.caches,
        &instances.validators,
        &instances.auth,
    )
}

/// Starts ACME for `config`'s certificates: each stored certificate is served at once, and kept
/// current in the background through the configured DNS providers, the metadata store (where
/// certificates and the account live) and the coordinator (one replica orders at a time). With no
/// `[[certificate]]` it does nothing.
///
/// # Errors
///
/// If ACME cannot start (see [`Manager::start`]).
pub async fn acme(
    config: &Config,
    instances: &Instances,
    metrics: &cachedaddy_core::Metrics,
) -> Result<Manager, String> {
    Manager::start(
        Setup {
            acme: config.acme.clone().unwrap_or_default(),
            certificates: config.certificate.clone(),
            providers: instances.dns.iter().cloned().collect(),
            metadata: Arc::clone(&instances.metadata),
            coordinator: Arc::clone(&instances.coordinator),
            pick_up: cachedaddy_acme::PICK_UP,
        },
        metrics.meter(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::routes;
    use crate::config::{self, build_caches};
    use crate::dummy;

    /// A listener address, for configurations without listeners, whose caches are on every one.
    const ANY: std::net::SocketAddr =
        std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 443);

    #[test]
    fn every_cache_is_routed_by_each_of_its_hosts() {
        let text = r#"
            [[cache]]
            name = "npm"
            type = "dummy"
            hosts = ["npm.example.org", "npm.old.example.org"]
            max_request_body = "4KiB"

            [[cache]]
            name = "pypi"
            type = "dummy"
            hosts = ["cache.example.org"]
            path_prefix = "/pypi"

            [blob]
            type = "dummy"

            [metadata]
            type = "dummy"
        "#;
        let loaded =
            config::parse(text, Vec::<(OsString, OsString)>::new(), &dummy::registry()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let protocols = runtime
            .block_on(build_caches(loaded.plugins.caches))
            .unwrap();
        let table = routes(&loaded.config, &protocols, &[], &[]).unwrap();
        assert_eq!(table.len(), 2);
        let (npm, rest) = table.route(ANY, "npm.old.example.org", "/lodash").unwrap();
        assert_eq!((npm.name.as_str(), rest), ("npm", "/lodash"));
        assert_eq!(npm.max_request_body, 4096);
        assert_eq!(npm.ecosystem, "dummy");
        let (pypi, rest) = table
            .route(ANY, "cache.example.org", "/pypi/simple/")
            .unwrap();
        assert_eq!((pypi.name.as_str(), rest), ("pypi", "/simple/"));
        assert_eq!(pypi.max_request_body, 1 << 20);
        assert!(table.route(ANY, "cache.example.org", "/npm").is_none());
    }

    #[test]
    fn a_denylist_joins_deny_and_its_file_read_when_routes_are_built() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("deny.txt");
        std::fs::write(
            &file,
            "# advisories\nevent-stream@*\nleft-pad@1.3.0  # the bad one\n",
        )
        .unwrap();
        let text = format!(
            r#"
            [[cache]]
            name = "npm"
            type = "dummy"
            hosts = ["npm.example.org"]
            deny = ["ua-parser-js@0.7.29"]
            deny_file = "{}"

            [[cache]]
            name = "pypi"
            type = "dummy"
            hosts = ["pypi.example.org"]

            [blob]
            type = "dummy"

            [metadata]
            type = "dummy"
            "#,
            file.display()
        );
        let built = |text: &str| {
            let loaded =
                config::parse(text, Vec::<(OsString, OsString)>::new(), &dummy::registry())
                    .unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let protocols = runtime
                .block_on(build_caches(loaded.plugins.caches))
                .unwrap();
            routes(&loaded.config, &protocols, &[], &[])
        };
        let table = built(&text).unwrap();
        let (npm, _) = table.route(ANY, "npm.example.org", "/x").unwrap();
        let deny = npm.deny.as_ref().unwrap();
        assert_eq!(deny.len(), 3);
        let same = |v: &str| v.to_owned();
        assert!(deny.denies("event-stream", "3.3.6", same));
        assert!(deny.denies("left-pad", "1.3.0", same));
        assert!(deny.denies("ua-parser-js", "0.7.29", same));
        assert!(!deny.denies("left-pad", "1.3.1", same));
        let (pypi, _) = table.route(ANY, "pypi.example.org", "/x").unwrap();
        assert!(pypi.deny.is_none());
        // Read again each time routes are built (a reload): a changed file, a new list.
        std::fs::write(&file, "left-pad@1.3.1\n").unwrap();
        let table = built(&text).unwrap();
        let deny = table
            .route(ANY, "npm.example.org", "/x")
            .unwrap()
            .0
            .deny
            .clone()
            .unwrap();
        assert!(deny.denies("left-pad", "1.3.1", same));
        assert!(!deny.denies("event-stream", "3.3.6", same));
        // A file that is gone, or holds a bad entry, fails the build (a reload keeps the old).
        std::fs::write(&file, "left-pad\n").unwrap();
        let error = built(&text).unwrap_err();
        assert!(error.contains("cache npm: deny"), "{error}");
        std::fs::remove_file(&file).unwrap();
        let error = built(&text).unwrap_err();
        assert!(error.contains("cannot read its deny_file"), "{error}");
    }

    #[test]
    fn eviction_limits_follow_the_configuration() {
        let text = r#"
            [limits]
            max_size = "1GiB"

            [eviction]
            low_water = 80

            [[cache]]
            name = "npm"
            type = "dummy"
            hosts = ["npm.example.org"]
            max_size = "100MiB"

            [[cache]]
            name = "pypi"
            type = "dummy"
            hosts = ["pypi.example.org"]
            max_idle = "7d"

            [blob]
            type = "dummy"

            [metadata]
            type = "dummy"
        "#;
        let loaded =
            config::parse(text, Vec::<(OsString, OsString)>::new(), &dummy::registry()).unwrap();
        let limits = super::eviction_limits(&loaded.config, &[]);
        assert_eq!((limits.max_size, limits.low_water), (Some(1 << 30), 80));
        let caches: Vec<_> = limits
            .caches
            .iter()
            .map(|c| {
                (
                    c.name.as_str(),
                    c.ecosystem.as_str(),
                    c.max_size,
                    c.max_idle,
                )
            })
            .collect();
        assert_eq!(
            caches,
            [
                ("npm", "dummy", Some(100 << 20), None),
                (
                    "pypi",
                    "dummy",
                    None,
                    Some(std::time::Duration::from_hours(168))
                ),
            ]
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let policies = runtime
            .block_on(cachedaddy_core::evict::built_in(&limits))
            .unwrap();
        let reasons: Vec<_> = policies.iter().map(|p| p.reason).collect();
        assert_eq!(reasons, ["idle-age", "max-size", "budget"]);
        assert_eq!(super::eviction_caches(&loaded.config).len(), 2);
    }

    /// A writing cache's protocol: its retention, kept outside the global budget or not.
    #[derive(Debug)]
    struct Writing(bool);

    impl cachedaddy_api::Protocol for Writing {
        fn classify(
            &self,
            _: &cachedaddy_api::Request,
        ) -> cachedaddy_api::Result<cachedaddy_api::Plan> {
            Err(cachedaddy_api::Error::NotFound)
        }
        fn retention(&self) -> Option<cachedaddy_api::Retention> {
            Some(cachedaddy_api::Retention {
                max_idle: Some(std::time::Duration::from_hours(168)),
                max_size_per_repository: Some(10 << 30),
                in_global_budget: self.0,
                uploads_share: None,
            })
        }
    }

    #[test]
    fn a_writing_caches_retention_fills_in_its_limits() {
        let text = r#"
            [limits]
            max_size = "1GiB"

            [[cache]]
            name = "actions"
            type = "dummy"
            hosts = ["actions.example.org"]

            [[cache]]
            name = "budgeted"
            type = "dummy"
            hosts = ["budgeted.example.org"]
            max_idle = "1d"

            [blob]
            type = "dummy"

            [metadata]
            type = "dummy"
        "#;
        let loaded =
            config::parse(text, Vec::<(OsString, OsString)>::new(), &dummy::registry()).unwrap();
        let name = |n: &str| cachedaddy_api::CacheName::new(n).unwrap();
        let protocols: Vec<(
            cachedaddy_api::CacheName,
            std::sync::Arc<dyn cachedaddy_api::Protocol>,
        )> = vec![
            (name("actions"), std::sync::Arc::new(Writing(false))),
            (name("budgeted"), std::sync::Arc::new(Writing(true))),
        ];
        let limits = super::eviction_limits(&loaded.config, &protocols);
        let caches: Vec<_> = limits
            .caches
            .iter()
            .map(|c| {
                (
                    c.name.as_str(),
                    c.max_idle,
                    c.max_size_per_repository,
                    c.outside_budget,
                    c.uploads,
                )
            })
            .collect();
        // Its own max_idle wins over the protocol's.
        assert_eq!(
            caches,
            [
                (
                    "actions",
                    Some(std::time::Duration::from_hours(168)),
                    Some(10 << 30),
                    true,
                    true
                ),
                (
                    "budgeted",
                    Some(std::time::Duration::from_hours(24)),
                    Some(10 << 30),
                    false,
                    true
                ),
            ]
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let policies = runtime
            .block_on(cachedaddy_core::evict::built_in(&limits))
            .unwrap();
        let reasons: Vec<_> = policies.iter().map(|p| p.reason).collect();
        assert_eq!(
            reasons,
            [
                "idle-age",
                "idle-age",
                "repository-size",
                "repository-size",
                "budget"
            ]
        );
    }

    /// The whole `serve` path with the compiled-in storage: configuration, every plugin built
    /// (fs and redb on a scratch directory, the dummy protocol), the server, one request.
    #[cfg(all(feature = "blob-fs", feature = "meta-redb"))]
    #[tokio::test]
    async fn serves_with_real_storage() {
        use std::sync::Arc;

        use cachedaddy_core::{Fetcher, Inherited, Metrics, Options, Server, connection_memory};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let scratch = tempfile::tempdir().unwrap();
        let text = format!(
            r#"
            [admin]
            address = "127.0.0.1:0"

            [[listener]]
            address = "127.0.0.1:0"

            [[cache]]
            name = "npm"
            type = "dummy"
            hosts = ["npm.example.org"]

            [blob]
            type = "fs"
            path = "{blobs}"

            [metadata]
            type = "redb"
            path = "{metadata}"

            [spool]
            path = "{spool}"
            "#,
            blobs = scratch.path().join("blobs").display(),
            metadata = scratch.path().join("metadata.redb").display(),
            spool = scratch.path().join("spool").display(),
        );
        let mut registry = crate::registry::Registry::compiled_in();
        registry.protocol.add(dummy::Protocol);
        let loaded = config::parse(&text, Vec::<(OsString, OsString)>::new(), &registry).unwrap();
        let instances = loaded.plugins.build().await.unwrap();
        let spec = super::spec(
            &loaded.config,
            &instances.caches,
            &instances.validators,
            &instances.auth,
        )
        .unwrap();
        let metrics = Arc::new(Metrics::new().unwrap());
        let config = &loaded.config;
        let fetcher = Arc::new(
            Fetcher::new(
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
            )
            .unwrap(),
        );
        let server = Server::start(
            spec,
            Arc::clone(&fetcher) as _,
            metrics,
            Inherited::default(),
        )
        .unwrap();
        let mut stream = tokio::net::TcpStream::connect(server.addresses().await[0])
            .await
            .unwrap();
        stream
            .write_all(
                b"GET /lodash HTTP/1.1\r\nHost: npm.example.org\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        // The dummy protocol has no rules, so the request is classified as not found.
        assert!(reply.starts_with("HTTP/1.1 404 "), "{reply}");
        assert!(reply.ends_with("\r\n\r\nnot found\n"), "{reply}");
        assert_eq!(
            server.shutdown(std::time::Duration::from_secs(1)).await.cut,
            0
        );
        fetcher.shutdown().await;
        drop(fetcher);
        drop(instances);
    }

    #[test]
    fn a_writing_caches_uploads_are_capped_at_its_share_of_its_sizes() {
        use cachedaddy_core::UploadsCap;
        let retention = |share: u8, in_global_budget: bool| {
            Some(cachedaddy_api::Retention {
                max_idle: None,
                max_size_per_repository: Some(10 << 30),
                in_global_budget,
                uploads_share: Some(share),
            })
        };
        assert_eq!(
            super::uploads_cap(Some(12 << 30), Some(1 << 40), retention(50, false)),
            Some(UploadsCap {
                cache: Some(6 << 30),
                repository: Some(5 << 30),
            })
        );
        // Without its own size, the global one only when the global budget may evict it.
        let global = |in_budget| {
            super::uploads_cap(None, Some(1000), retention(25, in_budget)).map(|cap| cap.cache)
        };
        assert_eq!((global(false), global(true)), (Some(None), Some(Some(250))));
        assert_eq!(
            super::uploads_cap(Some(199), None, retention(50, false)).map(|cap| cap.cache),
            Some(Some(99))
        );
        assert_eq!(super::uploads_cap(Some(1 << 30), None, None), None);
    }
}
