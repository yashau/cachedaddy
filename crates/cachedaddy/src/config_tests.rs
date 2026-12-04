//! Tests of configuration loading, against the dummy plugins.

use std::ffi::OsString;
use std::time::Duration;

use cachedaddy_api::{ByteSize, HumanDuration};
use cachedaddy_core::settings::{ForwardedHeaders, SpaceMark};

use crate::config::{
    Eviction, LoadError, Loaded, LogFormat, Problem, load, parse, render, restart_only_changes,
};
use crate::dummy;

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
fn parses_every_section() {
    let config = loaded(FULL, &[]).config;
    assert_eq!(config.log.format, LogFormat::Pretty);
    assert_eq!(config.log.level, "info,cachedaddy=debug");
    assert_eq!(config.limits.memory, ByteSize(2 << 30));
    assert_eq!(config.limits.max_size, Some(ByteSize(500 << 30)));

    assert_eq!(config.admin.address, "[::1]:9000".parse().unwrap());
    assert_eq!(String::from(config.admin.allow[0]), "::1/128");
    assert_eq!(
        config.shutdown.grace,
        HumanDuration(Duration::from_secs(120))
    );

    assert_eq!(config.listener.len(), 2);
    assert_eq!(config.listener[0].address.port(), 443);
    assert_eq!(config.listener[0].max_connections, 10000);
    assert_eq!(config.listener[0].max_header_size, ByteSize(32 << 10));
    assert_eq!(
        config.listener[0].header_timeout,
        HumanDuration(Duration::from_secs(10))
    );
    assert_eq!(
        config.listener[0].body_timeout,
        HumanDuration(Duration::from_secs(30))
    );
    assert_eq!(
        config.listener[0].idle_timeout,
        HumanDuration(Duration::from_secs(300))
    );
    assert_eq!(String::from(config.listener[0].allow[1]), "2001:db8::/32");
    assert!(config.listener[0].tls.is_some());
    assert_eq!(
        String::from(config.listener[1].trusted_proxies[0]),
        "192.0.2.1/32"
    );
    assert_eq!(
        config.listener[0].forwarded_headers,
        ForwardedHeaders::XForwarded,
        "the default"
    );
    assert_eq!(
        config.listener[1].forwarded_headers,
        ForwardedHeaders::Forwarded
    );

    let [npm, torch] = &config.cache[..] else {
        panic!("{:?}", config.cache);
    };
    assert_eq!(npm.common.name.as_str(), "npm");
    assert_eq!(npm.common.type_name, "dummy");
    let hosts: Vec<String> = npm.common.hosts.iter().map(ToString::to_string).collect();
    assert_eq!(hosts, ["npm.cache.example.org", "npm.old.example.org"]);
    assert_eq!(npm.common.path_prefix.to_string(), "/");
    assert_eq!(npm.common.fetch.max_redirects, 3);
    assert!(npm.common.fetch.redirect_allowed("a.cdn.example.org"));
    assert!(!npm.common.fetch.redirect_allowed("cdn.example.org"));
    assert_eq!(
        npm.common.fetch.negative_ttl,
        Some(HumanDuration(Duration::from_mins(2)))
    );
    assert_eq!(
        npm.common.fetch.headers["authorization"].expose(),
        "Bearer upstream-secret"
    );
    assert_eq!(config.spool.path.to_str(), Some("/srv/cachedaddy/spool"));
    assert_eq!(
        config.touches.interval,
        HumanDuration(Duration::from_secs(30))
    );
    assert_eq!(
        config.eviction,
        Eviction {
            interval: HumanDuration(Duration::from_mins(2)),
            low_water: 90,
            orphan_grace: HumanDuration(Duration::from_mins(20)),
            orphan_grace_min: HumanDuration(Duration::from_secs(45)),
            free_space_low: SpaceMark::Bytes(ByteSize(15 << 30)),
            capacity: Some(ByteSize(2_000_000_000_000)),
        }
    );
    assert_eq!(
        npm.settings["upstream"].as_str(),
        Some("https://registry.npmjs.org/")
    );
    assert_eq!(torch.common.path_prefix.to_string(), "/pypi-torch");
    assert_eq!(torch.common.max_request_body, ByteSize(8 << 20));
    assert_eq!(torch.common.max_size, Some(ByteSize(60 << 30)));
    assert_eq!(
        torch.common.max_idle,
        Some(HumanDuration(Duration::from_hours(720)))
    );

    assert_eq!(config.blob.type_name, "dummy");
    assert_eq!(
        config.metadata.settings["path"].as_str(),
        Some("/var/lib/cachedaddy/metadata.redb")
    );
    assert_eq!(config.exporter[0].name.as_str(), "dummy");
}

#[test]
fn fills_in_defaults() {
    let config = loaded(MINIMAL, &[]).config;
    assert_eq!(config.log.format, LogFormat::Json);
    assert_eq!(config.log.level, "info");
    assert_eq!(config.limits.memory, ByteSize(1 << 30));
    assert_eq!(config.limits.max_size, None);
    assert_eq!(config.admin.address, "127.0.0.1:9464".parse().unwrap());
    assert_eq!(config.admin.allow.len(), 0);
    assert_eq!(
        config.shutdown.grace,
        HumanDuration(Duration::from_secs(30))
    );
    assert!(config.listener.is_empty() && config.cache.is_empty() && config.exporter.is_empty());
    assert_eq!(
        config.spool.path.to_str(),
        Some("/var/lib/cachedaddy/spool")
    );
    assert_eq!(
        config.touches.interval,
        HumanDuration(Duration::from_secs(60))
    );
    assert_eq!(
        config.eviction.interval,
        HumanDuration(Duration::from_mins(5))
    );
    assert_eq!(config.eviction.low_water, 95);
    assert_eq!(
        config.eviction.orphan_grace,
        HumanDuration(Duration::from_mins(10))
    );
    assert_eq!(config.coordination.type_name, "in-process");
    assert!(config.coordination.settings.is_empty());
    assert_eq!(config.stats, cachedaddy_core::settings::Stats::default());
    assert_eq!(
        config.stats.interval,
        HumanDuration(Duration::from_secs(60))
    );
    assert_eq!(
        config.stats.hourly_retention,
        HumanDuration(Duration::from_hours(168))
    );
    assert_eq!(
        config.stats.daily_retention,
        HumanDuration(Duration::from_hours(24 * 90))
    );
    assert_eq!(config.stats.max_groups, 1000);
    assert_eq!(config.stats.bucket, HumanDuration(Duration::from_hours(1)));
}

#[test]
fn the_stats_section_loads() {
    let config = loaded(FULL, &[]).config;
    let stats = &config.stats;
    assert_eq!(stats.interval, HumanDuration(Duration::from_secs(30)));
    assert_eq!(
        stats.hourly_retention,
        HumanDuration(Duration::from_hours(24 * 14))
    );
    assert_eq!(
        stats.daily_retention,
        HumanDuration(Duration::from_hours(24 * 365))
    );
    assert_eq!(stats.max_groups, 500);
    assert_eq!(stats.clients["apps"].len(), 2);
    assert_eq!(stats.clients["ci"][0].len, 16);
}

#[test]
fn stats_settings_are_checked() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [stats]
        interval = "0s"
        bucket = "7m"
        hourly_retention = "1m"
        max_groups = 0
        clients = { empty = [] }
        "#
    );
    assert_eq!(
        problems(&text, &[]),
        [
            "stats.interval: must be at least 1s",
            "stats.bucket: must divide an hour into whole seconds (1h, 30m, 1m, 10s...)",
            "stats.hourly_retention: must be at least bucket (420s)",
            "stats.max_groups: must be at least 1",
            "stats.clients.empty: names no address prefix",
        ]
    );
    let short = format!("{MINIMAL}\n[stats]\nbucket = \"1m\"\n");
    assert_eq!(
        loaded(&short, &[]).config.stats.bucket,
        HumanDuration(Duration::from_mins(1))
    );
    let bad = format!("{MINIMAL}\n[stats]\nclients = {{ ci = [\"10.1.0.0/33\"] }}\n");
    assert_eq!(problems(&bad, &[]).len(), 1, "{:?}", problems(&bad, &[]));
}

