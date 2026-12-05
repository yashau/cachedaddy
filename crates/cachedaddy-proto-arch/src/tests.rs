use std::time::Duration;

use cachedaddy_api::{
    Bytes, Checksum, Class, Digest, Document, Error, Headers, Method, Plan, Protocol, Request,
};
use sha2::{Digest as _, Sha256};

use crate::db::tests::{SHA, gzip, tar};
use crate::{Arch, ArchConfig, Kind, database, kind, package_name};

const CONFIG: &str = r#"
    [[repository]]
    path = "/archlinux"
    upstream = ["https://geo.mirror.pkgbuild.com", "http://mirror.example.org/archlinux/"]

    [[repository]]
    path = "/alarm"
    upstream = "http://mirror.archlinuxarm.org"
    database_ttl = "30s"
    paths = ["/aarch64/**"]

    [[repository]]
    path = "/vendor"
    upstream = "https://packages.example.org/pacman/stable"
"#;

/// The protocol of every test, built once (Miri runs these too).
fn arch() -> &'static Arch {
    static ARCH: std::sync::LazyLock<Arch> =
        std::sync::LazyLock::new(|| Arch::new(toml::from_str::<ArchConfig>(CONFIG).unwrap()));
    &ARCH
}

fn request(method: Method, base: &str, path: &str) -> Request {
    Request {
        method,
        path: path.to_owned(),
        query: None,
        headers: Headers::new(),
        base_url: base.to_owned(),
        body: Bytes::new(),
    }
}

fn get(path: &str) -> Request {
    request(Method::Get, "http://cache.test", path)
}

fn plan(path: &str) -> Plan {
    arch()
        .classify(&get(path))
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn urls(plan: &Plan) -> Vec<&str> {
    plan.upstreams.iter().map(|u| u.url.as_str()).collect()
}

fn document(body: Vec<u8>) -> Document {
    Document {
        headers: Headers::new(),
        body: Bytes::from(body),
    }
}

const TWO_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(2),
};

const CORE: &str = "/archlinux/core/os/x86_64";
const ZERO: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const PACMAN: &str = "pacman-7.0.0.r6.gc685ae6-6-x86_64.pkg.tar.zst";

#[test]
fn databases_are_mutable_and_never_rewritten() {
    for name in ["core.db", "core.files"] {
        let database = plan(&format!("{CORE}/{name}"));
        assert_eq!(database.key.as_str(), format!("{CORE}/{name}"));
        assert_eq!(database.class, TWO_MINUTES, "{name}");
        assert!(
            !database.rewrite,
            "never rewritten: pacman checks its signature"
        );
        assert_eq!(database.expected_digest, None);
        assert_eq!(database.fresh_after, []);
        assert_eq!(database.group.as_deref(), Some("archlinux"));
    }
    let database = plan(&format!("{CORE}/core.db"));
    assert_eq!(
        urls(&database),
        [
            "https://geo.mirror.pkgbuild.com/core/os/x86_64/core.db",
            "http://mirror.example.org/archlinux/core/os/x86_64/core.db",
        ]
    );
    let arm = plan("/alarm/aarch64/core/core.db");
    assert_eq!(
        arm.class,
        Class::Mutable {
            ttl: Duration::from_secs(30)
        }
    );
    assert_eq!(
        urls(&arm),
        ["http://mirror.archlinuxarm.org/aarch64/core/core.db"]
    );
}

