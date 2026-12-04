//! The configuration: one TOML file, environment overrides, validated in full before use.
//!
//! [`load`] reads, overrides and validates without side effects, so a reload is the same call: on
//! SIGHUP the new configuration is loaded beside the running one, and a bad one is rejected.

use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use cachedaddy_acme::config::{Acme, Certificate};
use cachedaddy_api::{
    AuthScheme, BlobStore, ByteSize, CacheName, Coordinator, Dns01Provider, Exporter,
    HumanDuration, InstanceName, JobTokenValidator, MetadataStore, Protocol, Secret,
};
pub use cachedaddy_core::min_age::{Defaults as MinAgeDefaults, Settings as MinAgeSettings};
use cachedaddy_core::net::sockets_clash;
pub use cachedaddy_core::net::{AddrPrefix, Host, PathPrefix};
pub use cachedaddy_core::settings::{
    Admin, Docs, Eviction, Export, Fetch, Internal, Listener, Outbound, Shutdown, Spool, Stats,
    Tls, TlsSource, Touches,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use crate::overrides;
use crate::registry::{Builder, PrepareError, Registry, Slot};
use crate::secrets::Files;

/// The top-level sections.
const SECTIONS: [&str; 23] = [
    "log",
    "limits",
    "admin",
    "docs",
    "internal",
    "shutdown",
    "outbound",
    "handover",
    "spool",
    "touches",
    "eviction",
    "stats",
    "min_age",
    "listener",
    "cache",
    "blob",
    "metadata",
    "coordination",
    "exporter",
    "acme",
    "certificate",
    "dns",
    "auth",
];

/// The keys of a `[[cache]]` table the core reads; every other key is the protocol plugin's.
const CACHE_KEYS: [&str; 16] = [
    "name",
    "type",
    "hosts",
    "path_prefix",
    "listeners",
    "allow",
    "max_size",
    "max_idle",
    "max_request_body",
    "fetch",
    "job_token",
    "auth",
    "anonymous_from",
    "min_age",
    "deny",
    "deny_file",
];

/// The keys of an `[[exporter]]` table the core reads; every other key is the exporter plugin's.
const EXPORTER_KEYS: [&str; 10] = [
    "name",
    "type",
    "queue_size",
    "batch_size",
    "batch_interval",
    "timeout",
    "ca_file",
    "access",
    "access_sample",
    "access_slow",
];

/// The coordinator when `[coordination]` is left out: leases within this process.
const IN_PROCESS: &str = "in-process";

/// The range `max_header_size` must be in.
const HEADER_SIZES: std::ops::RangeInclusive<u64> = (1 << 10)..=(1 << 20);

/// A validated configuration, as `check-config` prints it.
#[derive(Debug, Serialize)]
pub struct Config {
    /// `[log]`.
    pub log: Log,
    /// `[limits]`.
    pub limits: Limits,
    /// `[admin]`.
    pub admin: Admin,
    /// `[docs]`: the documents a deployment serves about itself.
    pub docs: Docs,
    /// `[internal]`: the listener other replicas stream in-flight fetches from; off if absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub internal: Option<Internal>,
    /// `[shutdown]`.
    pub shutdown: Shutdown,
    /// `[outbound]`: the key exchange the connections cachedaddy makes offer.
    pub outbound: Outbound,
    /// `[handover]`: lets a new process take over from this one; off if absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handover: Option<Handover>,
    /// `[spool]`.
    pub spool: Spool,
    /// `[touches]`.
    pub touches: Touches,
    /// `[eviction]`.
    pub eviction: Eviction,
    /// `[stats]`.
    pub stats: Stats,
    /// `[min_age]`: the minimum release age of every cache that sets none of its own.
    #[serde(skip_serializing_if = "min_age_unset")]
    pub min_age: MinAgeDefaults,
    /// `[[listener]]`.
    pub listener: Vec<Listener>,
    /// `[[cache]]`.
    pub cache: Vec<Cache>,
    /// `[blob]`.
    pub blob: Backend,
    /// `[metadata]`.
    pub metadata: Backend,
    /// `[coordination]`: `in-process` when left out.
    pub coordination: Backend,
    /// `[[exporter]]`.
    pub exporter: Vec<Named>,
    /// `[acme]`: the ACME server and account, needed by any `[[certificate]]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acme: Option<Acme>,
    /// `[[certificate]]`: certificates ACME keeps.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub certificate: Vec<Certificate>,
    /// `[[dns]]`: the DNS-01 providers certificates name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dns: Vec<Named>,
    /// `[[auth]]`: the auth schemes caches name in their `auth`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub auth: Vec<Named>,
    /// `[blob]`, `[metadata]`, `[coordination]`, `[[exporter]]` and `[[dns]]` as written, after the
    /// environment overrides: their printed settings hide secrets, so a reload compares these
    /// too.
    #[serde(skip)]
    pub plugin_sections: Table,
}

/// The suffix of the [`Config::plugin_sections`] entry holding what a section's secret files held.
const FILES: &str = "#files";

/// The sections a reload does not apply, as [`restart_only_changes`] names them. Of `[log]`,
/// only `level` applies on a reload.
pub const RESTART_ONLY: [&str; 16] = [
    "log",
    "limits",
    "internal",
    "outbound",
    "handover",
    "spool",
    "touches",
    "eviction",
    "stats",
    "blob",
    "metadata",
    "coordination",
    "exporter",
    "acme",
    "certificate",
    "dns",
];

/// The sections of [`RESTART_ONLY`] in which `reloaded` differs from `running`: their values,
/// defaults filled in; for the plugin sections also as written, so a changed secret counts.
#[must_use]
pub fn restart_only_changes(running: &Config, reloaded: &Config) -> Vec<&'static str> {
    let plugin = |name: &str| {
        let files = format!("{name}{FILES}");
        running.plugin_sections.get(name) != reloaded.plugin_sections.get(name)
            || running.plugin_sections.get(&files) != reloaded.plugin_sections.get(&files)
    };
    let backend = |a: &Backend, b: &Backend| a.type_name == b.type_name && a.settings == b.settings;
    let exporters = running.exporter.len() == reloaded.exporter.len()
        && running
            .exporter
            .iter()
            .zip(&reloaded.exporter)
            .all(|(a, b)| {
                a.name == b.name
                    && a.type_name == b.type_name
                    && a.export == b.export
                    && a.settings == b.settings
            });
    let providers = running.dns.len() == reloaded.dns.len()
        && running.dns.iter().zip(&reloaded.dns).all(|(a, b)| {
            a.name == b.name && a.type_name == b.type_name && a.settings == b.settings
        });
    let changed = [
        running.log.format != reloaded.log.format || running.log.access != reloaded.log.access,
        running.limits != reloaded.limits,
        running.internal != reloaded.internal,
        running.outbound != reloaded.outbound,
        running.handover != reloaded.handover,
        running.spool != reloaded.spool,
        running.touches != reloaded.touches,
        running.eviction != reloaded.eviction,
        running.stats != reloaded.stats,
        !backend(&running.blob, &reloaded.blob) || plugin("blob"),
        !backend(&running.metadata, &reloaded.metadata) || plugin("metadata"),
        !backend(&running.coordination, &reloaded.coordination) || plugin("coordination"),
        !exporters || plugin("exporter"),
        running.acme != reloaded.acme,
        running.certificate != reloaded.certificate,
        !providers || plugin("dns"),
    ];
    RESTART_ONLY
        .into_iter()
        .zip(changed)
        .filter_map(|(name, changed)| changed.then_some(name))
        .collect()
}