#[test]
fn the_coordinator_is_chosen_by_type() {
    let explicit = format!("{MINIMAL}\n[coordination]\ntype = \"in-process\"\n");
    assert_eq!(
        loaded(&explicit, &[]).config.coordination.type_name,
        "in-process"
    );
    let unknown = format!("{MINIMAL}\n[coordination]\ntype = \"etcd\"\n");
    assert_eq!(
        problems(&unknown, &[]),
        ["coordination.type: unknown coordinator type \"etcd\"; this build has: in-process"]
    );
    let extra = format!("{MINIMAL}\n[coordination]\ntype = \"in-process\"\nlease = \"1s\"\n");
    assert_eq!(
        problems(&extra, &[]).len(),
        1,
        "{:?}",
        problems(&extra, &[])
    );
}

#[test]
fn eviction_settings_are_checked() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [eviction]
        interval = "500ms"
        low_water = 0
        "#
    );
    assert_eq!(
        problems(&text, &[]),
        [
            "eviction.interval: must be at least 1s",
            "eviction.low_water: must be a percentage from 1 to 100",
        ]
    );
    let text = format!("{MINIMAL}\n[eviction]\nlow_water = 101\n");
    assert_eq!(
        problems(&text, &[]),
        ["eviction.low_water: must be a percentage from 1 to 100"]
    );
    let text = format!("{MINIMAL}\n[eviction]\nlow_water = 100\norphan_grace = \"0ms\"\n");
    assert_eq!(loaded(&text, &[]).config.eviction.low_water, 100);
    let text = format!("{MINIMAL}\n[eviction]\nmax_size = \"1GiB\"\n");
    assert_eq!(
        problems(&text, &[]),
        [
            "eviction.max_size: unknown field `max_size`, expected one of `interval`, `low_water`, `orphan_grace`, `orphan_grace_min`, `free_space_low`, `capacity`"
        ]
    );
}

#[test]
fn early_orphan_sweeping_is_validated() {
    let eviction = |table: &str| format!("{MINIMAL}\n[eviction]\n{table}\n");
    let defaults = loaded(&eviction(""), &[]).config.eviction;
    assert_eq!(
        defaults.orphan_grace_min,
        HumanDuration(Duration::from_mins(1))
    );
    assert_eq!(defaults.free_space_low, SpaceMark::Percent(10));
    assert_eq!(defaults.capacity, None);
    assert_eq!(defaults.grace_floor(), Duration::from_mins(1));

    let set = loaded(
        &eviction("free_space_low = \"0%\"\norphan_grace = \"20s\""),
        &[],
    )
    .config
    .eviction;
    assert!(set.free_space_low.is_off());
    assert_eq!(
        set.grace_floor(),
        Duration::from_secs(20),
        "a shorter grace is the floor"
    );
    let set = loaded(&eviction("free_space_low = 1073741824"), &[])
        .config
        .eviction;
    assert_eq!(set.free_space_low, SpaceMark::Bytes(ByteSize(1 << 30)));

    assert_eq!(
        problems(
            &eviction("orphan_grace_min = \"500ms\"\nfree_space_low = \"51%\"\ncapacity = 0"),
            &[]
        ),
        [
            "eviction.orphan_grace_min: must be at least 1s: it is what keeps a read on another replica from losing its bytes",
            "eviction.free_space_low: must be a percentage from 0 to 50, or a size",
            "eviction.capacity: must be more than 0 (leave it out for none)",
        ]
    );
    assert_eq!(
        problems(
            &eviction("free_space_low = \"100GiB\"\ncapacity = \"100GiB\""),
            &[]
        ),
        ["eviction.free_space_low: must be less than capacity (100GiB)"]
    );
    for bad in ["\"10.5%\"", "\"-1%\"", "\"300%\"", "\"ten\""] {
        let found = problems(&eviction(&format!("free_space_low = {bad}")), &[]);
        assert_eq!(found.len(), 1, "{bad}: {found:?}");
        assert!(found[0].starts_with("eviction"), "{bad}: {found:?}");
    }
}

#[test]
fn listener_and_cache_limits_have_defaults() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [[listener]]
        address = "[::]:80"

        [[cache]]
        name = "npm"
        type = "dummy"
        hosts = ["npm.example.org"]
        "#
    );
    let config = loaded(&text, &[]).config;
    let listener = &config.listener[0];
    assert_eq!(listener.max_connections, 1024);
    assert_eq!(listener.max_header_size, ByteSize(64 << 10));
    assert_eq!(
        listener.header_timeout,
        HumanDuration(Duration::from_secs(30))
    );
    assert_eq!(
        listener.body_timeout,
        HumanDuration(Duration::from_secs(60))
    );
    assert_eq!(
        listener.idle_timeout,
        HumanDuration(Duration::from_secs(120))
    );
    assert_eq!(config.cache[0].common.max_request_body, ByteSize(1 << 20));
    let fetch = &config.cache[0].common.fetch;
    assert_eq!(
        fetch.connect_timeout,
        HumanDuration(Duration::from_secs(10))
    );
    assert_eq!(
        fetch.response_timeout,
        HumanDuration(Duration::from_secs(30))
    );
    assert_eq!(fetch.read_timeout, HumanDuration(Duration::from_secs(60)));
    assert_eq!(fetch.max_redirects, 5);
    assert!(fetch.redirect_hosts.is_empty() && fetch.headers.is_empty());
    assert_eq!(fetch.negative_ttl, None);
    assert_eq!(
        fetch.stale_if_error,
        HumanDuration(Duration::from_hours(24))
    );
    assert_eq!(fetch.revalidate_timeout, None);
    assert_eq!(fetch.rate_limit_hold, HumanDuration(Duration::from_mins(1)));
    assert_eq!(fetch.max_hold, HumanDuration(Duration::from_hours(1)));
}

#[test]
fn fetch_settings_are_checked() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [touches]
        interval = "0s"

        [[cache]]
        name = "npm"
        type = "dummy"
        hosts = ["npm.example.org"]

        [cache.fetch]
        connect_timeout = "0ms"
        parts = 17
        part_size = "512KiB"
        max_redirects = 21
        revalidate_timeout = "0s"
        redirect_hosts = ["Upper.example.org", "*.", "ok.example.org"]
        headers = { Authorization = "x", x-forwarded-for = "y", x-api-key = "bad\nvalue" }

        [cache.fetch.upstreams."https://mirror.example.org"]
        connect_timeout = "0ms"

        [cache.fetch.upstreams."ftp://mirror.example.org"]
        read_timeout = "5m"

        [cache.fetch.upstreams."https://empty.example.org"]
        "#
    );
    assert_eq!(
        problems(&text, &[]),
        [
            "touches.interval: must be longer than 0ms",
            "cache.npm.fetch.connect_timeout: must be longer than 0ms",
            "cache.npm.fetch.revalidate_timeout: must be longer than 0ms",
            "cache.npm.fetch.parts: must be from 1 (every object whole) to 16",
            "cache.npm.fetch.part_size: must be at least 1MiB",
            "cache.npm.fetch.max_redirects: must be at most 20",
            "cache.npm.fetch.redirect_hosts[0]: \"Upper.example.org\" is not a lowercase host name, `*.` and one (`*.example.com`), or an IP address in its canonical form, without brackets (`2001:db8::1`)",
            "cache.npm.fetch.redirect_hosts[1]: \"*.\" is not a lowercase host name, `*.` and one (`*.example.com`), or an IP address in its canonical form, without brackets (`2001:db8::1`)",
            "cache.npm.fetch.headers.Authorization: not a lowercase header name",
            "cache.npm.fetch.headers.x-forwarded-for: the core sets or strips this field itself",
            "cache.npm.fetch.headers.x-api-key: not a valid header value",
            "cache.npm.fetch.upstreams.\"ftp://mirror.example.org\": not an http:// or https:// URL prefix with a host (and no query)",
            "cache.npm.fetch.upstreams.\"https://empty.example.org\": sets nothing: give connect_timeout, response_timeout, read_timeout, key_exchange or budget",
            "cache.npm.fetch.upstreams.\"https://mirror.example.org\".connect_timeout: must be longer than 0ms",
        ]
    );
}