#[test]
fn a_database_signature_is_planned_from_the_database_it_signs() {
    for (name, signed) in [("core.db.sig", "core.db"), ("core.files.sig", "core.files")] {
        let path = format!("{CORE}/{name}");
        let signature = plan(&path);
        assert_eq!(signature.class, Class::Dependent);
        assert_eq!(signature.upstreams, []);
        assert_eq!(
            arch().dependency(&get(&path)).unwrap(),
            format!("{CORE}/{signed}")
        );
        let resolve = |body: &'static str| {
            arch()
                .resolve(&get(&path), document(body.as_bytes().to_vec()))
                .unwrap()
        };
        let one = resolve("database one");
        let two = resolve("database two");
        assert_eq!(one.class, TWO_MINUTES);
        assert_ne!(one.key, two.key, "one signature per database");
        assert_eq!(one.key, resolve("database one").key);
        // Planned from the database's digest alone, as the core asks: the same plan.
        assert!(arch().resolves_by_digest(&get(&path)));
        let digest = Digest::from_bytes(Sha256::digest(b"database one").into());
        assert_eq!(arch().resolve_digest(&get(&path), &digest).unwrap(), one);
        assert!(one.key.as_str().ends_with(&format!("@sha256:{digest}")));
        assert!(
            one.key
                .as_str()
                .starts_with(&format!("{CORE}/{name}@sha256:")),
            "{}",
            one.key.as_str()
        );
        assert_eq!(
            urls(&one)[0],
            format!("https://geo.mirror.pkgbuild.com/core/os/x86_64/{name}")
        );
    }
    // Nothing else depends on a document.
    for other in ["core.db", PACMAN, &format!("{PACMAN}.sig")] {
        let path = format!("{CORE}/{other}");
        assert!(
            matches!(arch().dependency(&get(&path)), Err(Error::NotFound)),
            "{other}"
        );
    }
}

#[test]
fn packages_and_their_signatures_are_immutable_and_grouped_by_name() {
    let package = plan(&format!("{CORE}/{PACMAN}"));
    assert_eq!(package.class, Class::Immutable);
    assert_eq!(package.expected_digest, None);
    assert_eq!(package.group.as_deref(), Some("archlinux/pacman"));
    let signature = plan(&format!("{CORE}/{PACMAN}.sig"));
    assert_eq!(signature.class, Class::Immutable);
    assert_eq!(signature.group.as_deref(), Some("archlinux/pacman"));
    assert_eq!(
        urls(&signature)[0],
        format!("https://geo.mirror.pkgbuild.com/core/os/x86_64/{PACMAN}.sig")
    );
    // An epoch's colon and a `+` arrive encoded or not: one object, sent encoded.
    let epoch = plan(&format!("{CORE}/libc%2B%2B-1:19.1.7-1-x86_64.pkg.tar.zst"));
    assert_eq!(
        epoch.key,
        plan(&format!("{CORE}/libc++-1:19.1.7-1-x86_64.pkg.tar.zst")).key
    );
    assert_eq!(epoch.group.as_deref(), Some("archlinux/libc++"));
    assert_eq!(
        package_name("python-pip-25.1.1-1-any.pkg.tar.zst").as_deref(),
        Some("python-pip")
    );
    assert_eq!(
        package_name("lib32-glibc-2.41+r48+g5cb575ca9a3d-1-x86_64.pkg.tar.xz").as_deref(),
        Some("lib32-glibc")
    );
    assert_eq!(
        package_name("zstd-1.5.7-2-x86_64.pkg.tar").as_deref(),
        Some("zstd")
    );
    for file in [
        "pacman-7.0.0-x86_64.pkg.tar.zst",
        "-7.0.0-1-x86_64.pkg.tar.zst",
        "pacman-7.0.0-1-x86_64.pkg.tarball",
        "pacman-7.0.0-1-x86_64.tar.zst",
    ] {
        assert_eq!(package_name(file), None, "{file}");
    }
}

#[test]
fn a_package_is_verified_against_the_database_beside_it() {
    let path = format!("{CORE}/{PACMAN}");
    let package = plan(&path);
    let documents = arch().checksum_documents(&get(&path), &package);
    let candidates: Vec<&str> = documents.iter().map(|d| d.path.as_str()).collect();
    assert_eq!(
        candidates,
        [
            format!("{CORE}/x86_64.db"),
            format!("{CORE}/os.db"),
            format!("{CORE}/core.db"),
            format!("{CORE}/archlinux.db"),
        ],
        "each directory names a candidate, nearest first"
    );
    assert!(
        documents.iter().all(|d| !d.fetch),
        "only a database the cache holds is read"
    );
    let database = gzip(&tar(&[
        ("acl", "2.3.2-1", "acl-2.3.2-1-x86_64.pkg.tar.zst", ZERO),
        ("pacman", "7.0.0.r6.gc685ae6-6", PACMAN, SHA),
    ]));
    let named = arch().document_checksums(&get(&path), &documents[2], document(database.clone()));
    assert_eq!(named, [Checksum::from_hex(SHA).unwrap()]);
    // A package the database does not list is not verified by it.
    let other = format!("{CORE}/pacman-7.0.0.r6.gc685ae6-7-x86_64.pkg.tar.zst");
    assert_eq!(
        arch().document_checksums(&get(&other), &documents[2], document(database)),
        []
    );
    // Arch Linux ARM's layout: the repository is the package's own directory.
    let arm = "/alarm/aarch64/core/pacman-7.0.0.r6.gc685ae6-6-aarch64.pkg.tar.xz";
    let documents = arch().checksum_documents(&get(arm), &plan(arm));
    assert_eq!(documents[0].path, "/alarm/aarch64/core/core.db");
    // Nothing to check a database or a signature against.
    for other in ["core.db", "core.db.sig", &format!("{PACMAN}.sig")] {
        let path = format!("{CORE}/{other}");
        assert_eq!(
            arch().checksum_documents(&get(&path), &plan(&path)),
            [],
            "{other}"
        );
    }
}