/// `[handover]`: a new process (`serve --handover`) takes over from the one serving, which
/// stops accepting and drains once the new one is ready. Linux only. See `crate::handover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handover {
    /// The control socket: the serving process listens on it; a process taking over connects.
    pub socket: PathBuf,
    /// How long each step of a handover may take before it is given up.
    #[serde(default = "Handover::default_timeout")]
    pub timeout: HumanDuration,
}

impl Handover {
    /// 30 seconds.
    #[must_use]
    pub const fn default_timeout() -> HumanDuration {
        HumanDuration(std::time::Duration::from_secs(30))
    }

    /// What is wrong with it, by key (`.` for the section).
    fn problems(&self) -> Vec<(&'static str, String)> {
        let mut problems = Vec::new();
        if !cfg!(target_os = "linux") {
            problems.push((
                ".",
                "the handover is Linux-only; restart instead (see docs/design.md)".to_owned(),
            ));
        }
        if !self.socket.is_absolute() {
            problems.push(("socket", "must be an absolute path".to_owned()));
        }
        if self.socket.as_os_str().len() > MAX_SOCKET_PATH {
            problems.push((
                "socket",
                format!("must be at most {MAX_SOCKET_PATH} bytes long"),
            ));
        }
        if self.timeout.0.is_zero() {
            problems.push(("timeout", "must be longer than 0ms".to_owned()));
        }
        problems
    }
}

/// The longest `[handover] socket`: a Unix socket's address holds 107 bytes, and the socket a
/// process taking over binds beside it adds a dot and a process id (up to 10 digits).
const MAX_SOCKET_PATH: usize = 96;

/// `[log]`: logs to stdout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Log {
    /// `json` (the default) or `pretty`.
    pub format: LogFormat,
    /// Which events to log: a mode, `debug`, `info` (the default), `warning` (or `warn`),
    /// `error`, or `trace` for developers; or, an advanced use, `tracing` filter directives
    /// (`info,cachedaddy::fetch=debug`). `serve --log-level` overrides it; a reload applies it.
    pub level: String,
    /// Whether stdout gets the access lines (target `cachedaddy::access`) the level shows: all
    /// at `info`, failed and 4xx requests' at `warning`, failed ones' at `error`.
    pub access: bool,
}

impl Default for Log {
    fn default() -> Self {
        Self {
            format: LogFormat::Json,
            level: "info".to_owned(),
            access: true,
        }
    }
}

/// How log lines are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// One JSON object per line.
    Json,
    /// Multi-line, for people.
    Pretty,
}

/// `[limits]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// The memory cap shared by the hot index, metadata caches and buffers (R28).
    pub memory: ByteSize,
    /// The global storage budget: past it, the least recently used blobs go (R31). None if unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_size: Option<ByteSize>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory: ByteSize(1 << 30),
            max_size: None,
        }
    }
}

/// One `[[cache]]`: the core's keys and the protocol plugin's settings, side by side in one table.
#[derive(Debug, Serialize)]
pub struct Cache {
    /// The keys the core reads.
    #[serde(flatten)]
    pub common: CacheCommon,
    /// The plugin's settings, resolved, secrets redacted.
    #[serde(flatten)]
    pub settings: Table,
    /// Its job-token validator (`[cache.job_token]`), for a cache that takes writes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_token: Option<Backend>,
}

/// The keys of a cache the core reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheCommon {
    /// Unique among caches.
    pub name: CacheName,
    /// The protocol plugin.
    #[serde(rename = "type")]
    pub type_name: String,
    /// The hostnames it answers to; more than one are aliases (R16).
    pub hosts: Vec<Host>,
    /// The path it answers under on those hosts; `/` by default.
    #[serde(default)]
    pub path_prefix: PathPrefix,
    /// The `[[listener]]`s it answers on, by name (an unnamed listener's name is its address);
    /// every listener when left out, which loading fills in so `check-config` shows them. On any
    /// other listener the cache does not exist: its requests get the 404 of an unknown host.
    #[serde(default)]
    pub listeners: Option<Vec<String>>,
    /// Client address prefixes allowed, besides the listener's; empty allows all.
    #[serde(default)]
    pub allow: Vec<AddrPrefix>,
    /// Its own storage cap (R31).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<ByteSize>,
    /// Entries unused for longer are evicted (R31).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_idle: Option<HumanDuration>,
    /// The largest request body the cache reads (git's `upload-pack` negotiation, the Actions
    /// cache API); larger gets 413.
    #[serde(default = "default_max_request_body")]
    pub max_request_body: ByteSize,
    /// How it talks to its upstreams: timeouts, redirects, negative and stale caching, upstream
    /// credentials.
    #[serde(default)]
    pub fetch: Fetch,
    /// The `[[auth]]` schemes whose principals may use it (R42); empty (the default) admits
    /// anyone its allowlists do. Any one scheme allowing a request's credential is enough.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth: Vec<InstanceName>,
    /// Client address prefixes whose requests may come without a credential (R42), admitted as
    /// the principal `anonymous`; everyone else authenticates. Only with `auth`. A credential
    /// sent from them is still checked: a refused one is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anonymous_from: Vec<AddrPrefix>,
    /// Its minimum release age: versions released more recently are held back (see
    /// `[min_age]`, whose keys it overrides).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_age: Option<MinAgeSettings>,
    /// Versions never served: `<package>@<version>` or `<package>@*`. They are left out of the
    /// documents that list them, where the protocol rewrites those, and every download of one is
    /// refused (403).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
    /// A file of more such entries, one a line (`#` comments), read at startup and on every
    /// reload (SIGHUP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_file: Option<std::path::PathBuf>,
}

/// Whether `[min_age]` is as if left out, so `check-config` prints none.
fn min_age_unset(defaults: &MinAgeDefaults) -> bool {
    *defaults == MinAgeDefaults::default()
}

const fn default_max_request_body() -> ByteSize {
    ByteSize(1 << 20)
}

/// `[blob]`, `[metadata]` or `[coordination]`: the one backend of its kind.
#[derive(Debug, Serialize)]
pub struct Backend {
    /// The plugin.
    #[serde(rename = "type")]
    pub type_name: String,
    /// The plugin's settings, resolved, secrets redacted.
    #[serde(flatten)]
    pub settings: Table,
}