#[test]
fn listener_limits_are_checked() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [[listener]]
        address = "127.0.0.1:9464"
        max_connections = 0
        max_header_size = "512B"
        header_timeout = "0s"

        [[listener]]
        address = "[::]:80"
        max_header_size = "2MiB"
        idle_timeout = "0ms"
        "#
    );
    assert_eq!(
        problems(&text, &[]),
        [
            "listener[0].address: 127.0.0.1:9464 is the admin listener's",
            "listener[0].max_connections: must be at least 1",
            "listener[0].max_header_size: must be from 1KiB to 1MiB",
            "listener[0].header_timeout: must be longer than 0ms",
            "listener[1].max_header_size: must be from 1KiB to 1MiB",
            "listener[1].idle_timeout: must be longer than 0ms",
        ]
    );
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
fn a_syntax_error_says_where() {
    let found = problems("[log\nlevel = 1", &[]);
    assert_eq!(found.len(), 1);
    assert!(
        found[0].starts_with("TOML parse error at line 1"),
        "{found:?}"
    );
}

#[test]
fn missing_storage_is_named() {
    assert_eq!(
        problems("", &[]),
        [
            "blob: missing: every configuration names its blob store, as `[blob]` with a `type`",
            "metadata: missing: every configuration names its metadata store, as `[metadata]` with a `type`",
        ]
    );
}

#[test]
fn errors_name_the_key_including_inside_plugin_settings() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [logs]

        [limits]
        memory = "lots"

        [[listener]]
        address = "[::]:443"
        tls = { cert = "/c.pem" }

        [[cache]]
        name = "npm"
        type = "dummy"
        hosts = ["npm.example.org"]
        max_size = "60XB"
        upstreem = "https://registry.npmjs.org/"

        [[cache]]
        name = "go"
        type = "go"
        hosts = ["go.example.org"]

        [[cache]]
        type = "dummy"
        hosts = ["bad host"]

        [[cache]]
        type = "dummy"
        hosts = ["ok.example.org"]

        [[cache]]
        name = "prefix"
        type = "dummy"
        hosts = ["ok.example.org"]
        path_prefix = "/x/"
        "#
    );
    let found = problems(&text, &[]);
    let expected = [
        "cache.npm.upstreem: unknown field `upstreem`, expected one of `upstream`, `path`, `token`, `ttl`",
        "cache.npm.max_size: invalid size \"60XB\"",
        "cache.go.type: unknown cache type \"go\"; this build has: dummy",
        "cache[2].hosts[0]: invalid host \"bad host\"",
        "cache[3]: missing field `name`",
        "cache.prefix.path_prefix: invalid path prefix \"/x/\"",
        "limits.memory: invalid size \"lots\"",
        "logs: unknown section; the sections are log, limits, admin, docs, internal, shutdown, outbound, handover, spool, touches, eviction, stats, min_age, listener, cache, blob, metadata, coordination, exporter, acme, certificate, dns",
        "listener[0].tls: `cert` needs `key`",
    ];
    assert_eq!(found.len(), expected.len(), "{found:#?}");
    for (found, want) in found.iter().zip(expected) {
        assert!(found.starts_with(want), "{found:?} is not {want:?}");
    }
}

#[test]
fn hosts_that_normalise_to_one_name_clash() {
    // Requests' authorities are normalised (case, a trailing dot, an IPv6 address's spelling),
    // so names that normalise alike would be one route: refused, in one cache or two.
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [[cache]]
        name = "a"
        type = "dummy"
        hosts = ["2001:db8::1", "x.example.org"]
        [[cache]]
        name = "b"
        type = "dummy"
        hosts = ["2001:DB8:0:0::1", "y.example.org", "Y.Example.org"]
        "#
    );
    let found = problems(&text, &[]);
    let expected = [
        "cache.b.hosts: 2001:db8::1/ is also cache \"a\"",
        "cache.b.hosts: y.example.org/ is also cache \"b\"",
    ];
    for want in expected {
        assert!(
            found.iter().any(|f| f.starts_with(want)),
            "no {want:?} in {found:#?}"
        );
    }
    assert_eq!(found.len(), expected.len(), "{found:#?}");
    // A trailing dot or a port is not a host at all.
    for host in ["x.example.org.", "x.example.org:8080", "[2001:db8::1]"] {
        let text =
            format!("{MINIMAL}\n[[cache]]\nname = \"a\"\ntype = \"dummy\"\nhosts = [\"{host}\"]\n");
        let found = problems(&text, &[]);
        assert!(
            found.iter().any(|f| f.contains("invalid host")),
            "{host}: {found:#?}"
        );
    }
}

#[test]
fn clashes_between_sections_are_caught() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [log]
        level = "info,=nonsense="

        [[listener]]
        address = "[::]:80"
        [[listener]]
        address = "[::]:80"

        [[cache]]
        name = "a"
        type = "dummy"
        hosts = ["x.example.org"]
        [[cache]]
        name = "a"
        type = "dummy"
        hosts = ["X.example.org"]
        [[cache]]
        name = "b"
        type = "dummy"
        hosts = []

        [[exporter]]
        type = "dummy"
        [[exporter]]
        type = "dummy"
        "#
    );
    let found = problems(&text, &[]);
    let expected = [
        "log.level: not a level",
        "listener[1].address: [::]:80 is used by an earlier listener",
        "cache.a.name: another cache is named \"a\"",
        "cache.a.hosts: x.example.org/ is also cache \"a\"",
        "cache.b.hosts: list at least one host",
        "exporter.dummy.name: another exporter is named \"dummy\"",
    ];
    for want in expected {
        assert!(
            found.iter().any(|f| f.starts_with(want)),
            "no {want:?} in {found:#?}"
        );
    }
    assert_eq!(found.len(), expected.len(), "{found:#?}");
}

#[test]
fn listeners_that_would_take_each_others_connections_are_refused() {
    let found = problems(
        &format!(
            "{MINIMAL}\n{}",
            r#"
            [admin]
            address = "[::]:9464"

            [[listener]]
            address = "[::]:443"
            [[listener]]
            address = "0.0.0.0:443"
            [[listener]]
            address = "127.0.0.1:9464"
            [[listener]]
            name = "v6"
            address = "[::]:80"
            ipv6_only = true
            [[listener]]
            name = "v4"
            address = "0.0.0.0:80"
            [[listener]]
            name = "specific"
            address = "192.0.2.1:80"
            [[listener]]
            name = "mapped"
            address = "0.0.0.0:8080"
            ipv6_only = true
            "#
        ),
        &[],
    );
    let expected = [
        "listener[1].address: 0.0.0.0:443 overlaps an earlier listener's [::]:443, which takes \
         IPv4 as well as IPv6: set ipv6_only = true on the IPv6 one",
        "listener[2].address: 127.0.0.1:9464 is the admin listener's",
        "listener.specific.address: 192.0.2.1:80 overlaps an earlier listener's 0.0.0.0:80",
        "listener.mapped.ipv6_only: 0.0.0.0:8080 is an IPv4 address",
    ];
    for want in expected {
        assert!(
            found.iter().any(|f| f.starts_with(want)),
            "no {want:?} in {found:#?}"
        );
    }
    assert_eq!(found.len(), expected.len(), "{found:#?}");
}

