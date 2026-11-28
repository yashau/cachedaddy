//! The configuration: one TOML file, environment overrides, validated in full before use.
//!
//! [`load`] reads, overrides and validates without side effects, so a reload is the same call: on
//! SIGHUP the new configuration is loaded beside the running one, and a bad one is rejected.

use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cachedaddy_api::{
    BlobStore, ByteSize, CacheName, Exporter, HumanDuration, InstanceName, MetadataStore, Protocol,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use toml::{Table, Value};
use tracing_subscriber::EnvFilter;

use crate::overrides;
use crate::registry::{Builder, PrepareError, Registry, Slot};

/// The top-level sections.
const SECTIONS: [&str; 7] = [
    "log", "limits", "listener", "cache", "blob", "metadata", "exporter",
];

/// The keys of a `[[cache]]` table the core reads; every other key is the protocol plugin's.
const CACHE_KEYS: [&str; 7] = [
    "name",
    "type",
    "hosts",
    "path_prefix",
    "allow",
    "max_size",
    "max_idle",
];

/// A validated configuration, as `check-config` prints it.
#[derive(Debug, Serialize)]
pub struct Config {
    /// `[log]`.
    pub log: Log,
    /// `[limits]`.
    pub limits: Limits,
    /// `[[listener]]`.
    pub listener: Vec<Listener>,
    /// `[[cache]]`.
    pub cache: Vec<Cache>,
    /// `[blob]`.
    pub blob: Backend,
    /// `[metadata]`.
    pub metadata: Backend,
    /// `[[exporter]]`.
    pub exporter: Vec<Named>,
}

/// `[log]`: logs to stdout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Log {
    /// `json` (the default) or `pretty`.
    pub format: LogFormat,
    /// Which events to log: a level (`info`, the default) or `tracing` filter directives
    /// (`info,cachedaddy=debug`).
    pub level: String,
}