/// One of several plugin instances of a kind: an `[[exporter]]`.
#[derive(Debug, Serialize)]
pub struct Named {
    /// Unique among its kind; the `type` if not given.
    pub name: InstanceName,
    /// The plugin.
    #[serde(rename = "type")]
    pub type_name: String,
    /// How the core queues and sends its telemetry.
    #[serde(flatten)]
    pub export: Export,
    /// The plugin's settings, resolved, secrets redacted.
    #[serde(flatten)]
    pub settings: Table,
}

/// A configuration that has been validated, and builders for its plugin instances.
#[derive(Debug)]
pub struct Loaded {
    /// The configuration.
    pub config: Config,
    /// One builder per configured plugin instance.
    pub plugins: Plugins,
    /// What is allowed but probably unwise, at a key: `check-config` prints these, and `serve`
    /// logs them at startup and on every reload.
    pub warnings: Vec<Problem>,
}

/// Builders for every configured plugin instance.
#[derive(Debug)]
pub struct Plugins {
    /// One per cache, in configuration order.
    pub caches: Vec<(CacheName, Builder<dyn Protocol>)>,
    /// The blob store.
    pub blob: Builder<dyn BlobStore>,
    /// The metadata store.
    pub metadata: Builder<dyn MetadataStore>,
    /// `[metadata]` as written, to open the store again.
    pub metadata_section: MetadataSection,
    /// The coordinator.
    pub coordinator: Builder<dyn Coordinator>,
    /// One per exporter, in configuration order.
    pub exporters: Vec<(InstanceName, Builder<dyn Exporter>)>,
    /// One per DNS-01 provider, in configuration order.
    pub dns: Vec<(InstanceName, Builder<dyn Dns01Provider>)>,
    /// One per cache that names a job-token validator.
    pub validators: Vec<(CacheName, Builder<dyn JobTokenValidator>)>,
    /// One per `[[auth]]`, in configuration order.
    pub auth: Vec<(InstanceName, Builder<dyn AuthScheme>)>,
}

/// Every configured plugin instance, built.
#[derive(Debug)]
pub struct Instances {
    /// One per cache, in configuration order.
    pub caches: Vec<(CacheName, Arc<dyn Protocol>)>,
    /// The blob store.
    pub blob: Arc<dyn BlobStore>,
    /// The metadata store.
    pub metadata: Arc<dyn MetadataStore>,
    /// The coordinator.
    pub coordinator: Arc<dyn Coordinator>,
    /// One per exporter, in configuration order.
    pub exporters: Vec<(InstanceName, Arc<dyn Exporter>)>,
    /// One per DNS-01 provider, in configuration order.
    pub dns: Vec<(InstanceName, Arc<dyn Dns01Provider>)>,
    /// One per cache that names a job-token validator.
    pub validators: Vec<(CacheName, Arc<dyn JobTokenValidator>)>,
    /// One per `[[auth]]`, in configuration order.
    pub auth: Vec<(InstanceName, Arc<dyn AuthScheme>)>,
}

impl Plugins {
    /// Builds every instance: storage first, then exporters, then caches.
    ///
    /// # Errors
    ///
    /// The first instance that fails to build, named by its section.
    pub async fn build(self) -> Result<Instances, BuildError> {
        self.build_with(None).await
    }

    /// [`Plugins::build`] with the metadata store already open (as a process taking over opens
    /// it, once the old one has closed it); its builder is dropped unused.
    ///
    /// # Errors
    ///
    /// The first instance that fails to build, named by its section.
    pub async fn build_using(
        self,
        metadata: Arc<dyn MetadataStore>,
    ) -> Result<Instances, BuildError> {
        self.build_with(Some(metadata)).await
    }

    async fn build_with(
        self,
        metadata: Option<Arc<dyn MetadataStore>>,
    ) -> Result<Instances, BuildError> {
        let failed = |section: String| move |source| BuildError { section, source };
        let blob = self.blob.build().await.map_err(failed("blob".to_owned()))?;
        let metadata = match metadata {
            Some(metadata) => metadata,
            None => self
                .metadata
                .build()
                .await
                .map_err(failed("metadata".to_owned()))?,
        };
        let coordinator = self
            .coordinator
            .build()
            .await
            .map_err(failed("coordination".to_owned()))?;
        let mut exporters = Vec::new();
        for (name, builder) in self.exporters {
            let built = builder
                .build()
                .await
                .map_err(failed(format!("exporter.{name}")))?;
            exporters.push((name, built));
        }
        let mut dns = Vec::new();
        for (name, builder) in self.dns {
            let built = builder
                .build()
                .await
                .map_err(failed(format!("dns.{name}")))?;
            dns.push((name, built));
        }
        let caches = build_caches(self.caches).await?;
        let validators = build_validators(self.validators).await?;
        let auth = build_auth(self.auth).await?;
        Ok(Instances {
            caches,
            blob,
            metadata,
            coordinator,
            exporters,
            dns,
            validators,
            auth,
        })
    }
}

/// `[metadata]` as written, after the environment overrides: what opens the store again, as a
/// process whose handover failed does once the new process has let it go.
#[derive(Debug, Clone)]
pub struct MetadataSection(Table);

impl MetadataSection {
    /// A builder for the store, from `registry`; its `_file` secrets are read again.
    ///
    /// # Errors
    ///
    /// If the section no longer prepares (a secret file gone), with why.
    pub fn builder(&self, registry: &Registry) -> Result<Builder<dyn MetadataStore>, String> {
        let (core, settings) = split(self.0.clone(), &["type"]);
        let mut p = Problems::default();
        plugin(&core, settings, "metadata", &registry.metadata, &mut p)
            .map(|(_, builder)| builder)
            .ok_or_else(|| {
                p.0.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            })
    }
}

/// Builds the caches' protocol instances alone, as a reload does: storage and exporters keep
/// running.
///
/// # Errors
///
/// The first cache that fails to build.
pub async fn build_caches(
    caches: Vec<(CacheName, Builder<dyn Protocol>)>,
) -> Result<Vec<(CacheName, Arc<dyn Protocol>)>, BuildError> {
    let mut built = Vec::new();
    for (name, builder) in caches {
        let protocol = builder.build().await.map_err(|source| BuildError {
            section: format!("cache.{name}"),
            source,
        })?;
        built.push((name, protocol));
    }
    Ok(built)
}

/// Builds the caches' job-token validators, as a reload does too.
///
/// # Errors
///
/// The first validator that fails to build.
pub async fn build_validators(
    validators: Vec<(CacheName, Builder<dyn JobTokenValidator>)>,
) -> Result<Vec<(CacheName, Arc<dyn JobTokenValidator>)>, BuildError> {
    let mut built = Vec::new();
    for (name, builder) in validators {
        let validator = builder.build().await.map_err(|source| BuildError {
            section: format!("cache.{name}.job_token"),
            source,
        })?;
        built.push((name, validator));
    }
    Ok(built)
}