#[test]
fn address_prefixes_must_be_networks() {
    let found = problems(
        &format!(
            "{MINIMAL}\n{}",
            r#"
            [[listener]]
            address = "[::]:80"
            allow = ["10.0.0.1/8", "10.0.0.0/33", "fe80::/10", "fe80::1/10"]
            "#
        ),
        &[],
    );
    assert_eq!(
        found,
        ["listener[0].allow[0]: address prefix \"10.0.0.1/8\" has host bits set after /8",]
    );
}

#[test]
fn override_problems_name_the_variable() {
    let found = problems(
        MINIMAL,
        &[
            ("CACHEDADDY_BLOB__TYPE__X", "x"),
            ("CACHEDADDY_LIMITS__MEMORY", "huge"),
        ],
    );
    assert_eq!(
        found,
        [
            "CACHEDADDY_BLOB__TYPE__X: `blob.type` is not a table",
            "limits.memory: invalid size \"huge\": write bytes, or a whole number with a unit (B, KiB, MiB, GiB, TiB, KB, MB, GB, TB)",
        ]
    );
}

#[test]
#[cfg_attr(miri, ignore = "opens a file, which Miri's isolation refuses")]
fn load_names_the_file() {
    let registry = dummy::registry();
    let missing = std::path::Path::new("/nonexistent/cachedaddy.toml");
    let error = load(missing, vars(&[]), &registry).unwrap_err();
    assert!(matches!(error, LoadError::Read { .. }), "{error:?}");
    assert!(
        error
            .to_string()
            .starts_with("cannot read the configuration /nonexistent/cachedaddy.toml: ")
    );

    let invalid = LoadError::Invalid {
        path: missing.to_owned(),
        problems: vec![Problem {
            key: "log.level".to_owned(),
            message: "bad".to_owned(),
        }],
    };
    assert_eq!(
        invalid.to_string(),
        "the configuration /nonexistent/cachedaddy.toml is invalid:\n  log.level: bad"
    );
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
    // Of `[log]`, a reload applies the level; the format and the access lines need a restart.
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
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and files, which Miri's isolation refuses"
)]
fn secrets_are_read_from_files() {
    let dir = tempfile::tempdir().unwrap();
    let header = secret_file(&dir, "authorization", "Bearer from-a-file\n", 0o400);
    let token = secret_file(&dir, "token", "cache-token\r\n", 0o440);
    let exporter = secret_file(&dir, "exporter", "exporter-token", 0o600);
    let text = dummy_cache(&format!(
        "token_file = {token:?}\nfetch = {{ headers = {{ authorization_file = {header:?} }} }}\n\n[[exporter]]\ntype = \"dummy\""
    ));
    let config = loaded(
        &text,
        &[("CACHEDADDY_EXPORTER__DUMMY__TOKEN_FILE", &exporter)],
    )
    .config;
    let authorization = &config.cache[0].common.fetch.headers["authorization"];
    assert_eq!(
        authorization.expose(),
        "Bearer from-a-file",
        "one newline trimmed"
    );
    assert_eq!(authorization.file(), Some(std::path::Path::new(&header)));
    let rendered = render(&config).unwrap();
    for (path, secret) in [
        (&header, "from-a-file"),
        (&token, "cache-token"),
        (&exporter, "exporter-token"),
    ] {
        assert!(!rendered.contains(secret), "{rendered}");
        assert!(
            rendered.contains(&format!("\"<redacted, read from {path}>\"")),
            "{rendered}"
        );
    }
    assert!(
        rendered.contains(&format!(
            "authorization = \"<redacted, read from {header}>\""
        )),
        "printed under the secret's own key: {rendered}"
    );
}

/// The PostgreSQL coordinator's section adds keys of its own to the connection's: its `ca_file`
/// is a path, as `[metadata]`'s is, not a secret read from a file into `ca`, and its
/// `password_file` is one.
#[cfg(all(feature = "coord-pg", feature = "blob-fs", feature = "meta-redb"))]
#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and files, which Miri's isolation refuses"
)]
fn the_coordinators_ca_file_is_a_path_and_its_password_file_a_secret() {
    let dir = tempfile::tempdir().unwrap();
    let password = secret_file(&dir, "password", "hunter2", 0o400);
    let text = format!(
        "[blob]\ntype = \"fs\"\npath = \"/var/lib/x\"\n[metadata]\ntype = \"redb\"\npath = \"/var/lib/x.redb\"\n[coordination]\ntype = \"postgres\"\nca_file = \"/etc/cachedaddy/db-ca.pem\"\npassword_file = {password:?}\nowner = \"replica-1:9465\"\n"
    );
    let config = parse(&text, vars(&[]), &crate::registry::Registry::compiled_in())
        .unwrap_or_else(|problems| panic!("{problems:#?}"))
        .config;
    let rendered = render(&config).unwrap();
    assert!(
        rendered.contains("ca_file = \"/etc/cachedaddy/db-ca.pem\""),
        "{rendered}"
    );
    assert!(!rendered.contains("hunter2"), "{rendered}");
    assert!(
        rendered.contains(&format!("\"<redacted, read from {password}>\"")),
        "{rendered}"
    );
}

#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and files, which Miri's isolation refuses"
)]
fn a_secret_file_is_refused_when_others_may_use_it_or_it_is_unusable() {
    let dir = tempfile::tempdir().unwrap();
    let open = secret_file(&dir, "open", "s3cret", 0o644);
    let writable = secret_file(&dir, "writable", "s3cret", 0o602);
    let empty = secret_file(&dir, "empty", "\n", 0o400);
    let missing = dir.path().join("missing");
    let missing = missing.to_str().unwrap();
    let advice = "make it readable by the server's user or group alone, such as 0400 or 0440";
    for (value, expected) in [
        (
            format!("{open:?}"),
            format!("{open} is readable by other users (mode 0644); {advice}"),
        ),
        (
            format!("{writable:?}"),
            format!("{writable} is writable by other users (mode 0602); {advice}"),
        ),
        (format!("{empty:?}"), format!("{empty} is empty")),
        (
            format!("{missing:?}"),
            format!("cannot read {missing}: No such file or directory (os error 2)"),
        ),
        (
            "\"relative/token\"".to_owned(),
            "\"relative/token\" is not an absolute path".to_owned(),
        ),
    ] {
        assert_eq!(
            problems(&dummy_cache(&format!("token_file = {value}")), &[]),
            [format!("cache.npm: token_file: {expected}")]
        );
    }
    assert_eq!(
        problems(&dummy_cache("token_file = 1"), &[]),
        ["cache.npm: token_file: expected the path of the file that holds `token`"]
    );
}

#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and files, which Miri's isolation refuses"
)]
fn a_secret_is_given_once_and_only_a_secret_comes_from_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let token = secret_file(&dir, "token", "s3cret", 0o400);
    let both = "cache.npm: both `token` and `token_file` are set; set one";
    assert_eq!(
        problems(
            &dummy_cache(&format!("token = \"inline\"\ntoken_file = {token:?}")),
            &[]
        ),
        [both]
    );
    assert_eq!(
        problems(
            &dummy_cache("token = \"inline\""),
            &[("CACHEDADDY_CACHE__NPM__TOKEN_FILE", &token)]
        ),
        [both]
    );
    assert_eq!(
        problems(&dummy_cache(&format!("upstream_file = {token:?}")), &[]),
        ["cache.npm.upstream: upstream_file: only a secret can be read from a file"]
    );
}

