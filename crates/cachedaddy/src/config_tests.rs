//! Tests of configuration loading, against the dummy plugins.

use std::ffi::OsString;
use std::time::Duration;

use cachedaddy_api::{ByteSize, HumanDuration};

use crate::config::{Loaded, LogFormat, parse, render, restart_only_changes};
use crate::dummy;

mod acme;
mod auth;
mod errors;
mod http_version;
#[cfg(all(feature = "coord-pg", feature = "blob-fs", feature = "meta-redb"))]
mod internal;
mod key_exchange;
mod listeners;
mod logging;
mod min_age;
mod secrets;
mod sections;

/// Every section, every core key.
const FULL: &str = r#"
[log]
format = "pretty"
level = "info,cachedaddy=debug"

[limits]
memory = "2GiB"
max_size = "500GiB"

[admin]
address = "[::1]:9000"
allow = ["::1"]

[shutdown]
grace = "2m"

[spool]
path = "/srv/cachedaddy/spool"

[touches]
interval = "30s"

[eviction]
interval = "2m"
low_water = 90
orphan_grace = "20m"
orphan_grace_min = "45s"
free_space_low = "15GiB"
free_space_min = "2%"
capacity = "2TB"

[stats]
interval = "30s"
hourly_retention = "14d"
daily_retention = "365d"
max_groups = 500
clients = { ci = ["10.1.0.0/16"], apps = ["192.0.2.0/24", "2001:db8::/32"] }
bucket = "1h"

[[listener]]
address = "[::]:443"
allow = ["10.0.0.0/8", "2001:db8::/32"]
tls = { cert = "/etc/cachedaddy/cert.pem", key = "/etc/cachedaddy/key.pem" }
max_connections = 10000
max_header_size = "32KiB"
header_timeout = "10s"
body_timeout = "30s"
idle_timeout = "5m"

[[listener]]
address = "0.0.0.0:80"
trusted_proxies = ["192.0.2.1"]
forwarded_headers = "forwarded"

[[cache]]
name = "npm"
type = "dummy"
hosts = ["npm.cache.example.org", "NPM.old.example.org"]
upstream = "https://registry.npmjs.org/"
token = "s3cret"
fetch = { max_redirects = 3, redirect_hosts = ["*.cdn.example.org"], negative_ttl = "2m", headers = { authorization = "Bearer upstream-secret" } }

[[cache]]
name = "pypi-torch"
type = "dummy"
hosts = ["cache.example.org"]
path_prefix = "/pypi-torch"
allow = ["192.168.0.0/16"]
max_size = "60GiB"
max_idle = "30d"
max_request_body = "8MiB"
upstream = "https://download.pytorch.org/whl/"

[blob]
type = "dummy"
path = "/var/lib/cachedaddy/blobs"

[metadata]
type = "dummy"
path = "/var/lib/cachedaddy/metadata.redb"

[[exporter]]
type = "dummy"
token = "exporter-secret"
"#;

/// Just the required sections.
const MINIMAL: &str = r#"
[blob]
type = "dummy"

[metadata]
type = "dummy"
"#;

fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    pairs
        .iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect()
}

fn loaded(text: &str, env: &[(&str, &str)]) -> Loaded {
    match parse(text, vars(env), &dummy::registry()) {
        Ok(loaded) => loaded,
        Err(problems) => panic!("{problems:#?}"),
    }
}

fn problems(text: &str, env: &[(&str, &str)]) -> Vec<String> {
    match parse(text, vars(env), &dummy::registry()) {
        Ok(_) => panic!("the configuration was accepted"),
        Err(problems) => problems.iter().map(ToString::to_string).collect(),
    }
}