/// Builds the `[[auth]]` schemes, as a reload does too.
///
/// # Errors
///
/// The first scheme that fails to build.
pub async fn build_auth(
    schemes: Vec<(InstanceName, Builder<dyn AuthScheme>)>,
) -> Result<Vec<(InstanceName, Arc<dyn AuthScheme>)>, BuildError> {
    let mut built = Vec::new();
    for (name, builder) in schemes {
        let scheme = builder.build().await.map_err(|source| BuildError {
            section: format!("auth.{name}"),
            source,
        })?;
        built.push((name, scheme));
    }
    Ok(built)
}

/// A plugin instance that failed to start.
#[derive(Debug, thiserror::Error)]
#[error("{section} failed to start: {source}")]
pub struct BuildError {
    /// Its section, such as `cache.npm`.
    pub section: String,
    /// The plugin's error.
    pub source: cachedaddy_api::Error,
}

/// One thing wrong with a configuration, at a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The key path (`cache.npm.max_size`, `listener[0].address`) or the environment variable;
    /// empty for a syntax error, whose message says where.
    pub key: String,
    /// What is wrong.
    pub message: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.key.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.key, self.message)
        }
    }
}

/// Why a configuration could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    /// The file could not be read.
    #[error("cannot read the configuration {}: {source}", path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// Why.
        source: std::io::Error,
    },
    /// The configuration is invalid.
    #[error("the configuration {} is invalid:{}", path.display(), list(problems))]
    Invalid {
        /// The file.
        path: PathBuf,
        /// Everything wrong with it.
        problems: Vec<Problem>,
    },
}

fn list(problems: &[Problem]) -> String {
    problems.iter().fold(String::new(), |mut text, problem| {
        let _ = write!(text, "\n  {}", problem.to_string().replace('\n', "\n    "));
        text
    })
}

/// Reads the configuration at `path`, applies the `CACHEDADDY_` variables among `vars`, and
/// validates all of it against the plugins in `registry`.
///
/// # Errors
///
/// [`LoadError::Read`] if the file cannot be read; [`LoadError::Invalid`] with every problem
/// found.
pub fn load(
    path: &Path,
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    registry: &Registry,
) -> Result<Loaded, LoadError> {
    let text = std::fs::read_to_string(path).map_err(|source| LoadError::Read {
        path: path.to_owned(),
        source,
    })?;
    parse(&text, vars, registry).map_err(|problems| LoadError::Invalid {
        path: path.to_owned(),
        problems,
    })
}

/// [`load`] for configuration text.
///
/// # Errors
///
/// Every problem found.
pub fn parse(
    text: &str,
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    registry: &Registry,
) -> Result<Loaded, Vec<Problem>> {
    let mut table: Table = text.parse().map_err(|error: toml::de::Error| {
        vec![Problem {
            key: String::new(),
            message: error.to_string().trim_end().to_owned(),
        }]
    })?;
    let mut problems = Problems::default();
    overrides::apply(&mut table, vars, &mut problems);
    let loaded = sections(table, registry, &mut problems);
    match loaded {
        Some(loaded) if problems.0.is_empty() => Ok(loaded),
        _ => Err(problems.0),
    }
}

/// Renders a configuration as `check-config` prints it: TOML, defaults filled in, secrets
/// redacted.
///
/// # Errors
///
/// If it cannot be written as TOML, which would be a bug.
pub fn render(config: &Config) -> Result<String, toml::ser::Error> {
    toml::to_string(config)
}