#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and files, which Miri's isolation refuses"
)]
fn a_reload_counts_a_changed_secret_file_of_a_restart_only_section() {
    let dir = tempfile::tempdir().unwrap();
    let token = secret_file(&dir, "token", "first", 0o600);
    let text = format!(
        "[blob]\ntype = \"dummy\"\ntoken_file = {token:?}\n\n[metadata]\ntype = \"dummy\"\n"
    );
    let running = loaded(&text, &[]).config;
    assert_eq!(
        restart_only_changes(&running, &loaded(&text, &[]).config),
        Vec::<&str>::new()
    );
    std::fs::write(&token, "second").unwrap();
    assert_eq!(
        restart_only_changes(&running, &loaded(&text, &[]).config),
        ["blob"],
        "the file is read again, and what it holds counts"
    );
}

#[test]
fn acme_certificates_and_providers_name_each_other() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [acme]
        directory = "https://acme.example.org/directory"
        accept_terms = true
        contact = ["mailto:ops@example.org"]
        resolvers = ["192.0.2.53:53"]

        [[certificate]]
        name = "main"
        names = ["cache.example.org", "*.cache.example.org"]
        dns = "primary"
        profile = "shortlived"

        [[dns]]
        name = "primary"
        type = "dummy"
        token = "dns-secret"

        [[listener]]
        address = "[::]:443"
        tls = { certificate = "main" }
        "#
    );
    let config = loaded(&text, &[]).config;
    let acme = config.acme.as_ref().unwrap();
    assert!(acme.accept_terms);
    assert_eq!(
        acme.propagation_timeout,
        HumanDuration(Duration::from_secs(120))
    );
    assert!(acme.follow_cname);
    assert_eq!(
        config.certificate[0].identifiers(),
        ["cache.example.org", "*.cache.example.org"]
    );
    assert_eq!(config.dns[0].name.as_str(), "primary");
    assert_eq!(
        config.listener[0]
            .tls
            .as_ref()
            .unwrap()
            .certificate
            .as_deref(),
        Some("main")
    );
    // The provider's secret is redacted like any other.
    let rendered = render(&config).unwrap();
    assert!(!rendered.contains("dns-secret"), "{rendered}");
}

#[test]
fn acme_mistakes_are_named_by_key() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [acme]
        directory = "http://acme.example.org/directory"
        contact = ["ops@example.org"]
        propagation_timeout = "0s"

        [[certificate]]
        name = "main"
        names = ["cache.example.org", "CACHE.example.org", "a.*.example.org", "localhost"]
        dns = "missing"

        [[certificate]]
        name = "main"
        names = []
        dns = "primary"

        [[dns]]
        name = "primary"
        type = "dummy"

        [[dns]]
        name = "primary"
        type = "dummy"

        [[listener]]
        address = "[::]:443"
        tls = { certificate = "other" }

        [[listener]]
        address = "[::]:8443"
        tls = { certificate = "main", cert = "/c.pem", key = "/k.pem" }

        [[listener]]
        address = "[::]:9443"
        tls = { key = "/k.pem" }

        [[listener]]
        address = "[::]:10443"
        tls = {}
        "#
    );
    let found = problems(&text, &[]);
    let expected = [
        "listener[0].tls.certificate: no [[certificate]] is named \"other\"",
        "listener[1].tls: give either `certificate` or `cert` and `key`, not both",
        "listener[2].tls: `key` needs `cert`",
        "listener[3].tls: give `cert` and `key` (PEM files) or `certificate`",
        "certificate.main.names: \"CACHE.example.org\" is listed twice",
        "certificate.main.names: \"a.*.example.org\": a wildcard is only `*.` at the start",
        "certificate.main.names: \"localhost\": needs at least two labels",
        "certificate.main.dns: no [[dns]] provider is named \"missing\"",
        "certificate.main.name: another certificate is named \"main\"",
        "certificate.main.names: list at least one DNS name",
        "dns.primary.name: another DNS provider is named \"primary\"",
        "acme.accept_terms: must be true",
        "acme.directory: must be an https:// URL",
        "acme.contact: \"ops@example.org\" is not a URL; write mailto:ops@example.org",
        "acme.propagation_timeout: must be at least 1s",
    ];
    assert_eq!(found.len(), expected.len(), "{found:#?}");
    for (found, want) in found.iter().zip(expected) {
        assert!(found.starts_with(want), "{found:?} is not {want:?}");
    }
}

#[test]
fn a_certificate_needs_acme() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [[certificate]]
        name = "main"
        names = ["cache.example.org"]
        dns = "primary"

        [[dns]]
        name = "primary"
        type = "dummy"
        "#
    );
    assert_eq!(
        problems(&text, &[]),
        [
            "acme: missing: a [[certificate]] is ordered with the ACME server and account [acme] names"
        ]
    );
}