#[test]
fn kinds_by_name() {
    let segments = |path: &str| -> Vec<String> { path.split('/').map(str::to_owned).collect() };
    assert_eq!(kind(&segments("x86_64/core.db")), Kind::Database);
    assert_eq!(kind(&segments("extra.files")), Kind::Database);
    assert_eq!(kind(&segments("core.db.tar.gz")), Kind::Database);
    assert_eq!(kind(&segments("core.files.tar.zst")), Kind::Database);
    assert_eq!(kind(&segments("extra.db.sig")), Kind::Signature);
    assert_eq!(kind(&segments("extra.db.tar.gz.sig")), Kind::Signature);
    assert_eq!(kind(&segments(PACMAN)), Kind::Package("pacman".to_owned()));
    assert_eq!(
        kind(&segments(&format!("{PACMAN}.sig"))),
        Kind::PackageSignature("pacman".to_owned())
    );
    for other in [
        ".db",
        "core.dbx",
        "core.db.tarx",
        "lastupdate",
        "x.sig",
        "core.db.old",
    ] {
        assert_eq!(kind(&segments(other)), Kind::Other, "{other}");
    }
    assert!(database("core.db.tar"));
    assert!(!database("core.db.tarball"));
}

#[test]
fn paths_outside_a_repository_or_its_allowlist_are_404() {
    for path in [
        "/",
        "/archlinux",
        "/archlinux/",
        "/elsewhere/core/os/x86_64/core.db",
        "/archlinux/iso/latest/archlinux-x86_64.iso",
        "/archlinux/lastupdate",
        "/archlinux/core/os/x86_64/",
        "/archlinux/core/os/x86_64/core.db.tar.gz",
        "/alarm/armv7h/core/core.db",
    ] {
        assert!(
            matches!(arch().classify(&get(path)), Err(Error::NotFound)),
            "{path}"
        );
    }
    assert!(matches!(
        arch().classify(&get("/archlinux/core/%2e%2e/x.pkg.tar.zst")),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn only_get_and_head_are_served() {
    let path = format!("{CORE}/core.db");
    assert!(
        arch()
            .classify(&request(Method::Head, "http://cache.test", &path))
            .is_ok()
    );
    for method in [Method::Post, Method::Put] {
        assert!(matches!(
            arch().classify(&request(method, "http://cache.test", &path)),
            Err(Error::Unsupported(_))
        ));
    }
}

#[test]
fn a_proxy_request_is_matched_by_the_upstreams_own_path() {
    let proxied = arch()
        .classify(&request(
            Method::Get,
            "http://geo.mirror.pkgbuild.com",
            "/core/os/x86_64/core.db",
        ))
        .unwrap();
    assert_eq!(proxied.key.as_str(), format!("{CORE}/core.db"));
    let proxied = arch()
        .dependency(&request(
            Method::Get,
            "http://packages.example.org",
            "/pacman/stable/x86_64/vendor.db.sig",
        ))
        .unwrap();
    assert_eq!(proxied, "/pacman/stable/x86_64/vendor.db");
    assert!(matches!(
        arch().classify(&request(
            Method::Get,
            "http://mirror.archlinuxarm.org",
            "/armv7h/core/core.db",
        )),
        Err(Error::NotFound)
    ));
}

#[test]
fn the_negative_ttl_is_the_configured_one() {
    assert_eq!(arch().negative_ttl(), Duration::from_mins(1));
}