impl Default for Log {
    fn default() -> Self {
        Self {
            format: LogFormat::Json,
            level: "info".to_owned(),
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

/// One `[[listener]]`: a socket clients connect to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listener {
    /// Where it listens, such as `[::]:443`.
    pub address: SocketAddr,
    /// Client address prefixes allowed; empty allows all.
    #[serde(default)]
    pub allow: Vec<AddrPrefix>,
    /// Proxies whose forwarded headers are trusted for the client address (R44).
    #[serde(default)]
    pub trusted_proxies: Vec<AddrPrefix>,
    /// TLS from certificate files; plain HTTP if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<Tls>,
}

/// A listener's TLS certificate and key, PEM files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    /// The certificate chain.
    pub cert: PathBuf,
    /// The private key.
    pub key: PathBuf,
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
    /// Client address prefixes allowed, besides the listener's; empty allows all.
    #[serde(default)]
    pub allow: Vec<AddrPrefix>,
    /// Its own storage cap (R31).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<ByteSize>,
    /// Entries unused for longer are evicted (R31).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_idle: Option<HumanDuration>,
}

/// `[blob]` or `[metadata]`: the one backend of its kind.
#[derive(Debug, Serialize)]
pub struct Backend {
    /// The plugin.
    #[serde(rename = "type")]
    pub type_name: String,
    /// The plugin's settings, resolved, secrets redacted.
    #[serde(flatten)]
    pub settings: Table,
}

/// One of several plugin instances of a kind, such as `[[exporter]]`.
#[derive(Debug, Serialize)]
pub struct Named {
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
    /// One per exporter, in configuration order.
    pub exporters: Vec<(InstanceName, Builder<dyn Exporter>)>,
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
    /// One per exporter, in configuration order.
    pub exporters: Vec<(InstanceName, Arc<dyn Exporter>)>,
}

impl Plugins {
    /// Builds every instance: storage first, then exporters, then caches.
    ///
    /// # Errors
    ///
    /// The first instance that fails to build, named by its section.
    pub async fn build(self) -> Result<Instances, BuildError> {
        let failed = |section: String| move |source| BuildError { section, source };
        let blob = self.blob.build().await.map_err(failed("blob".to_owned()))?;
        let metadata = self
            .metadata
            .build()
            .await
            .map_err(failed("metadata".to_owned()))?;
        let mut exporters = Vec::new();
        for (name, builder) in self.exporters {
            let built = builder
                .build()
                .await
                .map_err(failed(format!("exporter.{name}")))?;
            exporters.push((name, built));
        }
        let mut caches = Vec::new();
        for (name, builder) in self.caches {
            let built = builder
                .build()
                .await
                .map_err(failed(format!("cache.{name}")))?;
            caches.push((name, built));
        }
        Ok(Instances {
            caches,
            blob,
            metadata,
            exporters,
        })
    }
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

fn sections(table: Table, registry: &Registry, p: &mut Problems) -> Option<Loaded> {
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
    let mut listeners = Vec::new();
    let mut caches = Vec::new();
    let mut blob = None;
    let mut metadata = None;
    let mut exporters = Vec::new();
    for (key, value) in table {
        match key.as_str() {
            "log" => log = p.parse(value, "log").unwrap_or_default(),
            "limits" => limits = p.parse(value, "limits").unwrap_or_default(),
            "listener" => {
                for (label, item) in p.elements(value, "listener", Naming::Index) {
                    if let Some(listener) = p.parse(Value::Table(item), &label) {
                        listeners.push((label, listener));
                    }
                }
            }
            "cache" => {
                for (label, item) in p.elements(value, "cache", Naming::Name) {
                    if let Some(cache) = cache(item, &label, &registry.protocol, p) {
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
                metadata = p
                    .table(value, "metadata")
                    .and_then(|t| backend(t, "metadata", &registry.metadata, p));
            }
            "exporter" => {
                for (label, item) in p.elements(value, "exporter", Naming::NameOrType) {
                    if let Some(exporter) = named(item, &label, &registry.exporter, p) {
                        exporters.push((label, exporter));
                    }
                }
            }
            _ => p.push(
                &key,
                format!("unknown section; the sections are {}", SECTIONS.join(", ")),
            ),
        }
    }
    check(&log, &listeners, &caches, &exporters, p);
    let (blob, blob_builder) = blob?;
    let (metadata, metadata_builder) = metadata?;
    let (cache, cache_builders): (Vec<_>, Vec<_>) = caches
        .into_iter()
        .map(|(_, (cache, builder))| {
            let name = cache.common.name.clone();
            (cache, (name, builder))
        })
        .unzip();
    let (exporter, exporter_builders): (Vec<_>, Vec<_>) = exporters
        .into_iter()
        .map(|(_, (exporter, builder))| {
            let name = exporter.name.clone();
            (exporter, (name, builder))
        })
        .unzip();
    Some(Loaded {
        config: Config {
            log,
            limits,
            listener: listeners
                .into_iter()
                .map(|(_, listener)| listener)
                .collect(),
            cache,
            blob,
            metadata,
            exporter,
        },
        plugins: Plugins {
            caches: cache_builders,
            blob: blob_builder,
            metadata: metadata_builder,
            exporters: exporter_builders,
        },
    })
}

/// A parsed section with the label its problems are reported under.
type Labelled<T> = (String, T);

/// Checks across sections, once each has parsed.
fn check(
    log: &Log,
    listeners: &[Labelled<Listener>],
    caches: &[Labelled<(Cache, Builder<dyn Protocol>)>],
    exporters: &[Labelled<(Named, Builder<dyn Exporter>)>],
    p: &mut Problems,
) {
    if let Err(error) = EnvFilter::try_new(&log.level) {
        p.push("log.level", format!("not a level or filter: {error}"));
    }
    for (i, (label, listener)) in listeners.iter().enumerate() {
        if listeners[..i]
            .iter()
            .any(|(_, l)| l.address == listener.address)
        {
            p.push(
                &format!("{label}.address"),
                format!("{} is used by an earlier listener", listener.address),
            );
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

fn cache(
    table: Table,
    label: &str,
    slot: &Slot<dyn Protocol>,
    p: &mut Problems,
) -> Option<(Cache, Builder<dyn Protocol>)> {
    let (core, settings) = split(table, &CACHE_KEYS);
    let plugin = plugin(&core, settings, label, slot, p);
    let common: Option<CacheCommon> = p.parse(Value::Table(core), label);
    let (settings, builder) = plugin?;
    Some((
        Cache {
            common: common?,
            settings,
        },
        builder,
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
    let (mut core, settings) = split(table, &["name", "type"]);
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
    let (settings, builder) = plugin?;
    Some((
        Named {
            name: name?,
            type_name: builder.type_name().to_owned(),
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
    match slot.prepare(type_name, settings) {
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
    /// By index only.
    Index,
    /// By `name`.
    Name,
    /// By `name`, which defaults to `type`.
    NameOrType,
}

/// The problems found so far.
#[derive(Debug, Default)]
pub(crate) struct Problems(Vec<Problem>);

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
        match serde_path_to_error::deserialize(value) {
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
                Naming::Index => None,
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

/// A client address prefix, such as `10.0.0.0/8` or `2001:db8::/32`; a bare address is the
/// prefix of that address alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AddrPrefix {
    /// The network address, its host bits zero.
    pub address: IpAddr,
    /// The prefix length in bits.
    pub len: u8,
}

impl TryFrom<String> for AddrPrefix {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let invalid =
            || format!("invalid address prefix {text:?}: write an address or address/length");
        let (address, len) = match text.split_once('/') {
            Some((address, len)) => (address, Some(len)),
            None => (text.as_str(), None),
        };
        let address: IpAddr = address.parse().map_err(|_| invalid())?;
        let (bits, max) = match address {
            IpAddr::V4(v4) => (u128::from(u32::from(v4)), 32),
            IpAddr::V6(v6) => (u128::from(v6), 128),
        };
        let len = match len {
            Some(len) => len
                .parse::<u8>()
                .ok()
                .filter(|len| *len <= max)
                .ok_or_else(invalid)?,
            None => max,
        };
        let host_bits = u128::MAX
            .checked_shr(u32::from(len) + 128 - u32::from(max))
            .unwrap_or(0);
        if bits & host_bits != 0 {
            return Err(format!(
                "address prefix {text:?} has host bits set after /{len}"
            ));
        }
        Ok(Self { address, len })
    }
}

impl From<AddrPrefix> for String {
    fn from(prefix: AddrPrefix) -> String {
        format!("{}/{}", prefix.address, prefix.len)
    }
}

/// A hostname a cache answers to, or an IP address; stored lowercase.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Host(String);

impl TryFrom<String> for Host {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let host = text.to_ascii_lowercase();
        let label_ok = |label: &str| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        if host.parse::<IpAddr>().is_ok() || (host.len() <= 253 && host.split('.').all(label_ok)) {
            Ok(Self(host))
        } else {
            Err(format!(
                "invalid host {text:?}: write a hostname or an IP address, without a port"
            ))
        }
    }
}

impl From<Host> for String {
    fn from(host: Host) -> String {
        host.0
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The path a cache answers under: `/`, or `/` and segments with no trailing `/`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PathPrefix(String);

impl Default for PathPrefix {
    fn default() -> Self {
        Self("/".to_owned())
    }
}

impl TryFrom<String> for PathPrefix {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let segment_ok = |segment: &str| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        };
        let valid = text == "/"
            || text
                .strip_prefix('/')
                .is_some_and(|rest| rest.split('/').all(segment_ok));
        if valid {
            Ok(Self(text))
        } else {
            Err(format!(
                "invalid path prefix {text:?}: write `/` or `/` and segments of A-Z, a-z, 0-9, `-._~`, with no trailing `/`"
            ))
        }
    }
}

impl From<PathPrefix> for String {
    fn from(prefix: PathPrefix) -> String {
        prefix.0
    }
}

impl fmt::Display for PathPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
