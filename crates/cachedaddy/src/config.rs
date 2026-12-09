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
pub use cachedaddy_core::net::{AddrPrefix, Host, PathPrefix};
pub use cachedaddy_core::settings::{
    Admin, Docs, Eviction, Export, Fetch, HttpVersion, Internal, Listener, Outbound, Shutdown,
    Spool, Stats, Tls, TlsSource, Touches,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use crate::overrides;
use crate::registry::{Builder, PrepareError, Registry, Slot};
use crate::secrets::Files;

mod check;
mod restart;
mod sections;

pub use restart::{RESTART_ONLY, restart_only_changes};
use sections::sections;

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
const CACHE_KEYS: [&str; 17] = [
    "name",
    "type",
    "hosts",
    "path_prefix",
    "listeners",
    "http_version",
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
    /// `cache_status`: whether a cache's answers carry the `Cache-Status` field (RFC 9211);
    /// on unless set to `false`.
    pub cache_status: bool,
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
    pub dns: Vec<Instance>,
    /// `[[auth]]`: the auth schemes caches name in their `auth`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub auth: Vec<Instance>,
    /// `[blob]`, `[metadata]`, `[coordination]`, `[[exporter]]` and `[[dns]]` as written, after the
    /// environment overrides: their printed settings hide secrets, so a reload compares these
    /// too.
    #[serde(skip)]
    pub plugin_sections: Table,
}

/// The suffix of the [`Config::plugin_sections`] entry holding what a section's secret files held.
const FILES: &str = "#files";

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
                "the handover is Linux-only; restart instead (see the docs, *Handover*)".to_owned(),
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
    /// (`info,cachedaddy_core::fetch=debug`). `serve --log-level` overrides it; a reload applies it.
    pub level: String,
    /// Whether stdout gets the access lines (target `cachedaddy::access`) the level shows: all
    /// at `info`, failed and 4xx requests' at `warning`, failed ones' at `error`.
    pub access: bool,
    /// What a JSON line does when stdout's reader has fallen behind and the writer's buffer is
    /// full: `drop` (the default; counted, and reported once the reader catches up) or `wait`.
    pub overflow: LogOverflow,
}

impl Default for Log {
    fn default() -> Self {
        Self {
            format: LogFormat::Json,
            level: "info".to_owned(),
            access: true,
            overflow: LogOverflow::Drop,
        }
    }
}

/// What a line does when stdout's reader has fallen behind (the docs, *Observability*).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogOverflow {
    /// Dropped and counted, never waited for; lines at `error` wait all the same.
    Drop,
    /// Waits for room, so a request waits for the reader.
    Wait,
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
    /// The HTTP versions its TLS listeners offer by ALPN to a client whose SNI names one of its
    /// hosts, over the listener's `tls.http_version`; meaningless on plain HTTP. Every cache on
    /// one host and listener must agree, since the version is chosen before any request names a
    /// path (the docs, *TLS and listeners*).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_version: Option<HttpVersion>,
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

/// An `[[exporter]]`: a plugin instance, with the keys the core reads to queue and send its
/// telemetry.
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

/// One of several plugin instances of a kind whose every key but `name` and `type` is the
/// plugin's: a `[[dns]]` provider or an `[[auth]]` scheme.
#[derive(Debug, Serialize)]
pub struct Instance {
    /// Unique among its kind; the `type` if not given.
    pub name: InstanceName,
    /// The plugin.
    #[serde(rename = "type")]
    pub type_name: String,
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
    /// `[metadata]` as written: its `type` and the plugin's keys.
    #[must_use]
    pub fn new(table: Table) -> Self {
        Self(table)
    }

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

    /// The store's `type`.
    #[must_use]
    pub fn type_name(&self) -> &str {
        self.0
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// The plugin's settings as its factory reads them, `_file` secrets read again: the secrets
    /// themselves, where [`Config::metadata`] has them redacted. For a command that opens the
    /// store without its builder, as `meta export` and `meta import` do.
    ///
    /// # Errors
    ///
    /// If the settings no longer deserialise as `T` (a secret file gone), with why.
    pub fn settings<T: DeserializeOwned>(&self) -> Result<T, String> {
        let (_, settings) = split(self.0.clone(), &["type"]);
        serde_path_to_error::deserialize(Files::new(Value::Table(settings), &mut Vec::new()))
            .map_err(|error| match error.path().to_string().as_str() {
                "." => error.inner().message().to_owned(),
                path => format!("{path}: {}", error.inner().message()),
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
