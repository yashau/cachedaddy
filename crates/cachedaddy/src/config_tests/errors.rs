//! How problems are reported: syntax errors, missing sections, keys named inside plugin
//! settings, clashing names, hosts and sockets, address prefixes, override variables and the
//! file.

use super::{MINIMAL, problems, vars};
use crate::config::{LoadError, Problem, load};
use crate::dummy;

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
fn a_redirect_to_https_goes_from_a_plain_listener_to_a_tls_one() {
    let plain_only = problems(
        &format!(
            "{MINIMAL}\n{}",
            r#"
            [[listener]]
            name = "http"
            address = "0.0.0.0:80"
            redirect_to_https = true
            https_port = 0
            "#
        ),
        &[],
    );
    assert_eq!(
        plain_only,
        [
            "listener.http.redirect_to_https: no listener has `tls` to redirect to",
            "listener.http.https_port: must be from 1 to 65535",
        ],
        "{plain_only:#?}"
    );
    let found = problems(
        &format!(
            "{MINIMAL}\n{}",
            r#"
            [[listener]]
            name = "https"
            address = "0.0.0.0:443"
            tls = { cert = "/etc/cachedaddy/cert.pem", key = "/etc/cachedaddy/key.pem" }
            redirect_to_https = true
            [[listener]]
            name = "http"
            address = "0.0.0.0:80"
            https_port = 8443
            "#
        ),
        &[],
    );
    assert_eq!(
        found,
        [
            "listener.https.redirect_to_https: a TLS listener has nothing to redirect: set it on \
             a plain-HTTP listener",
            "listener.http.https_port: is only read with redirect_to_https = true",
        ],
        "{found:#?}"
    );
}