#[test]
fn a_cache_names_its_job_token_validator() {
    let text = FULL.replace(
        "[[cache]]\nname = \"npm\"",
        "[[cache]]\nname = \"actions\"\ntype = \"dummy\"\nhosts = [\"actions.cache.example.org\"]\n\n[cache.job_token]\ntype = \"dummy\"\nttl = \"1m\"\n\n[[cache]]\nname = \"npm\"",
    );
    let loaded = loaded(&text, &[]);
    let actions = &loaded.config.cache[0];
    assert_eq!(actions.common.name.as_str(), "actions");
    assert_eq!(actions.job_token.as_ref().unwrap().type_name, "dummy");
    assert!(loaded.config.cache[1].job_token.is_none());
    let names: Vec<&str> = loaded
        .plugins
        .validators
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(names, ["actions"]);
    // It prints back with the configuration.
    assert!(
        render(&loaded.config)
            .unwrap()
            .contains("[cache.job_token]")
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let instances = runtime.block_on(loaded.plugins.build()).unwrap();
    let table = crate::serve::routes(
        &loaded.config,
        &instances.caches,
        &instances.validators,
        &instances.auth,
    )
    .unwrap();
    let (route, _) = table
        .route(
            loaded.config.listener[0].address,
            "actions.cache.example.org",
            "/twirp",
        )
        .unwrap();
    assert!(route.validator.is_some(), "the route verifies with it");
    let (route, _) = table
        .route(
            loaded.config.listener[0].address,
            "npm.cache.example.org",
            "/",
        )
        .unwrap();
    assert!(route.validator.is_none());
    assert_eq!(instances.validators.len(), 1);

    let wrong = FULL.replace(
        "[[cache]]\nname = \"npm\"",
        "[[cache]]\nname = \"actions\"\ntype = \"dummy\"\nhosts = [\"actions.cache.example.org\"]\njob_token = { type = \"nope\", audience = \"x\" }\n\n[[cache]]\nname = \"npm\"",
    );
    let found = problems(&wrong, &[]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("cache.actions.job_token.type: "),
        "{found:?}"
    );
    let bad_key = FULL.replace(
        "[[cache]]\nname = \"npm\"",
        "[[cache]]\nname = \"actions\"\ntype = \"dummy\"\nhosts = [\"actions.cache.example.org\"]\njob_token = { type = \"dummy\", audience = \"x\" }\n\n[[cache]]\nname = \"npm\"",
    );
    let found = problems(&bad_key, &[]);
    assert!(
        found[0].starts_with("cache.actions.job_token.audience"),
        "{found:?}"
    );
}

/// Two caches naming `[[auth]]` schemes.
const AUTH: &str = r#"
[[listener]]
address = "127.0.0.1:8080"
auth_failures = { max = 5, per = "10m" }

[[auth]]
name = "local"
type = "dummy"
token = "a-secret"

[[auth]]
type = "dummy"

[[cache]]
name = "npm"
type = "dummy"
hosts = ["npm.example.org"]
auth = ["local", "dummy"]

[[cache]]
name = "open"
type = "dummy"
hosts = ["open.example.org"]

[blob]
type = "dummy"

[metadata]
type = "dummy"
"#;

#[test]
fn caches_name_their_auth_schemes() {
    let loaded = loaded(AUTH, &[]);
    let config = &loaded.config;
    let names: Vec<&str> = config.auth.iter().map(|a| a.name.as_str()).collect();
    // An unnamed scheme is named by its type.
    assert_eq!(names, ["local", "dummy"]);
    let npm: Vec<&str> = config.cache[0]
        .common
        .auth
        .iter()
        .map(cachedaddy_api::InstanceName::as_str)
        .collect();
    assert_eq!(npm, ["local", "dummy"]);
    assert_eq!(config.cache[1].common.auth, []);
    assert_eq!(config.listener[0].auth_failures.max, 5);
    assert_eq!(
        config.listener[0].auth_failures.per,
        HumanDuration(Duration::from_mins(10))
    );
    let printed = render(config).unwrap();
    assert!(printed.contains("[[auth]]"), "{printed}");
    assert!(
        printed.contains("auth = [\"local\", \"dummy\"]"),
        "{printed}"
    );
    assert!(!printed.contains("a-secret"), "{printed}");
    // Defaults: ten refusals a minute.
    let text = format!("[[listener]]\naddress = \"127.0.0.1:8080\"\n{MINIMAL}");
    let default = loaded_with(&text).config.listener[0].auth_failures;
    assert_eq!(default.max, 10);
    assert_eq!(default.per, HumanDuration(Duration::from_mins(1)));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let instances = runtime.block_on(loaded.plugins.build()).unwrap();
    assert_eq!(instances.auth.len(), 2);
    let table = crate::serve::routes(
        config,
        &instances.caches,
        &instances.validators,
        &instances.auth,
    )
    .unwrap();
    let (npm, _) = table
        .route(config.listener[0].address, "npm.example.org", "/")
        .unwrap();
    assert_eq!(npm.auth.len(), 2, "the route checks with both");
    let (open, _) = table
        .route(config.listener[0].address, "open.example.org", "/")
        .unwrap();
    assert_eq!(open.auth.len(), 0);
    assert_eq!(npm.anonymous_from, []);
}

#[test]
fn anonymous_prefixes_go_with_auth() {
    let text = AUTH.replace(
        "auth = [\"local\", \"dummy\"]",
        "auth = [\"local\", \"dummy\"]\nanonymous_from = [\"10.0.0.0/8\", \"2001:db8::/32\"]",
    );
    let loaded = loaded(&text, &[]);
    let printed = render(&loaded.config).unwrap();
    assert!(
        printed.contains("anonymous_from = [\"10.0.0.0/8\", \"2001:db8::/32\"]"),
        "{printed}"
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let instances = runtime.block_on(loaded.plugins.build()).unwrap();
    let table = crate::serve::routes(
        &loaded.config,
        &instances.caches,
        &instances.validators,
        &instances.auth,
    )
    .unwrap();
    let (npm, _) = table
        .route(loaded.config.listener[0].address, "npm.example.org", "/")
        .unwrap();
    let inside: std::net::IpAddr = "10.1.2.3".parse().unwrap();
    assert!(npm.anonymous_from.iter().any(|p| p.contains(inside)));
    assert_eq!(npm.anonymous_from.len(), 2);
    // A cache without auth admits everyone already: the setting would mean nothing.
    let found = problems(
        &AUTH.replace(
            "hosts = [\"open.example.org\"]",
            "hosts = [\"open.example.org\"]\nanonymous_from = [\"10.0.0.0/8\"]",
        ),
        &[],
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("cache.open.anonymous_from: a cache without `auth`"),
        "{found:?}"
    );
    let found = problems(
        &AUTH.replace(
            "hosts = [\"open.example.org\"]",
            "hosts = [\"open.example.org\"]\nanonymous_from = [\"not-a-prefix\"]",
        ),
        &[],
    );
    assert!(
        found[0].starts_with("cache.open.anonymous_from"),
        "{found:?}"
    );
}

fn loaded_with(text: &str) -> Loaded {
    loaded(text, &[])
}

#[test]
fn auth_problems_are_named_by_their_key() {
    let found = problems(
        &AUTH
            .replace(
                "auth = [\"local\", \"dummy\"]",
                "auth = [\"local\", \"nobody\"]",
            )
            .replace("max = 5, per = \"10m\"", "max = 0, per = \"0s\""),
        &[],
    );
    assert_eq!(
        found,
        [
            "listener[0].auth_failures.max: must be at least 1",
            "listener[0].auth_failures.per: must be longer than 0ms",
            "cache.npm.auth[1]: no `[[auth]]` is named \"nobody\"; there are local, dummy",
        ]
    );
    let found = problems(&AUTH.replace("name = \"local\"", "name = \"dummy\""), &[]);
    assert_eq!(
        found,
        [
            "auth.dummy.name: another auth scheme is named \"dummy\"",
            "cache.npm.auth[0]: no `[[auth]]` is named \"local\"; there are dummy, dummy",
        ]
    );
    // A scheme whose settings are wrong is reported once, not again for each cache naming it.
    let found = problems(&AUTH.replace("token = \"a-secret\"", "secret = 1"), &[]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("auth.local.secret: unknown field `secret`"),
        "{found:?}"
    );
    let found = problems(
        &AUTH.replace("type = \"dummy\"\ntoken", "type = \"ldap\"\ntoken"),
        &[],
    );
    assert!(found[0].starts_with("auth.local.type: "), "{found:?}");
}

#[test]
fn the_admin_listener_names_auth_schemes() {
    let text = format!("{AUTH}\n[admin]\nauth = [\"local\"]\nauth_failures = {{ max = 3 }}\n");
    let loaded = loaded_with(&text);
    let admin = &loaded.config.admin;
    assert_eq!(admin.auth.len(), 1);
    assert_eq!(admin.auth[0].as_str(), "local");
    assert_eq!(admin.auth_failures.max, 3);
    assert!(
        render(&loaded.config)
            .unwrap()
            .contains("auth = [\"local\"]")
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let instances = runtime.block_on(loaded.plugins.build()).unwrap();
    let spec = crate::serve::spec_of(&loaded.config, &instances).unwrap();
    assert_eq!(
        spec.admin_auth.len(),
        1,
        "the admin listener checks with it"
    );
    // Unset, as before: no schemes, `allow` alone.
    let instances = runtime.block_on(loaded_with(AUTH).plugins.build()).unwrap();
    let spec = crate::serve::spec_of(&loaded_with(AUTH).config, &instances).unwrap();
    assert!(spec.admin_auth.is_empty());

    let found = problems(
        &format!("{AUTH}\n[admin]\nauth = [\"nobody\"]\nauth_failures = {{ max = 0 }}\n"),
        &[],
    );
    assert_eq!(
        found,
        [
            "admin.auth_failures.max: must be at least 1",
            "admin.auth[0]: no `[[auth]]` is named \"nobody\"; there are local, dummy",
        ]
    );
}

/// The static scheme's secrets come from files and the environment like every secret.
#[cfg(feature = "auth-static")]
#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and a file, which Miri's isolation refuses"
)]
fn static_principals_take_secrets_from_files_and_the_environment() {
    use std::os::unix::fs::PermissionsExt as _;

    let scratch = tempfile::tempdir().unwrap();
    let token = scratch.path().join("ci-token");
    std::fs::write(&token, "file-token-0123456789\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let text = format!(
        "[[auth]]\nname = 'local'\ntype = 'static'\n\n[[auth.principals]]\nname = 'ci'\ntoken_file = '{}'\n\n[[auth.principals]]\nname = 'bot'\ntoken = 'placeholder-0123456789'\n{MINIMAL}",
        token.display()
    );
    let mut registry = dummy::registry();
    registry.auth.add(cachedaddy_auth_static::Factory);
    let parsed = parse(
        &text,
        vars(&[(
            "CACHEDADDY_AUTH__LOCAL__PRINCIPALS__BOT__TOKEN",
            "env-token-0123456789",
        )]),
        &registry,
    )
    .unwrap();
    let printed = render(&parsed.config).unwrap();
    assert!(
        printed.contains(&format!(
            "token = \"<redacted, read from {}>\"",
            token.display()
        )),
        "{printed}"
    );
    assert!(!printed.contains("token-0123456789"), "{printed}");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let instances = runtime.block_on(parsed.plugins.build()).unwrap();
    let scheme = &instances.auth[0].1;
    let who = |token: &str| {
        let credential = cachedaddy_api::Credential::Token(token.to_owned());
        match runtime.block_on(scheme.authenticate(&credential)) {
            cachedaddy_api::AuthDecision::Allow(principal) => Some(principal.name),
            cachedaddy_api::AuthDecision::Deny | cachedaddy_api::AuthDecision::Unavailable(_) => {
                None
            }
        }
    };
    assert_eq!(who("file-token-0123456789").as_deref(), Some("ci"));
    assert_eq!(who("env-token-0123456789").as_deref(), Some("bot"));
    assert_eq!(who("placeholder-0123456789"), None);
    // A weak token is refused when the configuration loads, keyed by the scheme.
    let weak = text.replace("placeholder-0123456789", "short");
    let found = match parse(&weak, vars(&[]), &registry) {
        Ok(_) => panic!("accepted"),
        Err(problems) => problems.iter().map(ToString::to_string).collect::<Vec<_>>(),
    };
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("auth.local: principals[1] (\"bot\"): a token has at least 16"),
        "{found:?}"
    );
}

