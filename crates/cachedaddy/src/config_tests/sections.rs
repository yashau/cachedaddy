//! The core's own sections: every key parsed, defaults filled in, and each section's settings
//! (stats, coordination, eviction, limits, fetch, listeners) checked.

use std::time::Duration;

use cachedaddy_api::{ByteSize, HumanDuration};
use cachedaddy_core::settings::{ForwardedHeaders, SpaceMark};

use super::{FULL, MINIMAL, loaded, problems};
use crate::config::{Eviction, LogFormat};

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
            free_space_min: SpaceMark::Percent(2),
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
            "eviction.max_size: unknown field `max_size`, expected one of `interval`, `low_water`, `orphan_grace`, `orphan_grace_min`, `free_space_low`, `free_space_min`, `capacity`"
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
    // The floor: 1GiB, at most half the mark, which never falls below it.
    assert_eq!(defaults.free_space_min, SpaceMark::Bytes(ByteSize(1 << 30)));
    assert_eq!(defaults.floor_and_mark(100 << 30), (1 << 30, 10 << 30));
    assert_eq!(defaults.floor_and_mark(10 << 30), (512 << 20, 1 << 30));
    let off = loaded(&eviction("free_space_low = \"0%\""), &[])
        .config
        .eviction;
    assert_eq!(off.floor_and_mark(100 << 30), (1 << 30, 1 << 30));
    assert_eq!(
        problems(&eviction("free_space_min = \"60%\""), &[]),
        ["eviction.free_space_min: must be a percentage from 0 to 50, or a size"]
    );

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

/// `timeout` and `ca_file` in a `[[dns]]` or `[[auth]]` table are the plugin's: only an
/// exporter's are the core's. Each reaches the plugin's settings, and `check-config` prints it
/// once, with none of an exporter's keys.
#[test]
fn a_dns_or_auth_tables_timeout_and_ca_file_are_the_plugins() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [[dns]]
        name = "primary"
        type = "dummy"
        timeout = "7s"
        ca_file = "/etc/cachedaddy/dns-ca.pem"

        [[auth]]
        name = "tokens"
        type = "dummy"
        timeout = "9s"
        ca_file = "/etc/cachedaddy/auth-ca.pem"
        "#
    );
    let config = loaded(&text, &[]).config;
    let printed = [
        (
            toml::to_string(&config.dns[0]).unwrap(),
            &config.dns[0].settings,
            "7s",
            "dns",
        ),
        (
            toml::to_string(&config.auth[0]).unwrap(),
            &config.auth[0].settings,
            "9s",
            "auth",
        ),
    ];
    for (printed, settings, timeout, kind) in printed {
        assert_eq!(
            settings.get("timeout").and_then(|v| v.as_str()),
            Some(timeout),
            "{settings:?}"
        );
        let ca_file = format!("/etc/cachedaddy/{kind}-ca.pem");
        assert_eq!(
            settings.get("ca_file").and_then(|v| v.as_str()),
            Some(ca_file.as_str()),
            "{settings:?}"
        );
        for key in ["timeout", "ca_file"] {
            let lines = printed
                .lines()
                .filter(|line| line.starts_with(&format!("{key} =")))
                .count();
            assert_eq!(lines, 1, "{key} printed once: {printed}");
        }
        for key in ["queue_size", "batch_size", "batch_interval", "access"] {
            assert!(
                !printed
                    .lines()
                    .any(|line| line.starts_with(&format!("{key} ="))),
                "no exporter key {key}: {printed}"
            );
        }
    }
}