#[test]
fn builders_follow_the_configuration() {
    let plugins = loaded(FULL, &[]).plugins;
    let names: Vec<&str> = plugins
        .caches
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(names, ["npm", "pypi-torch"]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let instances = runtime.block_on(plugins.build()).unwrap();
    assert_eq!(instances.caches.len(), 2);
    assert!(format!("{:?}", instances.blob).contains("/var/lib/cachedaddy/blobs"));
    assert_eq!(instances.exporters[0].0.as_str(), "dummy");
}

#[test]
fn environment_overrides_reach_core_and_plugin_keys() {
    let config = loaded(
        FULL,
        &[
            ("CACHEDADDY_LOG__FORMAT", "json"),
            ("CACHEDADDY_LIMITS__MEMORY", "512MiB"),
            ("CACHEDADDY_CACHE__PYPI_TORCH__MAX_IDLE", "7d"),
            (
                "CACHEDADDY_CACHE__NPM__UPSTREAM",
                "https://npm.example.org/",
            ),
            ("CACHEDADDY_LISTENER__1__ADDRESS", "0.0.0.0:8080"),
        ],
    )
    .config;
    assert_eq!(config.log.format, LogFormat::Json);
    assert_eq!(config.limits.memory, ByteSize(512 << 20));
    assert_eq!(
        config.cache[1].common.max_idle,
        Some(HumanDuration(Duration::from_hours(168)))
    );
    assert_eq!(
        config.cache[0].settings["upstream"].as_str(),
        Some("https://npm.example.org/")
    );
    assert_eq!(config.listener[1].address.port(), 8080);
}

#[test]
fn rendering_redacts_secrets_and_reads_back() {
    let rendered = render(&loaded(FULL, &[]).config).unwrap();
    assert!(
        !rendered.contains("s3cret") && !rendered.contains("exporter-secret"),
        "{rendered}"
    );
    assert_eq!(
        rendered.matches("token = \"<redacted>\"").count(),
        2,
        "{rendered}"
    );
    assert!(!rendered.contains("upstream-secret"), "{rendered}");
    assert!(
        rendered.contains("authorization = \"<redacted>\""),
        "{rendered}"
    );
    assert!(rendered.contains("max_idle = \"30d\""), "{rendered}");
    let again = render(&loaded(&rendered, &[]).config).unwrap();
    assert_eq!(again, rendered);
}

#[test]
fn a_reload_names_only_the_restart_only_sections_that_changed() {
    let running = loaded(FULL, &[]).config;
    let changes = |text: &str, env: &[(&str, &str)]| {
        restart_only_changes(&running, &loaded(text, env).config)
    };
    assert_eq!(changes(FULL, &[]), Vec::<&str>::new(), "nothing changed");
    // Caches, listeners and the grace period are applied by a reload.
    let applied = FULL
        .replace("grace = \"2m\"", "grace = \"3m\"")
        .replace("max_connections = 10000", "max_connections = 20000")
        .replace(
            "https://download.pytorch.org/whl/",
            "https://example.org/whl/",
        );
    assert_eq!(changes(&applied, &[]), Vec::<&str>::new());
    assert_eq!(
        changes(&FULL.replace("memory = \"2GiB\"", "memory = \"3GiB\""), &[]),
        ["limits"]
    );
    assert_eq!(
        changes(&FULL.replace("low_water = 90", "low_water = 80"), &[]),
        ["eviction"]
    );
    assert_eq!(
        changes(&FULL.replace("max_groups = 500", "max_groups = 600"), &[]),
        ["stats"]
    );
    // Of `[log]`, a reload applies the level; the format, the access lines and the overflow need
    // a restart.
    assert_eq!(
        changes(FULL, &[("CACHEDADDY_LOG__LEVEL", "debug")]),
        Vec::<&str>::new()
    );
    assert_eq!(
        changes(FULL, &[("CACHEDADDY_LOG__FORMAT", "json")]),
        ["log"]
    );
    assert_eq!(
        changes(FULL, &[("CACHEDADDY_LOG__ACCESS", "false")]),
        ["log"]
    );
    assert_eq!(
        changes(FULL, &[("CACHEDADDY_LOG__OVERFLOW", "wait")]),
        ["log"]
    );
    assert_eq!(
        changes(
            &FULL.replace("/var/lib/cachedaddy/blobs", "/srv/blobs"),
            &[]
        ),
        ["blob"]
    );
    // A secret is printed redacted, and still counts.
    assert_eq!(
        changes(&FULL.replace("exporter-secret", "another"), &[]),
        ["exporter"]
    );
    assert_eq!(
        changes(
            &format!("{FULL}\n[handover]\nsocket = \"/run/cachedaddy/handover.sock\"\n"),
            &[]
        ),
        ["handover"]
    );
}

#[test]
fn the_handover_section_loads_with_a_default_timeout() {
    assert!(loaded(MINIMAL, &[]).config.handover.is_none());
    let text = format!("{MINIMAL}\n[handover]\nsocket = \"/run/cachedaddy/handover.sock\"\n");
    let config = loaded(&text, &[]).config;
    let handover = config.handover.as_ref().unwrap();
    assert_eq!(
        handover.socket,
        std::path::Path::new("/run/cachedaddy/handover.sock")
    );
    assert_eq!(handover.timeout, HumanDuration(Duration::from_secs(30)));
    let rendered = render(&config).unwrap();
    assert!(rendered.contains("[handover]"), "{rendered}");
}

#[test]
fn handover_settings_are_checked() {
    let long = format!("/run/{}.sock", "s".repeat(100));
    let text = format!("{MINIMAL}\n[handover]\nsocket = \"run/handover.sock\"\ntimeout = \"0s\"\n");
    assert_eq!(
        problems(&text, &[]),
        [
            "handover.socket: must be an absolute path",
            "handover.timeout: must be longer than 0ms",
        ]
    );
    let text = format!("{MINIMAL}\n[handover]\nsocket = \"{long}\"\n");
    assert_eq!(
        problems(&text, &[]),
        ["handover.socket: must be at most 96 bytes long"]
    );
    let text = format!("{MINIMAL}\n[handover]\nsockets = \"/run/handover.sock\"\n");
    assert_eq!(problems(&text, &[]).len(), 1, "{:?}", problems(&text, &[]));
}

/// A file holding `secret`, with `mode`, in `dir`.
fn secret_file(dir: &tempfile::TempDir, name: &str, secret: &str, mode: u32) -> String {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.path().join(name);
    std::fs::write(&path, secret).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path.to_str().unwrap().to_owned()
}

/// A cache of the dummy type with `extra` lines, and the required sections.
fn dummy_cache(extra: &str) -> String {
    format!(
        "[[cache]]\nname = \"npm\"\ntype = \"dummy\"\nhosts = [\"npm.example.org\"]\n{extra}\n{MINIMAL}"
    )
}

#[test]
fn deny_entries_are_package_at_version() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [[cache]]
        name = "npm"
        type = "dummy"
        hosts = ["npm.example.org"]
        deny = ["left-pad@1.3.0", "@scope/name@*", "left-pad", "@1.0"]
        "#
    );
    assert_eq!(
        problems(&text, &[]),
        [
            "cache.npm.deny[2]: \"left-pad\" is not <package>@<version> or <package>@*",
            "cache.npm.deny[3]: \"@1.0\" is not <package>@<version> or <package>@*",
        ]
    );
}
