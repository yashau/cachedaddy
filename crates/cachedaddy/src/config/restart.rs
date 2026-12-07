//! What a reload does not apply: the restart-only sections, and which of them a reloaded
//! configuration changes.

use super::{Backend, Config, FILES};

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
        running.log.format != reloaded.log.format
            || running.log.access != reloaded.log.access
            || running.log.overflow != reloaded.log.overflow,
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
