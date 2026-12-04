//! `[acme]`, `[[certificate]]` and `[[dns]]`: how they name each other, and their mistakes.

use std::time::Duration;

use cachedaddy_api::HumanDuration;

use super::{MINIMAL, loaded, problems};
use crate::config::render;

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
