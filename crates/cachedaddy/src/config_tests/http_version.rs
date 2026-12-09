//! `tls.http_version` on listeners and `http_version` on caches, and the caches of one host
//! agreeing on it.

use cachedaddy_core::settings::HttpVersion;

use super::{MINIMAL, loaded, problems};

/// Two TLS listeners, one on HTTP/2 and one on the default, HTTP/1.1, and a plain one.
const LISTENERS: &str = r#"
[[listener]]
name = "h2"
address = "[::]:443"
tls = { cert = "/etc/cert.pem", key = "/etc/key.pem", http_version = "http2" }

[[listener]]
name = "h1"
address = "[::]:8443"
tls = { cert = "/etc/cert.pem", key = "/etc/key.pem" }

[[listener]]
name = "plain"
address = "[::]:80"
"#;

fn with(caches: &str) -> String {
    format!("{MINIMAL}\n{LISTENERS}\n{caches}")
}

#[test]
fn http_versions_are_read_with_their_defaults() {
    let config = loaded(
        &with(
            r#"
            [[cache]]
            name = "one"
            type = "dummy"
            hosts = ["one.example.org"]
            http_version = "http1"

            [[cache]]
            name = "two"
            type = "dummy"
            hosts = ["two.example.org"]
            "#,
        ),
        &[],
    )
    .config;
    let listener = |i: usize| config.listener[i].tls.as_ref().unwrap().http_version;
    assert_eq!(listener(0), HttpVersion::Http2);
    assert_eq!(
        listener(1),
        HttpVersion::Http1,
        "listeners default to http1"
    );
    assert_eq!(
        config.cache[0].common.http_version,
        Some(HttpVersion::Http1)
    );
    assert_eq!(config.cache[1].common.http_version, None);
    // check-config prints a cache's only when set.
    let printed = crate::config::render(&config).unwrap();
    assert!(printed.contains("http_version = \"http1\""), "{printed}");
    assert!(printed.contains("http_version = \"http2\""), "{printed}");
}

#[test]
fn an_http_version_must_be_http1_or_http2() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [[listener]]
        address = "[::]:443"
        tls = { cert = "/etc/cert.pem", key = "/etc/key.pem", http_version = "h2" }

        [[cache]]
        name = "one"
        type = "dummy"
        hosts = ["one.example.org"]
        http_version = "http3"
        "#
    );
    let found = problems(&text, &[]);
    assert!(
        found
            .iter()
            .any(|p| p.contains("tls.http_version") && p.contains("unknown variant `h2`")),
        "{found:#?}"
    );
    assert!(
        found
            .iter()
            .any(|p| p.contains("http_version") && p.contains("http3")),
        "{found:#?}"
    );
}

#[test]
fn caches_on_one_host_with_different_http_versions_are_refused() {
    // On h2 (http2), "one" asks for http1 and "two" takes the listener's http2.
    let found = problems(
        &with(
            r#"
            [[cache]]
            name = "one"
            type = "dummy"
            hosts = ["shared.example.org"]
            path_prefix = "/one"
            listeners = ["h2"]
            http_version = "http1"

            [[cache]]
            name = "two"
            type = "dummy"
            hosts = ["other.example.org", "shared.example.org"]
            path_prefix = "/two"
            listeners = ["h2"]
            "#,
        ),
        &[],
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(
        found[0].starts_with("cache.two.http_version")
            && found[0].contains("shared.example.org")
            && found[0].contains("\"h2\"")
            && found[0].contains("http2 here and http1 for cache \"one\""),
        "{found:#?}"
    );
}

#[test]
fn caches_on_one_host_may_differ_where_the_versions_come_out_the_same() {
    loaded(
        &with(
            r#"
            # On h1 (http1, the default), "one" asks for what the listener offers anyway.
            [[cache]]
            name = "one"
            type = "dummy"
            hosts = ["shared.example.org"]
            path_prefix = "/one"
            listeners = ["h1", "plain"]
            http_version = "http1"

            # Plain HTTP has no ALPN: nothing to agree on.
            [[cache]]
            name = "two"
            type = "dummy"
            hosts = ["shared.example.org"]
            path_prefix = "/two"
            listeners = ["h1", "plain"]

            # The same host on a listener no other cache of it is on.
            [[cache]]
            name = "three"
            type = "dummy"
            hosts = ["shared.example.org"]
            path_prefix = "/three"
            listeners = ["h2"]
            http_version = "http1"
            "#,
        ),
        &[],
    );
}

#[test]
fn a_protocol_s_http_version_applies_unless_the_cache_sets_its_own() {
    let config = loaded(
        &with(
            r#"
            # A protocol that prefers HTTP/2, and sets nothing.
            [[cache]]
            name = "one"
            type = "dummy-h2"
            hosts = ["one.example.org"]

            # The same, the cache choosing HTTP/1.1.
            [[cache]]
            name = "two"
            type = "dummy-h2"
            hosts = ["two.example.org"]
            http_version = "http1"

            # A protocol that prefers nothing: the listener's.
            [[cache]]
            name = "three"
            type = "dummy"
            hosts = ["three.example.org"]
            "#,
        ),
        &[],
    )
    .config;
    let versions: Vec<_> = config.cache.iter().map(|c| c.common.http_version).collect();
    assert_eq!(
        versions,
        [Some(HttpVersion::Http2), Some(HttpVersion::Http1), None]
    );
    // On a listener on HTTP/1.1, the protocol's counts as the cache's when caches share a host.
    let found = problems(
        &with(
            r#"
            [[cache]]
            name = "one"
            type = "dummy-h2"
            hosts = ["shared.example.org"]
            path_prefix = "/one"
            listeners = ["h1"]

            [[cache]]
            name = "two"
            type = "dummy"
            hosts = ["shared.example.org"]
            path_prefix = "/two"
            listeners = ["h1"]
            "#,
        ),
        &[],
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(
        found[0].contains("http1 here and http2 for cache \"one\""),
        "{found:#?}"
    );
}