#[expect(
    clippy::too_many_lines,
    reason = "one arm per section, read in one place"
)]
fn sections(mut table: Table, registry: &Registry, p: &mut Problems) -> Option<Loaded> {
    // Read first: it names the owner of the leases `[coordination]` holds.
    let internal = table
        .remove("internal")
        .and_then(|value| p.parse::<Internal>(value, "internal"));
    for required in ["blob", "metadata"] {
        if !table.contains_key(required) {
            p.push(
                required,
                format!("missing: every configuration names its {required} store, as `[{required}]` with a `type`"),
            );
        }
    }
    let mut log = Log::default();
    let mut limits = Limits::default();
    let mut admin = Admin::default();
    let mut docs = Docs::default();
    let mut shutdown = Shutdown::default();
    let mut outbound = Outbound::default();
    let mut handover = None;
    let mut spool = Spool::default();
    let mut touches = Touches::default();
    let mut eviction = Eviction::default();
    let mut stats = Stats::default();
    let mut min_age = MinAgeDefaults::default();
    let mut listeners = Vec::new();
    let mut caches = Vec::new();
    let mut blob = None;
    let mut metadata = None;
    let mut coordination = None;
    let mut exporters = Vec::new();
    let mut acme = None;
    let mut certificates = Vec::new();
    let mut providers = Vec::new();
    let mut validators = Vec::new();
    let mut schemes = Vec::new();
    // Every `[[auth]]` name written, valid or not, so a cache naming one whose settings are
    // wrong is not told it does not exist.
    let mut declared = Vec::new();
    let mut plugin_sections = Table::new();
    for (key, value) in table {
        let plugin_section = matches!(
            key.as_str(),
            "blob" | "metadata" | "coordination" | "exporter" | "dns"
        );
        if plugin_section {
            plugin_sections.insert(key.clone(), value.clone());
        }
        let reads = p.1.len();
        match key.as_str() {
            "log" => log = p.parse(value, "log").unwrap_or_default(),
            "limits" => limits = p.parse(value, "limits").unwrap_or_default(),
            "admin" => admin = p.parse(value, "admin").unwrap_or_default(),
            "docs" => docs = p.parse(value, "docs").unwrap_or_default(),
            "shutdown" => shutdown = p.parse(value, "shutdown").unwrap_or_default(),
            "outbound" => outbound = p.parse(value, "outbound").unwrap_or_default(),
            "handover" => handover = p.parse::<Handover>(value, "handover"),
            "spool" => spool = p.parse(value, "spool").unwrap_or_default(),
            "touches" => touches = p.parse(value, "touches").unwrap_or_default(),
            "eviction" => eviction = p.parse(value, "eviction").unwrap_or_default(),
            "stats" => stats = p.parse(value, "stats").unwrap_or_default(),
            "min_age" => min_age = p.parse(value, "min_age").unwrap_or_default(),
            "listener" => {
                for (label, item) in p.elements(value, "listener", Naming::Name) {
                    if let Some(listener) = p.parse(Value::Table(item), &label) {
                        listeners.push((label, listener));
                    }
                }
            }
            "cache" => {
                for (label, item) in p.elements(value, "cache", Naming::Name) {
                    if let Some((cache, validator)) = cache(item, &label, registry, p) {
                        if let Some(validator) = validator {
                            validators.push((cache.0.common.name.clone(), validator));
                        }
                        caches.push((label, cache));
                    }
                }
            }
            "blob" => {
                blob = p
                    .table(value, "blob")
                    .and_then(|t| backend(t, "blob", &registry.blob, p));
            }
            "metadata" => {
                metadata = p.table(value, "metadata").and_then(|t| {
                    let section = MetadataSection(t.clone());
                    backend(t, "metadata", &registry.metadata, p).map(|built| (built, section))
                });
            }
            "coordination" => {
                coordination = Some(
                    p.table(value, "coordination")
                        .map(|t| with_owner(t, internal.as_ref(), p))
                        .and_then(|t| backend(t, "coordination", &registry.coordinator, p)),
                );
            }
            "exporter" => {
                for (label, item) in p.elements(value, "exporter", Naming::NameOrType) {
                    if let Some(exporter) = named(item, &label, &registry.exporter, p) {
                        exporters.push((label, exporter));
                    }
                }
            }
            "acme" => acme = p.parse::<Acme>(value, "acme"),
            "certificate" => {
                for (label, item) in p.elements(value, "certificate", Naming::Name) {
                    if let Some(certificate) = p.parse::<Certificate>(Value::Table(item), &label) {
                        certificates.push((label, certificate));
                    }
                }
            }
            "dns" => {
                for (label, item) in p.elements(value, "dns", Naming::NameOrType) {
                    if let Some(provider) = named(item, &label, &registry.dns, p) {
                        providers.push((label, provider));
                    }
                }
            }
            "auth" => {
                for (label, item) in p.elements(value, "auth", Naming::NameOrType) {
                    if let Some(name) = item.get("name").or_else(|| item.get("type"))
                        && let Some(name) = name.as_str()
                    {
                        declared.push(name.to_owned());
                    }
                    if let Some(scheme) = named(item, &label, &registry.auth, p) {
                        schemes.push((label, scheme));
                    }
                }
            }
            _ => p.push(
                &key,
                format!("unknown section; the sections are {}", SECTIONS.join(", ")),
            ),
        }
        // What its secret files held counts as written, so a changed file is a changed section.
        if plugin_section && p.1.len() > reads {
            let files = p.1[reads..]
                .iter()
                .map(|(path, secret)| (path.clone(), Value::String(secret.expose().to_owned())))
                .collect();
            plugin_sections.insert(format!("{key}{FILES}"), Value::Table(files));
        }
    }
    for (key, message) in handover.iter().flat_map(Handover::problems) {
        p.push(&join("handover", key), message);
    }
    if touches.interval.0.is_zero() {
        p.push("touches.interval", "must be longer than 0ms");
    }
    for (key, message) in eviction.problems() {
        p.push(&format!("eviction.{key}"), message);
    }
    for (key, message) in stats.problems() {
        p.push(&format!("stats.{key}"), message);
    }
    check(&log, &admin, &listeners, &caches, &exporters, p);
    let warnings = check_listeners(&listeners, &mut caches, p);
    if let Some(internal) = &internal {
        // Unknown when `[coordination]` itself is wrong: that is reported already.
        let replicated = match &coordination {
            None => Some(false),
            Some(None) => None,
            Some(Some((backend, _))) => Some(backend.type_name == "postgres"),
        };
        check_internal(internal, &admin, &listeners, replicated, p);
    }
    check_tls(acme.as_ref(), &certificates, &providers, &listeners, p);
    check_auth(&admin, &listeners, &caches, &schemes, &declared, p);
    check_job_token_reach(&listeners, &caches, p);
    let coordination = coordination.unwrap_or_else(|| {
        let mut table = Table::new();
        table.insert("type".to_owned(), Value::String(IN_PROCESS.to_owned()));
        backend(table, "coordination", &registry.coordinator, p)
    });
    let (blob, blob_builder) = blob?;
    let ((metadata, metadata_builder), metadata_section) = metadata?;
    let (coordination, coordinator_builder) = coordination?;
    let (cache, cache_builders): (Vec<_>, Vec<_>) = caches
        .into_iter()
        .map(|(_, (cache, builder))| {
            let name = cache.common.name.clone();
            (cache, (name, builder))
        })
        .unzip();
    let (dns, dns_builders): (Vec<_>, Vec<_>) = providers
        .into_iter()
        .map(|(_, (provider, builder))| {
            let name = provider.name.clone();
            (provider, (name, builder))
        })
        .unzip();
    let (exporter, exporter_builders): (Vec<_>, Vec<_>) = exporters
        .into_iter()
        .map(|(_, (exporter, builder))| {
            let name = exporter.name.clone();
            (exporter, (name, builder))
        })
        .unzip();
    let (auth, auth_builders): (Vec<_>, Vec<_>) = schemes
        .into_iter()
        .map(|(_, (scheme, builder))| {
            let name = scheme.name.clone();
            (scheme, (name, builder))
        })
        .unzip();
    Some(Loaded {
        config: Config {
            log,
            limits,
            admin,
            docs,
            internal,
            shutdown,
            outbound,
            handover,
            spool,
            touches,
            eviction,
            stats,
            min_age,
            listener: listeners
                .into_iter()
                .map(|(_, listener)| listener)
                .collect(),
            cache,
            blob,
            metadata,
            coordination,
            exporter,
            acme,
            certificate: certificates
                .into_iter()
                .map(|(_, certificate)| certificate)
                .collect(),
            dns,
            auth,
            plugin_sections,
        },
        plugins: Plugins {
            caches: cache_builders,
            blob: blob_builder,
            metadata: metadata_builder,
            metadata_section,
            coordinator: coordinator_builder,
            exporters: exporter_builders,
            dns: dns_builders,
            validators,
            auth: auth_builders,
        },
        warnings,
    })
}

