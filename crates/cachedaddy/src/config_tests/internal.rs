//! `[internal]`: the lease owner it names, its secrets, IPv6 replicas, and its mistakes.

use std::time::Duration;

use cachedaddy_api::HumanDuration;

use super::{secret_file, vars};
use crate::config::{parse, render};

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