#[test]
fn exporters_take_the_cores_queue_and_send_keys_beside_their_own() {
    let text = format!(
        "{MINIMAL}\n[[exporter]]\nname = \"collector\"\ntype = \"dummy\"\ntoken = \"t\"\nqueue_size = 64\nbatch_size = 8\nbatch_interval = \"2s\"\ntimeout = \"3s\"\nca_file = \"/etc/cachedaddy/ca.pem\"\n"
    );
    let config = loaded(&text, &[]).config;
    let exporter = &config.exporter[0];
    assert_eq!(exporter.name.as_str(), "collector");
    assert_eq!(exporter.export.queue_size, 64);
    assert_eq!(exporter.export.batch_size, 8);
    assert_eq!(
        exporter.export.batch_interval,
        HumanDuration(Duration::from_secs(2))
    );
    assert_eq!(
        exporter.export.timeout,
        HumanDuration(Duration::from_secs(3))
    );
    assert_eq!(
        exporter.export.ca_file.as_deref(),
        Some(std::path::Path::new("/etc/cachedaddy/ca.pem"))
    );
    // The core's keys are not the plugin's: the plugin sees only its token.
    assert_eq!(exporter.settings.len(), 1);
    // Defaults, printed by check-config.
    let defaults = loaded(&format!("{MINIMAL}\n[[exporter]]\ntype = \"dummy\"\n"), &[]).config;
    assert_eq!(
        defaults.exporter[0].export,
        crate::config::Export::default()
    );
    let rendered = render(&defaults).unwrap();
    assert!(rendered.contains("queue_size = 2048"), "{rendered}");

    let found = problems(
        &format!(
            "{MINIMAL}\n[[exporter]]\ntype = \"dummy\"\nqueue_size = 0\ntimeout = \"0ms\"\nca_file = \"ca.pem\"\n"
        ),
        &[],
    );
    for want in [
        "exporter.dummy.queue_size: must be at least 1",
        "exporter.dummy.timeout: must be longer than 0ms",
        "exporter.dummy.ca_file: must be an absolute path",
    ] {
        assert!(found.iter().any(|f| f == want), "no {want:?} in {found:#?}");
    }
}

#[test]
fn the_log_level_takes_the_modes_the_alias_and_directives() {
    for level in ["debug", "info", "warning", "warn", "error", "trace"] {
        let text = format!("{MINIMAL}\n[log]\nlevel = \"{level}\"\n");
        assert_eq!(loaded(&text, &[]).config.log.level, level);
    }
    let directives = format!("{MINIMAL}\n[log]\nlevel = \"warn,cachedaddy::access=info\"\n");
    assert_eq!(
        loaded(&directives, &[]).config.log.level,
        "warn,cachedaddy::access=info"
    );
    // The environment overrides it.
    let from_env = loaded(MINIMAL, &[("CACHEDADDY_LOG__LEVEL", "warning")]).config;
    assert_eq!(from_env.log.level, "warning");
    // A misspelt mode is refused, naming the key and the modes.
    let found = problems(&format!("{MINIMAL}\n[log]\nlevel = \"debgu\"\n"), &[]);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(
        found[0].starts_with("log.level: not a level: \"debgu\"") && found[0].contains("warning"),
        "{found:#?}"
    );
    let found = problems(MINIMAL, &[("CACHEDADDY_LOG__LEVEL", "loud")]);
    assert!(
        found
            .iter()
            .any(|f| f.starts_with("log.level: not a level")),
        "{found:#?}"
    );
}

#[test]
fn exporters_choose_their_access_lines_and_stdout_its_own() {
    // By default: failed requests' lines only, every one of them; stdout gets all.
    let defaults = loaded(&format!("{MINIMAL}\n[[exporter]]\ntype = \"dummy\"\n"), &[]).config;
    let export = &defaults.exporter[0].export;
    assert_eq!(
        export.access,
        cachedaddy_core::settings::AccessLines::Errors
    );
    assert!((export.access_sample - 1.0).abs() < f64::EPSILON);
    assert_eq!(export.access_slow, None);
    assert!(defaults.log.access);
    let rendered = render(&defaults).unwrap();
    assert!(rendered.contains("access = \"errors\""), "{rendered}");

    let text = format!(
        "{MINIMAL}\n[log]\naccess = false\n[[exporter]]\ntype = \"dummy\"\naccess = \"all\"\naccess_sample = 0.01\naccess_slow = \"10s\"\n"
    );
    let config = loaded(&text, &[]).config;
    let export = &config.exporter[0].export;
    assert_eq!(export.access, cachedaddy_core::settings::AccessLines::All);
    assert!((export.access_sample - 0.01).abs() < f64::EPSILON);
    assert_eq!(
        export.access_slow,
        Some(HumanDuration(Duration::from_secs(10)))
    );
    assert!(!config.log.access);
    // The core's keys, not the plugin's.
    assert_eq!(config.exporter[0].settings.len(), 0);

    let found = problems(
        &format!(
            "{MINIMAL}\n[[exporter]]\ntype = \"dummy\"\naccess_sample = 1.5\naccess_slow = \"0ms\"\n"
        ),
        &[],
    );
    for want in [
        "exporter.dummy.access_sample: must be from 0.0 to 1.0",
        "exporter.dummy.access_slow: must be longer than 0ms",
    ] {
        assert!(found.iter().any(|f| f == want), "no {want:?} in {found:#?}");
    }
    let found = problems(
        &format!("{MINIMAL}\n[[exporter]]\ntype = \"dummy\"\naccess = \"some\"\n"),
        &[],
    );
    assert!(
        found.iter().any(|f| f.starts_with("exporter.dummy")),
        "{found:#?}"
    );
}