/// Checks the listeners' names and the caches' `listeners`, and fills in a cache's left-out
/// `listeners` with every listener's name. Returns the warnings: a cache that takes credentials
/// reachable over plain HTTP.
///
/// That is a warning, not an error: a plain listener is also how cachedaddy runs behind a
/// TLS-terminating proxy, and on a trusted network or loopback it may be what is wanted. A
/// listener with `trusted_proxies` is taken to sit behind such a proxy and is not warned about.
fn check_listeners(
    listeners: &[Labelled<Listener>],
    caches: &mut [Labelled<(Cache, Builder<dyn Protocol>)>],
    p: &mut Problems,
) -> Vec<Problem> {
    let names: Vec<String> = listeners.iter().map(|(_, l)| l.name()).collect();
    for (i, (label, listener)) in listeners.iter().enumerate() {
        if listener.name.is_some() && names[..i].contains(&names[i]) {
            p.push(
                &format!("{label}.name"),
                format!("another listener is named {:?}", names[i]),
            );
        }
    }
    let mut warnings = Vec::new();
    for (label, (cache, _)) in caches.iter_mut() {
        let common = &mut cache.common;
        let key = format!("{label}.listeners");
        match &common.listeners {
            // Without listeners there is nothing to list; left out still means every one.
            None if names.is_empty() => {}
            None => common.listeners = Some(names.clone()),
            Some(chosen) if chosen.is_empty() => p.push(
                &key,
                "names no listener, so no client could reach the cache; name at least one, \
                 or leave the key out for every listener",
            ),
            Some(chosen) => {
                for (j, name) in chosen.iter().enumerate() {
                    if !names.contains(name) {
                        p.push(
                            &format!("{key}[{j}]"),
                            if names.is_empty() {
                                format!("no [[listener]] is named {name:?}; there are none")
                            } else {
                                format!(
                                    "no [[listener]] is named {name:?}; there are {}",
                                    names.join(", ")
                                )
                            },
                        );
                    }
                }
            }
        }
        let credentials = if !common.auth.is_empty() {
            "client credentials, by `auth`"
        } else if cache.job_token.is_some() || common.type_name == "actions" {
            "the Actions cache's job tokens"
        } else {
            continue;
        };
        let chosen = common.listeners.as_deref().unwrap_or_default();
        for (name, (_, listener)) in names.iter().zip(listeners) {
            if chosen.contains(name)
                && listener.tls.is_none()
                && listener.trusted_proxies.is_empty()
            {
                warnings.push(Problem {
                    key: key.clone(),
                    message: format!(
                        "it takes {credentials}, and listener {name:?} serves it over plain HTTP, \
                         where they cross the network unencrypted; list only TLS listeners here, \
                         or give that listener `tls`, or `trusted_proxies` if a TLS-terminating \
                         proxy is in front of it"
                    ),
                });
            }
        }
    }
    warnings
}

/// A cache whose `github` job tokens any repository could present must name whose it takes.
/// GitHub signs runtime tokens for every repository on github.com, so a cache reachable from
/// anywhere sets `repository_owner_ids` or `repository_ids` in `[cache.job_token]`, unless it is
/// reachable only from private addresses ([`AddrPrefix::is_private`]): its own `allow`, or the
/// `allow` of every listener it answers on, lists private prefixes only.
fn check_job_token_reach(
    listeners: &[Labelled<Listener>],
    caches: &[Labelled<(Cache, Builder<dyn Protocol>)>],
    p: &mut Problems,
) {
    let private =
        |allow: &[AddrPrefix]| !allow.is_empty() && allow.iter().all(AddrPrefix::is_private);
    for (label, (cache, _)) in caches {
        let Some(token) = &cache.job_token else {
            continue;
        };
        if token.type_name != "github" {
            continue;
        }
        let listed = ["repository_owner_ids", "repository_ids"]
            .iter()
            .any(|key| {
                token
                    .settings
                    .get(*key)
                    .and_then(Value::as_array)
                    .is_some_and(|ids| !ids.is_empty())
            });
        let chosen = cache.common.listeners.as_deref().unwrap_or_default();
        let on: Vec<&Listener> = listeners
            .iter()
            .map(|(_, listener)| listener)
            .filter(|listener| chosen.contains(&listener.name()))
            .collect();
        let reachable_privately = private(&cache.common.allow)
            || (!on.is_empty() && on.iter().all(|listener| private(&listener.allow)));
        if !listed && !reachable_privately {
            p.push(
                &format!("{label}.job_token.repository_owner_ids"),
                "GitHub signs job tokens for every repository on github.com, and this cache is \
                 reachable from public addresses: set `repository_owner_ids` (or \
                 `repository_ids`) to the owners whose jobs may use it, or restrict the cache's \
                 or its listeners' `allow` to private ranges only (10.0.0.0/8, 172.16.0.0/12, \
                 192.168.0.0/16, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, fc00::/7, ::1, \
                 fe80::/10)",
            );
        }
    }
}

/// A parsed section with the label its problems are reported under.
type Labelled<T> = (String, T);

/// `[coordination]` with the owner its leases name: with `[internal]`, this replica's internal
/// endpoint (`http://host:port`), which other replicas stream its fetches from. Only the
/// PostgreSQL coordinator names one; `[internal]` is refused with any other.
fn with_owner(mut table: Table, internal: Option<&Internal>, p: &mut Problems) -> Table {
    let Some(owner) = internal.and_then(Internal::owner) else {
        return table;
    };
    if table.get("type").and_then(Value::as_str) != Some("postgres") {
        return table;
    }
    if table.contains_key("owner") {
        p.push(
            "coordination.owner",
            "set by [internal]: the leases name this replica's internal endpoint; leave it out",
        );
    } else {
        table.insert("owner".to_owned(), Value::String(owner));
    }
    table
}

/// Checks `[internal]`: its own keys, an address of its own, and replicas to stream between.
fn check_internal(
    internal: &Internal,
    admin: &Admin,
    listeners: &[Labelled<Listener>],
    replicated: Option<bool>,
    p: &mut Problems,
) {
    for (key, message) in internal.problems() {
        p.push(&format!("internal.{key}"), message);
    }
    if replicated == Some(false) {
        p.push(
            "internal",
            "streaming between replicas needs replicas: `[coordination] type = \"postgres\"`",
        );
    }
    let internal_socket = (internal.address, false);
    if sockets_clash(internal_socket, (admin.address, false))
        || listeners
            .iter()
            .any(|(_, l)| sockets_clash(internal_socket, (l.address, l.ipv6_only)))
    {
        p.push(
            "internal.address",
            format!("{} is another listener's", internal.address),
        );
    }
}

/// Checks TLS across sections: each listener's `tls`, and ACME's `[acme]`, `[[certificate]]` and
/// `[[dns]]`, which name each other.
fn check_tls(
    acme: Option<&Acme>,
    certificates: &[Labelled<Certificate>],
    providers: &[Labelled<(Named, Builder<dyn Dns01Provider>)>],
    listeners: &[Labelled<Listener>],
    p: &mut Problems,
) {
    for (label, listener) in listeners {
        let Some(tls) = &listener.tls else {
            continue;
        };
        match tls.source() {
            Err(message) => p.push(&format!("{label}.tls"), message),
            Ok(TlsSource::Certificate(name)) => {
                if !certificates.iter().any(|(_, c)| c.name.as_str() == name) {
                    p.push(
                        &format!("{label}.tls.certificate"),
                        format!("no [[certificate]] is named {name:?}"),
                    );
                }
            }
            Ok(TlsSource::Files { .. }) => {}
        }
    }
    for (i, (label, certificate)) in certificates.iter().enumerate() {
        if certificates[..i]
            .iter()
            .any(|(_, c)| c.name == certificate.name)
        {
            p.push(
                &format!("{label}.name"),
                format!(
                    "another certificate is named {:?}",
                    certificate.name.as_str()
                ),
            );
        }
        for (key, message) in certificate.problems() {
            p.push(&format!("{label}.{key}"), message);
        }
        if !providers
            .iter()
            .any(|(_, (d, _))| d.name == certificate.dns)
        {
            p.push(
                &format!("{label}.dns"),
                format!(
                    "no [[dns]] provider is named {:?}",
                    certificate.dns.as_str()
                ),
            );
        }
    }
    for (i, (label, (provider, _))) in providers.iter().enumerate() {
        if providers[..i]
            .iter()
            .any(|(_, (d, _))| d.name == provider.name)
        {
            p.push(
                &format!("{label}.name"),
                format!("another DNS provider is named {:?}", provider.name.as_str()),
            );
        }
    }
    match acme {
        Some(acme) => {
            for (key, message) in acme.problems() {
                p.push(&format!("acme.{key}"), message);
            }
        }
        None if !certificates.is_empty() => p.push(
            "acme",
            "missing: a [[certificate]] is ordered with the ACME server and account [acme] names",
        ),
        None => {}
    }
}

