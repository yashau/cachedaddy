//! Parsing the file's sections: each one's keys, defaults and plugins, its caches and named
//! instances, before the checks across sections.

use cachedaddy_acme::config::{Acme, Certificate};
use cachedaddy_api::{InstanceName, JobTokenValidator, Protocol};
use cachedaddy_core::min_age::Defaults as MinAgeDefaults;
use cachedaddy_core::settings::{
    Admin, Docs, Eviction, Export, Internal, Outbound, Shutdown, Spool, Stats, Touches,
};
use toml::{Table, Value};

use super::check::{
    check, check_auth, check_http_versions, check_internal, check_job_token_reach, check_listeners,
    check_tls,
};
use super::{
    Backend, CACHE_KEYS, Cache, CacheCommon, Config, EXPORTER_KEYS, FILES, Handover, IN_PROCESS,
    Instance, Limits, Loaded, Log, MetadataSection, Named, Naming, Plugins, Problems, SECTIONS,
    join, plugin, split,
};
use crate::registry::{Builder, Registry, Slot};

#[expect(
    clippy::too_many_lines,
    reason = "one arm per section, read in one place"
)]
pub(super) fn sections(mut table: Table, registry: &Registry, p: &mut Problems) -> Option<Loaded> {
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
    let mut cache_status = true;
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
            "cache_status" => {
                cache_status = p.parse(value, "cache_status").unwrap_or(true);
            }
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
                    if let Some(provider) = instance(item, &label, &registry.dns, p) {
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
                    if let Some(scheme) = instance(item, &label, &registry.auth, p) {
                        schemes.push((label, scheme));
                    }
                }
            }
            _ => p.push(
                &key,
                format!(
                    "unknown section; the sections are {}, and the one top-level key is cache_status",
                    SECTIONS.join(", ")
                ),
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
    check_http_versions(&listeners, &caches, p);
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
            cache_status,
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
    let mut common = common?;
    // A cache without its own takes its protocol's, if it has one, over the listener's.
    common.http_version = common.http_version.or(builder.http_version());
    let (job_token, validator) = match validator {
        None => (None, None),
        Some(Some((backend, builder))) => (Some(backend), Some(builder)),
        // Its problem is reported.
        Some(None) => return None,
    };
    Some((
        (
            Cache {
                common,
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

/// An `[[exporter]]`: the keys the core reads (`EXPORTER_KEYS`) and the plugin's.
fn named<P: ?Sized + 'static>(
    table: Table,
    label: &str,
    slot: &Slot<P>,
    p: &mut Problems,
) -> Option<(Named, Builder<P>)> {
    let Parts { name, core, plugin } = parts(table, &EXPORTER_KEYS, label, slot, p);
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

/// A `[[dns]]` provider or an `[[auth]]` scheme: every key but `name` and `type` is the
/// plugin's, `timeout` and `ca_file` among them.
fn instance<P: ?Sized + 'static>(
    table: Table,
    label: &str,
    slot: &Slot<P>,
    p: &mut Problems,
) -> Option<(Instance, Builder<P>)> {
    let Parts { name, plugin, .. } = parts(table, &["name", "type"], label, slot, p);
    let (settings, builder) = plugin?;
    Some((
        Instance {
            name: name?,
            type_name: builder.type_name().to_owned(),
            settings,
        },
        builder,
    ))
}

/// A named instance read apart, each part `None` if it is wrong.
struct Parts<P: ?Sized + 'static> {
    name: Option<InstanceName>,
    /// The rest of the keys in `core`, without `name` and `type`.
    core: Table,
    /// The plugin's settings and builder.
    plugin: Option<(Table, Builder<P>)>,
}

/// Reads a named instance apart: its keys in `core` and the plugin's.
fn parts<P: ?Sized + 'static>(
    table: Table,
    core: &[&str],
    label: &str,
    slot: &Slot<P>,
    p: &mut Problems,
) -> Parts<P> {
    let (mut core, settings) = split(table, core);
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
    Parts { name, core, plugin }
}