#[test]
fn a_minimum_release_age_loads_from_the_section_and_each_cache() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [min_age]
        age = "3d"
        mode = "report"

        [[cache]]
        name = "npm"
        type = "dummy"
        hosts = ["npm.example.org"]
        min_age = { mode = "enforce", exempt = ["@myorg/*"], packages = { "left-pad" = "7d", fast = "0ms" } }

        [[cache]]
        name = "pypi"
        type = "dummy"
        hosts = ["pypi.example.org"]
        "#
    );
    let config = loaded(&text, &[]).config;
    assert_eq!(
        config.min_age.age,
        Some(HumanDuration(Duration::from_hours(72)))
    );
    let npm = config.cache[0].common.min_age.as_ref().unwrap();
    assert_eq!(npm.age, None);
    assert_eq!(npm.exempt, ["@myorg/*"]);
    assert_eq!(
        npm.packages["left-pad"],
        HumanDuration(Duration::from_hours(168))
    );
    assert_eq!(config.cache[1].common.min_age, None);
    // Printed as loaded, and read back the same.
    let rendered = render(&config).unwrap();
    assert!(rendered.contains("[min_age]"), "{rendered}");
    assert_eq!(render(&loaded(&rendered, &[]).config).unwrap(), rendered);
    // Left out, the section is not printed.
    assert!(
        !render(&loaded(MINIMAL, &[]).config)
            .unwrap()
            .contains("min_age")
    );
}

#[test]
fn minimum_release_age_settings_are_checked() {
    let unknown = format!(
        "{MINIMAL}\n{}",
        r#"
        [min_age]
        mode = "sometimes"

        [[cache]]
        name = "npm"
        type = "dummy"
        hosts = ["npm.example.org"]
        min_age = { colour = "red" }
        "#
    );
    let found = problems(&unknown, &[]);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(
        found.iter().any(|f| f.starts_with("min_age.mode")),
        "{found:?}"
    );
    assert!(found.iter().any(|f| f.contains("colour")), "{found:?}");
    let checked = format!(
        "{MINIMAL}\n{}",
        r#"
        [[cache]]
        name = "npm"
        type = "dummy"
        hosts = ["npm.example.org"]
        min_age = { exempt = [""], packages = { "@org/*" = "1d" } }
        "#
    );
    assert_eq!(
        problems(&checked, &[]),
        [
            "cache.npm.min_age.exempt[0]: must not be empty",
            "cache.npm.min_age.packages.@org/*: must name one package (patterns go in exempt)",
        ]
    );
}

/// Blob, metadata and a PostgreSQL coordinator, then `extra`.
#[cfg(all(feature = "coord-pg", feature = "blob-fs", feature = "meta-redb"))]
fn replicated(extra: &str) -> String {
    format!(
        "[blob]\ntype = \"fs\"\npath = \"/var/lib/x\"\n[metadata]\ntype = \"redb\"\npath = \"/var/lib/x.redb\"\n[coordination]\ntype = \"postgres\"\nhost = \"db\"\n{extra}\n"
    )
}

/// `[internal]` names this replica's internal endpoint as the owner of its leases, reads its
/// secrets from files or the environment, and prints them redacted.
#[cfg(all(feature = "coord-pg", feature = "blob-fs", feature = "meta-redb"))]
#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and files, which Miri's isolation refuses"
)]
fn the_internal_listener_names_the_lease_owner_and_reads_its_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let secret = secret_file(&dir, "internal", &"s".repeat(32), 0o400);
    let text = replicated(&format!(
        "[internal]\naddress = \"0.0.0.0:9465\"\nadvertise = \"10.0.0.5:9465\"\nsecret_file = {secret:?}\n"
    ));
    let rotating = "r".repeat(40);
    let config = parse(
        &text,
        vars(&[("CACHEDADDY_INTERNAL__ROTATING_SECRET", &rotating)]),
        &crate::registry::Registry::compiled_in(),
    )
    .unwrap_or_else(|problems| panic!("{problems:#?}"))
    .config;
    let internal = config.internal.as_ref().unwrap();
    assert_eq!(internal.secret.expose(), "s".repeat(32));
    assert_eq!(
        internal.rotating_secret.as_ref().unwrap().expose(),
        rotating
    );
    assert_eq!(internal.window, HumanDuration(Duration::from_secs(30)));
    assert_eq!(
        config
            .coordination
            .settings
            .get("owner")
            .and_then(|v| v.as_str()),
        Some("http://10.0.0.5:9465"),
        "the leases name the internal endpoint"
    );
    let rendered = render(&config).unwrap();
    assert!(!rendered.contains(&"s".repeat(32)), "{rendered}");
    assert!(!rendered.contains(&rotating), "{rendered}");
}

#[test]
#[cfg(all(feature = "coord-pg", feature = "blob-fs", feature = "meta-redb"))]
fn an_ipv6_replica_advertises_a_bracketed_address() {
    let secret = "s".repeat(32);
    for (advertise, owner) in [
        // A pod IP from the downward API, as it comes, of either family.
        ("2001:db8::5", "http://[2001:db8::5]:9465"),
        ("10.0.0.5", "http://10.0.0.5:9465"),
        ("[2001:db8::5]:9466", "http://[2001:db8::5]:9466"),
        (
            "cachedaddy-0.cachedaddy-internal:9465",
            "http://cachedaddy-0.cachedaddy-internal:9465",
        ),
    ] {
        let text = replicated(&format!(
            "[internal]\naddress = \"[::]:9465\"\nadvertise = {advertise:?}\nsecret = {secret:?}\n"
        ));
        let config = parse(&text, vars(&[]), &crate::registry::Registry::compiled_in())
            .unwrap_or_else(|problems| panic!("{advertise}: {problems:#?}"))
            .config;
        assert_eq!(
            config
                .coordination
                .settings
                .get("owner")
                .and_then(|v| v.as_str()),
            Some(owner),
            "{advertise}"
        );
    }
}

/// `[internal]` is refused without replicas, with an owner given twice, with a short secret, an
/// address no replica can dial, or another listener's address.
#[cfg(all(feature = "coord-pg", feature = "blob-fs", feature = "meta-redb"))]
#[test]
fn internal_listener_mistakes_are_named() {
    let secret = "s".repeat(32);
    let parse_problems = |text: &str| -> Vec<String> {
        match parse(text, vars(&[]), &crate::registry::Registry::compiled_in()) {
            Ok(_) => panic!("accepted: {text}"),
            Err(problems) => problems.iter().map(ToString::to_string).collect(),
        }
    };
    let single = format!(
        "[blob]\ntype = \"fs\"\npath = \"/var/lib/x\"\n[metadata]\ntype = \"redb\"\npath = \"/var/lib/x.redb\"\n[internal]\naddress = \"10.0.0.5:9465\"\nsecret = {secret:?}\n"
    );
    assert_eq!(
        parse_problems(&single),
        [
            "internal: streaming between replicas needs replicas: `[coordination] type = \"postgres\"`"
        ]
    );
    let twice = replicated(&format!(
        "owner = \"replica-1\"\n[internal]\naddress = \"10.0.0.5:9465\"\nsecret = {secret:?}\n"
    ));
    assert_eq!(
        parse_problems(&twice),
        [
            "coordination.owner: set by [internal]: the leases name this replica's internal endpoint; leave it out"
        ]
    );
    let bad =
        replicated("[internal]\naddress = \"0.0.0.0:9465\"\nsecret = \"short\"\nwindow = \"0s\"\n");
    let problems = parse_problems(&bad);
    for key in [
        "internal.advertise: missing",
        "internal.secret: too short",
        "internal.window:",
    ] {
        assert!(
            problems.iter().any(|p| p.starts_with(key)),
            "{key}: {problems:#?}"
        );
    }
    let clash = replicated(&format!(
        "[admin]\naddress = \"127.0.0.1:9464\"\n[internal]\naddress = \"127.0.0.1:9464\"\nsecret = {secret:?}\n"
    ));
    assert_eq!(
        parse_problems(&clash),
        ["internal.address: 127.0.0.1:9464 is another listener's"]
    );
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

mod key_exchange;
mod listeners;