/// Checks client authentication across sections: `[[auth]]` names unique, every scheme a cache
/// or `[admin]` names configured, every listener's (and the admin listener's) `auth_failures`
/// usable.
fn check_auth(
    admin: &Admin,
    listeners: &[Labelled<Listener>],
    caches: &[Labelled<(Cache, Builder<dyn Protocol>)>],
    schemes: &[Labelled<(Named, Builder<dyn AuthScheme>)>],
    declared: &[String],
    p: &mut Problems,
) {
    for (label, listener) in listeners {
        for (key, message) in listener.auth_failures.problems() {
            p.push(&format!("{label}.auth_failures.{key}"), message);
        }
    }
    for (key, message) in admin.auth_failures.problems() {
        p.push(&format!("admin.auth_failures.{key}"), message);
    }
    for (i, (label, (scheme, _))) in schemes.iter().enumerate() {
        if schemes[..i].iter().any(|(_, (s, _))| s.name == scheme.name) {
            p.push(
                &format!("{label}.name"),
                format!("another auth scheme is named {:?}", scheme.name.as_str()),
            );
        }
    }
    for (label, (cache, _)) in caches {
        if let Some(settings) = &cache.common.min_age {
            for (key, message) in settings.problems() {
                p.push(&format!("{label}.min_age.{key}"), message);
            }
        }
        for (i, entry) in cache.common.deny.iter().enumerate() {
            if let Err(message) = cachedaddy_core::deny::parse_entry(entry) {
                p.push(&format!("{label}.deny[{i}]"), message);
            }
        }
        if cache.common.auth.is_empty() && !cache.common.anonymous_from.is_empty() {
            p.push(
                &format!("{label}.anonymous_from"),
                "a cache without `auth` admits everyone already; name its `auth` schemes, or remove this".to_owned(),
            );
        }
    }
    let named = caches
        .iter()
        .map(|(label, (cache, _))| (label.as_str(), &cache.common.auth))
        .chain(std::iter::once(("admin", &admin.auth)));
    for (label, names) in named {
        for (j, name) in names.iter().enumerate() {
            if !declared.iter().any(|declared| declared == name.as_str()) {
                let known: Vec<_> = declared.iter().map(String::as_str).collect();
                p.push(
                    &format!("{label}.auth[{j}]"),
                    if known.is_empty() {
                        format!("no `[[auth]]` is named {:?}; there are none", name.as_str())
                    } else {
                        format!(
                            "no `[[auth]]` is named {:?}; there are {}",
                            name.as_str(),
                            known.join(", ")
                        )
                    },
                );
            }
        }
    }
}

/// Checks the listeners' sockets: none takes another's connections (see
/// [`sockets_clash`]), and `ipv6_only` is only on IPv6 addresses.
fn check_sockets(admin: &Admin, listeners: &[Labelled<Listener>], p: &mut Problems) {
    for (i, (label, listener)) in listeners.iter().enumerate() {
        let socket = (listener.address, listener.ipv6_only);
        if let Some((_, earlier)) = listeners[..i]
            .iter()
            .find(|(_, l)| sockets_clash(socket, (l.address, l.ipv6_only)))
        {
            let message = if earlier.address == listener.address {
                format!("{} is used by an earlier listener", listener.address)
            } else {
                // A wildcard takes the other's connections; `[::]` takes IPv4 too.
                let families = if listener.address.is_ipv4() == earlier.address.is_ipv4() {
                    ""
                } else {
                    ", which takes IPv4 as well as IPv6: set ipv6_only = true on the IPv6 one"
                };
                format!(
                    "{} overlaps an earlier listener's {}{families}",
                    listener.address, earlier.address
                )
            };
            p.push(&format!("{label}.address"), message);
        }
        // Port 0 is a fresh port for each, so it never clashes.
        if sockets_clash(socket, (admin.address, false)) {
            p.push(
                &format!("{label}.address"),
                format!("{} is the admin listener's", listener.address),
            );
        }
        if listener.ipv6_only && listener.address.is_ipv4() {
            p.push(
                &format!("{label}.ipv6_only"),
                format!("{} is an IPv4 address", listener.address),
            );
        }
    }
}

/// Checks across sections, once each has parsed.
fn check(
    log: &Log,
    admin: &Admin,
    listeners: &[Labelled<Listener>],
    caches: &[Labelled<(Cache, Builder<dyn Protocol>)>],
    exporters: &[Labelled<(Named, Builder<dyn Exporter>)>],
    p: &mut Problems,
) {
    if let Err(error) = cachedaddy_core::log_level::filter(&log.level) {
        p.push("log.level", error);
    }
    check_sockets(admin, listeners, p);
    for (label, listener) in listeners {
        if listener.max_connections == 0 {
            p.push(&format!("{label}.max_connections"), "must be at least 1");
        }
        if !HEADER_SIZES.contains(&listener.max_header_size.0) {
            p.push(
                &format!("{label}.max_header_size"),
                "must be from 1KiB to 1MiB",
            );
        }
        for (key, value) in [
            ("header_timeout", listener.header_timeout),
            ("body_timeout", listener.body_timeout),
            ("idle_timeout", listener.idle_timeout),
        ] {
            if value.0.is_zero() {
                p.push(&format!("{label}.{key}"), "must be longer than 0ms");
            }
        }
    }
    let mut routes: Vec<(&Host, &PathPrefix, &CacheName)> = Vec::new();
    for (i, (label, (cache, _))) in caches.iter().enumerate() {
        let common = &cache.common;
        if caches[..i]
            .iter()
            .any(|(_, (c, _))| c.common.name == common.name)
        {
            p.push(
                &format!("{label}.name"),
                format!("another cache is named {:?}", common.name.as_str()),
            );
        }
        if common.hosts.is_empty() {
            p.push(&format!("{label}.hosts"), "list at least one host");
        }
        for (key, message) in common.fetch.problems() {
            p.push(&format!("{label}.fetch.{key}"), message);
        }
        for host in &common.hosts {
            let taken = routes
                .iter()
                .find(|(h, prefix, _)| *h == host && **prefix == common.path_prefix);
            if let Some((_, _, other)) = taken {
                p.push(
                    &format!("{label}.hosts"),
                    format!(
                        "{host}{} is also cache {:?}",
                        common.path_prefix,
                        other.as_str()
                    ),
                );
            } else {
                routes.push((host, &common.path_prefix, &common.name));
            }
        }
    }
    for (i, (label, (exporter, _))) in exporters.iter().enumerate() {
        for (key, message) in exporter.export.problems() {
            p.push(&format!("{label}.{key}"), message);
        }
        if exporters[..i]
            .iter()
            .any(|(_, (e, _))| e.name == exporter.name)
        {
            p.push(
                &format!("{label}.name"),
                format!("another exporter is named {:?}", exporter.name.as_str()),
            );
        }
    }
}

