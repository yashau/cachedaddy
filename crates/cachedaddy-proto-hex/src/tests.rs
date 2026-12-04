//! `classify`, the checksums of tarballs and builds, and the minimum release age.

use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Algorithm, Bytes, CacheKey, Checksum, ChecksumDocument, Class, ClientBase, Digest,
    Document, Error, Headers, Method, Plan, Protocol as _, Released, Request, Source,
};
use sha2::{Digest as _, Sha256};

use crate::registry::encode;
use crate::{Hex, HexConfig};

const BASE: &str = "https://cache.example.org/hex";

fn hex(text: &str) -> Hex {
    Hex::new(toml::from_str::<HexConfig>(text).unwrap())
}

fn request(method: Method, target: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut headers = Headers::new();
    // Fields Hex sends; none may shape what is fetched for everyone.
    headers.append("user-agent", "hex/2.7.0 (elixir/1.19.0) (otp/28)");
    headers.append("authorization", "Basic Y2k6Y2xpZW50LXRva2Vu");
    headers.append("if-none-match", "\"aa\"");
    Request {
        method,
        path: path.to_owned(),
        query,
        headers,
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn get(hex: &Hex, target: &str) -> Result<Plan, Error> {
    hex.classify(&request(Method::Get, target))
}

fn url(plan: &Plan) -> &str {
    assert_eq!(plan.upstreams.len(), 1);
    assert_eq!(plan.upstreams[0].method, Method::Get);
    assert!(plan.upstreams[0].headers.iter().next().is_none());
    &plan.upstreams[0].url
}

const MINUTE: Class = Class::Mutable {
    ttl: Duration::from_mins(1),
};
const FIVE: Class = Class::Mutable {
    ttl: Duration::from_mins(5),
};

#[test]
#[expect(clippy::too_many_lines, reason = "one table of every kind of path")]
fn classifies_the_registry_tarballs_docs_and_installs() {
    let hex = hex("");
    for (target, class, key, upstream, group) in [
        ("/names", FIVE, "/names", "https://repo.hex.pm/names", None),
        (
            "/versions?x=1",
            FIVE,
            "/versions",
            "https://repo.hex.pm/versions",
            None,
        ),
        (
            "/packages/phoenix",
            MINUTE,
            "/packages/phoenix",
            "https://repo.hex.pm/packages/phoenix",
            Some("phoenix"),
        ),
        (
            "/keys/signing",
            FIVE,
            "/keys/signing",
            "https://repo.hex.pm/keys/signing",
            None,
        ),
        (
            "/keys/intermediate",
            FIVE,
            "/keys/intermediate",
            "https://repo.hex.pm/keys/intermediate",
            None,
        ),
        (
            "/public_key",
            FIVE,
            "/public_key",
            "https://repo.hex.pm/public_key",
            None,
        ),
        (
            "/tarballs/jason-1.4.4.tar",
            Class::Dependent,
            "/tarballs/jason-1.4.4.tar",
            "https://repo.hex.pm/tarballs/jason-1.4.4.tar",
            Some("jason"),
        ),
        (
            "/tarballs/demo-1.0.0+build.1.tar",
            Class::Dependent,
            "/tarballs/demo-1.0.0+build.1.tar",
            "https://repo.hex.pm/tarballs/demo-1.0.0%2Bbuild.1.tar",
            Some("demo"),
        ),
        (
            "/tarballs/demo-1.0.0%2Bbuild.1.tar",
            Class::Dependent,
            "/tarballs/demo-1.0.0+build.1.tar",
            "https://repo.hex.pm/tarballs/demo-1.0.0%2Bbuild.1.tar",
            Some("demo"),
        ),
        (
            "/docs/jason-1.4.4.tar.gz",
            FIVE,
            "/docs/jason-1.4.4.tar.gz",
            "https://repo.hex.pm/docs/jason-1.4.4.tar.gz",
            Some("jason"),
        ),
        (
            "/installs/hex.csv",
            FIVE,
            "/installs/hex.csv",
            "https://builds.hex.pm/installs/hex.csv",
            None,
        ),
        (
            "/installs/1.18.0/hex-2.7.0-otp-27.ez",
            Class::Immutable,
            "/installs/1.18.0/hex-2.7.0-otp-27.ez",
            "https://builds.hex.pm/installs/1.18.0/hex-2.7.0-otp-27.ez",
            None,
        ),
        (
            "/installs/1.0.0/hex.ez",
            FIVE,
            "/installs/1.0.0/hex.ez",
            "https://builds.hex.pm/installs/1.0.0/hex.ez",
            None,
        ),
    ] {
        let plan = get(&hex, target).unwrap();
        assert_eq!(plan.class, class, "{target}");
        assert_eq!(plan.key.as_str(), key, "{target}");
        if class == Class::Dependent {
            // A tarball is fetched by the plan its package's registry file resolves it to.
            let (name, version) = key
                .strip_prefix("/tarballs/")
                .and_then(|file| file.strip_suffix(".tar"))
                .and_then(|release| release.split_once('-'))
                .unwrap();
            let registry = encode::package(name, &[encode::release(version, None, None)]);
            let resolved = hex
                .resolve(&request(Method::Get, target), document(registry))
                .unwrap();
            assert_eq!(url(&resolved), upstream, "{target}");
        } else {
            assert_eq!(url(&plan), upstream, "{target}");
        }
        assert_eq!(plan.group.as_deref(), group, "{target}");
        assert!(!plan.rewrite, "{target}: signed files are never rewritten");
        assert_eq!(plan.expected_digest, None);
        assert_eq!(plan.fresh_after, Vec::<CacheKey>::new());
        assert_eq!(
            hex.classify(&request(Method::Head, target)).unwrap(),
            plan,
            "{target}"
        );
    }
}

/// A fuzz finding (`proto_hex`): a tarball's plan, classified [`Class::Dependent`], named the
/// tarball's upstream, which a dependent plan must not (the API's `Plan::upstreams`): the core
/// fetches a tarball by the plan `resolve` makes from its package's registry file.
#[test]
fn a_tarball_is_planned_from_its_registry_file_alone() {
    let hex = hex("");
    let plan = get(&hex, "/tarballs/demo-1.0.0.tar").unwrap();
    assert_eq!(plan.class, Class::Dependent);
    assert_eq!(plan.upstreams, Vec::new());
}

#[test]
fn configured_upstreams_and_ttls() {
    let hex = hex(
        "upstream = 'https://hex.example.org/repo/'\nbuilds_upstream = 'https://builds.example.org/'\npackage_ttl = '10s'\nindex_ttl = '1h'",
    );
    let plan = get(&hex, "/packages/demo").unwrap();
    assert_eq!(url(&plan), "https://hex.example.org/repo/packages/demo");
    assert_eq!(
        plan.class,
        Class::Mutable {
            ttl: Duration::from_secs(10)
        }
    );
    let plan = get(&hex, "/names").unwrap();
    assert_eq!(
        plan.class,
        Class::Mutable {
            ttl: Duration::from_hours(1)
        }
    );
    let plan = get(&hex, "/installs/rebar.csv").unwrap();
    assert_eq!(url(&plan), "https://builds.example.org/installs/rebar.csv");
}

#[test]
fn writes_are_refused_and_other_paths_are_not_found() {
    let hex = hex("");
    for method in [Method::Post, Method::Put] {
        assert!(matches!(
            hex.classify(&request(method, "/packages/demo")),
            Err(Error::Unsupported(_))
        ));
    }
    for target in [
        "/repos/acme/packages/secret",
        "/repos/acme/tarballs/secret-1.0.0.tar",
        "/registry.ets.gz",
        "/api/packages/jason",
        "/tarballs/Jason-1.0.0.tar.gz",
    ] {
        assert!(
            matches!(get(&hex, target), Err(Error::NotFound)),
            "{target}"
        );
    }
}

fn sha256(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

fn document(body: Vec<u8>) -> Document {
    Document {
        headers: Headers::new(),
        body: Bytes::from(body),
    }
}

#[test]
fn a_tarball_is_kept_and_verified_under_its_outer_checksum() {
    let hex = hex("");
    let tarball = request(Method::Get, "/tarballs/demo-1.0.0%2Bb.tar");
    // Planned from the package's registry file, which is a plan of its own: the core fetches it
    // as a client would.
    assert_eq!(hex.dependency(&tarball).unwrap(), "/packages/demo");
    assert_eq!(get(&hex, "/packages/demo").unwrap().class, MINUTE);
    let outer = sha256(b"the tarball");
    let registry = |sum: &[u8]| {
        encode::package(
            "demo",
            &[
                encode::release("0.9.0", Some(&sha256(b"another")), Some(1)),
                encode::release("1.0.0+b", Some(sum), Some(2)),
                encode::release("1.0.0-rc.0", Some(&sha256(b"rc")), Some(3)),
            ],
        )
    };
    let plan = hex.resolve(&tarball, document(registry(&outer))).unwrap();
    let digest = Digest::from_bytes(outer.clone().try_into().unwrap());
    assert_eq!(plan.class, Class::Immutable);
    assert_eq!(plan.expected_digest, Some(digest));
    assert_eq!(
        plan.key.as_str(),
        format!("/tarballs/demo-1.0.0+b.tar@sha256:{digest}")
    );
    assert_eq!(
        url(&plan),
        "https://repo.hex.pm/tarballs/demo-1.0.0%2Bb.tar"
    );
    assert_eq!(plan.group.as_deref(), Some("demo"));
    // A release replaced upstream names another checksum: another entry.
    let replaced = hex
        .resolve(&tarball, document(registry(&sha256(b"replaced"))))
        .unwrap();
    assert_ne!(replaced.key, plan.key);
    assert_ne!(replaced.expected_digest, plan.expected_digest);
    // A release without an outer checksum is kept unverified under its own name.
    let unsummed = encode::package("demo", &[encode::release("1.0.0+b", None, Some(2))]);
    let unverified = hex.resolve(&tarball, document(unsummed)).unwrap();
    assert_eq!(unverified.key.as_str(), "/tarballs/demo-1.0.0+b.tar");
    assert_eq!(unverified.expected_digest, None);
    // A version the file does not name is not found; another package's file and a file that
    // cannot be read are bad gateways.
    let other = request(Method::Get, "/tarballs/demo-2.0.0.tar");
    assert!(matches!(
        hex.resolve(&other, document(registry(&outer))),
        Err(Error::NotFound)
    ));
    let elsewhere = encode::package(
        "other",
        &[encode::release("1.0.0+b", Some(&sha256(b"x")), None)],
    );
    for body in [elsewhere, b"<html>".to_vec()] {
        assert!(matches!(
            hex.resolve(&tarball, document(body)),
            Err(Error::Invalid(_))
        ));
    }
    // A tarball's digest is in its plan; nothing else is planned from another document or
    // verified by one, but for builds.
    assert_eq!(
        hex.checksum_documents(&tarball, &plan),
        Vec::<ChecksumDocument>::new()
    );
    for target in [
        "/packages/demo",
        "/docs/demo-1.0.0.tar.gz",
        "/installs/hex.csv",
    ] {
        let request = request(Method::Get, target);
        let plan = hex.classify(&request).unwrap();
        assert!(matches!(hex.dependency(&request), Err(Error::NotFound)));
        assert_eq!(
            hex.checksum_documents(&request, &plan),
            Vec::<ChecksumDocument>::new(),
            "{target}"
        );
    }
}

#[test]
fn a_build_is_verified_against_its_list() {
    let hex = hex("");
    let build = request(Method::Get, "/installs/1.18.0/hex-2.7.0-otp-27.ez");
    let plan = hex.classify(&build).unwrap();
    let documents = hex.checksum_documents(&build, &plan);
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0].path, "/installs/hex.csv");
    assert!(documents[0].fetch);
    let list = format!("2.7.0,{},1.18.0,27\n", "ab".repeat(64));
    assert_eq!(
        hex.document_checksums(&build, &documents[0], document(list.into_bytes())),
        [Checksum {
            algorithm: Algorithm::Sha512,
            value: vec![0xab; 64]
        }]
    );
    let rebar = request(Method::Get, "/installs/1.18.4/rebar3-3.28.0-otp-28");
    let plan = hex.classify(&rebar).unwrap();
    assert_eq!(
        hex.checksum_documents(&rebar, &plan)[0].path,
        "/installs/rebar.csv"
    );
}

#[test]
fn a_tarball_is_dated_by_its_release() {
    let hex = hex("");
    let tarball = request(Method::Get, "/tarballs/demo-1.0.0%2Bb.tar");
    let plan = hex.classify(&tarball).unwrap();
    let Some(Aged::Artefact(artefact)) = hex.aged(&tarball, &plan) else {
        panic!("a tarball is an artefact");
    };
    assert_eq!(artefact.package, "demo");
    assert_eq!(artefact.version, "1.0.0+b");
    assert_eq!(artefact.released, None, "dated by the registry file");
    assert_eq!(artefact.listing, Source::path("/packages/demo"));
    assert_eq!(
        hex.artefact_version(&tarball, &plan),
        Some(("demo".to_owned(), "1.0.0+b".to_owned()))
    );
    // Registry files are signed: never a listing to filter.
    for target in ["/packages/demo", "/versions", "/docs/demo-1.0.0.tar.gz"] {
        let request = request(Method::Get, target);
        let plan = hex.classify(&request).unwrap();
        assert_eq!(hex.aged(&request, &plan), None, "{target}");
    }
    let package = encode::package(
        "demo",
        &[
            encode::release("1.0.0+b", Some(&[1; 32]), Some(1_700_000_000)),
            encode::release("0.1.0", Some(&[2; 32]), None),
        ],
    );
    let releases = hex
        .release_times(&tarball, &document(package), &[], SystemTime::UNIX_EPOCH)
        .unwrap();
    assert_eq!(releases.more, Vec::<Source>::new());
    assert_eq!(
        releases.versions,
        [
            (
                "1.0.0+b".to_owned(),
                Released::At(SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 5))
            ),
            ("0.1.0".to_owned(), Released::Unknown),
        ]
    );
    assert!(matches!(
        hex.release_times(
            &tarball,
            &document(b"junk".to_vec()),
            &[],
            SystemTime::UNIX_EPOCH
        ),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn keeps_the_freshness_field_and_describes_each_client() {
    let hex = hex("");
    assert_eq!(hex.stored_fields(), ["x-hex-freshness"]);
    assert_eq!(hex.negative_ttl(), Duration::from_mins(1));
    let description = hex.describe(&ClientBase::new("https", "cache.example.org", "/hex"));
    assert_eq!(description.reference, "ecosystems/hex");
    let settings: Vec<&str> = description
        .clients
        .iter()
        .map(|setting| setting.setting.as_str())
        .collect();
    assert_eq!(
        settings,
        [
            "export HEX_MIRROR=https://cache.example.org/hex",
            "mix hex.config mirror_url https://cache.example.org/hex",
            "export HEX_CDN=https://cache.example.org/hex",
            "{rebar_packages_cdn, \"https://cache.example.org/hex\"}.",
            "export HEX_BUILDS_URL=https://cache.example.org/hex",
        ]
    );
    assert_eq!(
        description.credentials[0].setting,
        "machine cache.example.org login ci password $TOKEN"
    );
    for path in &description.paths {
        let concrete = path
            .path
            .replace("{name}", "jason")
            .replace("{list}", "signing")
            .replace("/tarballs/{file}", "/tarballs/jason-1.4.4.tar")
            .replace("/docs/{file}", "/docs/jason-1.4.4.tar.gz")
            .replace("{file}", "hex.csv");
        assert!(get(&hex, &concrete).is_ok(), "{concrete}");
    }
}