/// A cache and its protocol's builder, and its job-token validator's if it names one.
type CacheParts = (
    (Cache, Builder<dyn Protocol>),
    Option<Builder<dyn JobTokenValidator>>,
);

fn cache(table: Table, label: &str, registry: &Registry, p: &mut Problems) -> Option<CacheParts> {
    let (mut core, settings) = split(table, &CACHE_KEYS);
    let validator = core.remove("job_token").map(|value| {
        let key = format!("{label}.job_token");
        p.table(value, &key)
            .and_then(|table| backend(table, &key, &registry.validator, p))
    });
    let plugin = plugin(&core, settings, label, &registry.protocol, p);
    let common: Option<CacheCommon> = p.parse(Value::Table(core), label);
    let (settings, builder) = plugin?;
    let (job_token, validator) = match validator {
        None => (None, None),
        Some(Some((backend, builder))) => (Some(backend), Some(builder)),
        // Its problem is reported.
        Some(None) => return None,
    };
    Some((
        (
            Cache {
                common: common?,
                settings,
                job_token,
            },
            builder,
        ),
        validator,
    ))
}

fn backend<P: ?Sized + 'static>(
    table: Table,
    label: &str,
    slot: &Slot<P>,
    p: &mut Problems,
) -> Option<(Backend, Builder<P>)> {
    let (core, settings) = split(table, &["type"]);
    let (settings, builder) = plugin(&core, settings, label, slot, p)?;
    let type_name = builder.type_name().to_owned();
    Some((
        Backend {
            type_name,
            settings,
        },
        builder,
    ))
}

fn named<P: ?Sized + 'static>(
    table: Table,
    label: &str,
    slot: &Slot<P>,
    p: &mut Problems,
) -> Option<(Named, Builder<P>)> {
    let (mut core, settings) = split(table, &EXPORTER_KEYS);
    let plugin = plugin(&core, settings, label, slot, p);
    let name = match core.remove("name") {
        Some(name) => p.parse(name, &format!("{label}.name")),
        None => core
            .get("type")
            .and_then(Value::as_str)
            .and_then(|type_name| {
                p.parse(
                    Value::String(type_name.to_owned()),
                    &format!("{label}.type"),
                )
            }),
    };
    core.remove("type");
    let export: Option<Export> = p.parse(Value::Table(core), label);
    let (settings, builder) = plugin?;
    Some((
        Named {
            name: name?,
            type_name: builder.type_name().to_owned(),
            export: export?,
            settings,
        },
        builder,
    ))
}

/// Looks up the plugin a section's `type` names and deserialises its settings.
fn plugin<P: ?Sized + 'static>(
    core: &Table,
    settings: Table,
    label: &str,
    slot: &Slot<P>,
    p: &mut Problems,
) -> Option<(Table, Builder<P>)> {
    let key = format!("{label}.type");
    let type_name = match core.get("type") {
        Some(Value::String(type_name)) => type_name,
        Some(_) => {
            p.push(&key, "expected a string");
            return None;
        }
        None => {
            p.push(&key, "missing: name the plugin with `type`");
            return None;
        }
    };
    match slot.prepare_reading(type_name, settings, &mut p.1) {
        Ok(prepared) => Some(prepared),
        Err(PrepareError::UnknownType(message)) => {
            p.push(&key, message);
            None
        }
        Err(PrepareError::Settings { path, message }) => {
            p.push(&join(label, &path), message);
            None
        }
    }
}

/// Splits a table into the keys in `core` and the rest.
fn split(table: Table, core: &[&str]) -> (Table, Table) {
    table
        .into_iter()
        .partition(|(key, _)| core.contains(&key.as_str()))
}

/// A key path under `prefix`: `.` is the prefix itself; an index attaches without a dot.
fn join(prefix: &str, path: &str) -> String {
    match path {
        "." => prefix.to_owned(),
        _ if path.starts_with('[') => format!("{prefix}{path}"),
        _ => format!("{prefix}.{path}"),
    }
}

/// How the elements of an array of tables are named in problems.
#[derive(Debug, Clone, Copy)]
enum Naming {
    /// By `name`, else by index.
    Name,
    /// By `name`, which defaults to `type`.
    NameOrType,
}

/// The problems found so far, and the secret files read.
#[derive(Debug, Default)]
pub(crate) struct Problems(Vec<Problem>, Vec<(String, Secret)>);

impl Problems {
    pub(crate) fn push(&mut self, key: &str, message: impl Into<String>) {
        self.0.push(Problem {
            key: key.to_owned(),
            message: message.into(),
        });
    }

    /// Every problem as text.
    #[cfg(test)]
    pub(crate) fn texts(&self) -> Vec<String> {
        self.0.iter().map(ToString::to_string).collect()
    }

    /// Deserialises `value`, reporting a failure under `key` plus the path within it.
    fn parse<T: DeserializeOwned>(&mut self, value: Value, key: &str) -> Option<T> {
        match serde_path_to_error::deserialize(Files::new(value, &mut self.1)) {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                let path = error.path().to_string();
                self.push(&join(key, &path), error.inner().message());
                None
            }
        }
    }

    fn table(&mut self, value: Value, key: &str) -> Option<Table> {
        if let Value::Table(table) = value {
            Some(table)
        } else {
            self.push(key, "expected a table");
            None
        }
    }

    /// The tables of an array of tables, each labelled `section.<name>` when it has a valid name
    /// (as `naming` says), else `section[<index>]`.
    fn elements(&mut self, value: Value, section: &str, naming: Naming) -> Vec<(String, Table)> {
        let Value::Array(items) = value else {
            self.push(
                section,
                format!("expected an array of tables, as `[[{section}]]`"),
            );
            return Vec::new();
        };
        let mut tables = Vec::new();
        for (i, item) in items.into_iter().enumerate() {
            let Value::Table(table) = item else {
                self.push(&format!("{section}[{i}]"), "expected a table");
                continue;
            };
            let name = match naming {
                Naming::Name => table.get("name"),
                Naming::NameOrType => table.get("name").or_else(|| table.get("type")),
            };
            let name = name
                .and_then(Value::as_str)
                .filter(|name| InstanceName::new(*name).is_ok());
            let label = match name {
                Some(name) => format!("{section}.{name}"),
                None => format!("{section}[{i}]"),
            };
            tables.push((label, table));
        }
        tables
    }
}
