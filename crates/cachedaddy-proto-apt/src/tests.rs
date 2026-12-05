use std::time::Duration;

use cachedaddy_api::{Bytes, CacheKey, Class, Error, Headers, Method, Plan, Protocol, Request};

use crate::{Apt, AptConfig};

const CONFIG: &str = r#"
    [[repository]]
    path = "/ubuntu"
    upstream = ["http://archive.ubuntu.com/ubuntu", "http://mirror.example.org/ubuntu/"]

    [[repository]]
    path = "/ubuntu-security"
    upstream = "http://security.ubuntu.com/ubuntu"
    release_ttl = "30s"

    [[repository]]
    path = "/docker/ubuntu"
    upstream = "https://download.docker.com/linux/ubuntu"

    [[repository]]
    path = "/flat"
    upstream = "http://flat.example.org/repo"
    paths = ["/**"]

    [[repository]]
    path = "/nokeys"
    upstream = "http://nokeys.example.org/repo"
    extra_files = []

    [[repository]]
    path = "/keys"
    upstream = "https://keys.example.org/repo"
    paths = ["/dists/noble/**"]
    extra_files = ["/**"]
"#;

/// The protocol of every test, built once: parsing the configuration for each request was most
/// of these tests' time under Miri.
fn apt() -> &'static Apt {
    static APT: std::sync::LazyLock<Apt> =
        std::sync::LazyLock::new(|| Apt::new(toml::from_str::<AptConfig>(CONFIG).unwrap()));
    &APT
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

fn plan(path: &str) -> Plan {
    apt()
        .classify(&request(Method::Get, "http://cache.test", path))
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn refused(path: &str) -> Error {
    apt()
        .classify(&request(Method::Get, "http://cache.test", path))
        .expect_err(path)
}

fn urls(plan: &Plan) -> Vec<&str> {
    plan.upstreams.iter().map(|u| u.url.as_str()).collect()
}

fn keys(plan: &Plan) -> Vec<&str> {
    plan.fresh_after.iter().map(CacheKey::as_str).collect()
}

const TWO_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(2),
};

#[test]
fn release_files_are_mutable_and_signatures_follow_their_release() {
    let inrelease = plan("/ubuntu/dists/noble/InRelease");
    assert_eq!(inrelease.key.as_str(), "/ubuntu/dists/noble/InRelease");
    assert_eq!(inrelease.class, TWO_MINUTES);
    assert_eq!(keys(&inrelease), [] as [&str; 0]);
    assert!(
        !inrelease.rewrite,
        "never rewritten: apt checks the signature"
    );
    assert_eq!(
        urls(&inrelease),
        [
            "http://archive.ubuntu.com/ubuntu/dists/noble/InRelease",
            "http://mirror.example.org/ubuntu/dists/noble/InRelease",
        ]
    );
    assert_eq!(inrelease.group.as_deref(), Some("ubuntu"));
    let gpg = plan("/ubuntu/dists/noble/Release.gpg");
    assert_eq!(gpg.class, TWO_MINUTES);
    assert_eq!(keys(&gpg), ["/ubuntu/dists/noble/Release"]);
    let security = plan("/ubuntu-security/dists/noble-security/Release");
    assert_eq!(
        security.class,
        Class::Mutable {
            ttl: Duration::from_secs(30)
        }
    );
}

#[test]
fn index_files_by_name_are_bound_to_their_suites_release_files() {
    for path in [
        "main/binary-amd64/Packages.xz",
        "main/binary-amd64/Packages",
        "main/source/Sources.gz",
        "main/i18n/Translation-en.zst",
        "main/i18n/Index",
        "Contents-amd64.gz",
        "main/dep11/Components-amd64.yml.gz",
        "main/installer-amd64/current/images/SHA256SUMS",
        "main/binary-amd64/Packages.diff/Index",
    ] {
        let plan = plan(&format!("/ubuntu/dists/noble-updates/{path}"));
        assert_eq!(plan.class, TWO_MINUTES, "{path}");
        assert_eq!(
            keys(&plan),
            [
                "/ubuntu/dists/noble-updates/InRelease",
                "/ubuntu/dists/noble-updates/Release"
            ],
            "{path}"
        );
        assert_eq!(plan.expected_digest, None);
    }
    let pdiff = plan(
        "/ubuntu/dists/sid/main/binary-amd64/Packages.diff/T-2026-11-29-0800.12-F-2026-11-28-2005.46.gz",
    );
    assert_eq!(
        pdiff.class,
        Class::Immutable,
        "a pdiff patch has its own name"
    );
}

#[test]
fn by_hash_files_are_immutable_and_a_sha256_is_verified() {
    let hex = "a3b2c1d0e9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f0a9b8c7d6e5f4a3b2";
    let sha256 = plan(&format!(
        "/ubuntu/dists/noble/main/binary-amd64/by-hash/SHA256/{hex}"
    ));
    assert_eq!(sha256.class, Class::Immutable);
    assert_eq!(sha256.expected_digest, Some(hex.parse().unwrap()));
    assert_eq!(keys(&sha256), [] as [&str; 0]);
    assert_eq!(
        urls(&sha256)[0],
        format!(
            "http://archive.ubuntu.com/ubuntu/dists/noble/main/binary-amd64/by-hash/SHA256/{hex}"
        )
    );
    let sha512 = "ab".repeat(64);
    let other = plan(&format!(
        "/docker/ubuntu/dists/noble/stable/binary-amd64/by-hash/SHA512/{sha512}"
    ));
    assert_eq!(other.class, Class::Immutable);
    assert_eq!(other.expected_digest, None, "only SHA-256 can be checked");
    for bad in [
        format!("/ubuntu/dists/noble/main/by-hash/SHA256/{}", &hex[1..]),
        format!("/ubuntu/dists/noble/main/by-hash/SHA3/{hex}"),
        "/ubuntu/dists/noble/main/by-hash/MD5Sum/xyz".to_owned(),
    ] {
        assert!(matches!(refused(&bad), Error::NotFound), "{bad}");
    }
    let md5 = plan("/ubuntu/dists/noble/by-hash/MD5Sum/0123456789abcdef0123456789abcdef");
    assert_eq!(md5.class, Class::Immutable);
}

#[test]
fn pool_files_are_immutable_and_grouped_by_source_package() {
    let deb = plan("/ubuntu/pool/main/g/gcc-13/g%2b%2b-13_13.3.0-6ubuntu2%7e24.04_amd64.deb");
    assert_eq!(deb.class, Class::Immutable);
    assert_eq!(
        deb.key.as_str(),
        "/ubuntu/pool/main/g/gcc-13/g++-13_13.3.0-6ubuntu2~24.04_amd64.deb"
    );
    assert_eq!(
        urls(&deb)[0],
        "http://archive.ubuntu.com/ubuntu/pool/main/g/gcc-13/g%2B%2B-13_13.3.0-6ubuntu2%7E24.04_amd64.deb"
    );
    assert_eq!(deb.group.as_deref(), Some("ubuntu/gcc-13"));
    for path in [
        "/ubuntu/pool/main/j/jq/jq_1.7.1-3.dsc",
        "/ubuntu/pool/main/j/jq/jq_1.7.1.orig.tar.gz",
        "/ubuntu/pool/main/j/jq/jq_1.7.1-3.debian.tar.xz",
        "/ubuntu/pool/main/j/jq/jq_1.7.1.orig.tar.gz.asc",
    ] {
        assert_eq!(plan(path).class, Class::Immutable, "{path}");
    }
    assert_eq!(
        plan("/docker/ubuntu/pool/stable/amd64/containerd.io_2.2.0-1_amd64.deb")
            .group
            .as_deref(),
        Some("docker/ubuntu"),
        "docker's pool has no source directories"
    );
}

#[test]
fn a_flat_repository_binds_its_indexes_to_the_release_beside_them() {
    let packages = plan("/flat/stable/Packages.gz");
    assert_eq!(packages.class, TWO_MINUTES);
    assert_eq!(
        keys(&packages),
        ["/flat/stable/InRelease", "/flat/stable/Release"]
    );
    assert_eq!(plan("/flat/stable/foo_1.0_all.deb").class, Class::Immutable);
    let other = plan("/flat/stable/README");
    assert_eq!(other.class, TWO_MINUTES);
    assert_eq!(keys(&other), [] as [&str; 0]);
    assert_eq!(plan("/flat/KEY.gpg").class, ONE_HOUR, "a key file");
    let signature = plan("/flat/Release.gpg");
    assert_eq!(signature.class, TWO_MINUTES, "a release file, not a key");
    assert_eq!(keys(&signature), ["/flat/Release"]);
}

const ONE_HOUR: Class = Class::Mutable {
    ttl: Duration::from_hours(1),
};

#[test]
fn signing_keys_beside_a_repository_are_served_and_revalidated() {
    for (path, upstream) in [
        (
            "/ubuntu/ACCC4CF8.asc",
            "http://archive.ubuntu.com/ubuntu/ACCC4CF8.asc",
        ),
        (
            "/ubuntu/archive.key",
            "http://archive.ubuntu.com/ubuntu/archive.key",
        ),
        (
            "/ubuntu/KEY.gpg",
            "http://archive.ubuntu.com/ubuntu/KEY.gpg",
        ),
        (
            "/docker/ubuntu/gpg",
            "https://download.docker.com/linux/ubuntu/gpg",
        ),
    ] {
        let plan = plan(path);
        assert_eq!(plan.key.as_str(), path);
        assert_eq!(plan.class, ONE_HOUR, "{path}: mutable, never immutable");
        assert_eq!(urls(&plan)[0], upstream, "{path}: its own upstream only");
        assert_eq!(keys(&plan), [] as [&str; 0], "{path}");
        assert_eq!(plan.expected_digest, None, "{path}");
        assert!(!plan.rewrite, "{path}: passed through unchanged");
    }
    assert_eq!(
        urls(&plan("/ubuntu/ACCC4CF8.asc")).len(),
        2,
        "the repository's mirrors, nothing else"
    );
    assert_eq!(
        plan("/docker/ubuntu/gpg").group.as_deref(),
        Some("docker/ubuntu")
    );
    // By default only at the repository's root, and only key names.
    for path in [
        "/ubuntu/keys/ACCC4CF8.asc",
        "/ubuntu/gpg.txt",
        "/ubuntu/GPG",
        "/ubuntu/README",
        "/ubuntu/ACCC4CF8.asc/",
    ] {
        assert!(matches!(refused(path), Error::NotFound), "{path}");
    }
    // An empty list serves none.
    assert!(matches!(refused("/nokeys/gpg"), Error::NotFound));
    assert!(matches!(refused("/nokeys/ACCC4CF8.asc"), Error::NotFound));
    // A pattern may reach deeper.
    assert_eq!(plan("/keys/gpgkey/repo.gpg.key").class, ONE_HOUR);
    // Through the proxy: the upstream's own path.
    let proxied = apt()
        .classify(&request(
            Method::Get,
            "http://download.docker.com",
            "/linux/ubuntu/gpg",
        ))
        .unwrap();
    assert_eq!(proxied.key.as_str(), "/docker/ubuntu/gpg");
}

#[test]
fn extra_files_never_widen_the_archive_layout() {
    // `/keys` serves `extra_files = ["/**"]` beside `paths = ["/dists/noble/**"]`: a release
    // file, an index or a package outside `paths` is still 404.
    for path in [
        "/keys/dists/jammy/InRelease",
        "/keys/dists/jammy/main/binary-amd64/Packages.gz",
        "/keys/pool/main/h/hello/hello_1.0_amd64.deb",
        "/keys/Release.gpg",
        "/keys/stable/Packages.gz",
        "/keys/foo_1.0_all.deb",
    ] {
        assert!(matches!(refused(path), Error::NotFound), "{path}");
    }
    // Inside `paths` the archive's classes win over `extra_files`.
    assert_eq!(plan("/keys/dists/noble/InRelease").class, TWO_MINUTES);
    assert_eq!(plan("/keys/dists/noble/Release.gpg").class, TWO_MINUTES);
}

#[test]
fn paths_outside_a_repository_or_its_allowlist_are_404() {
    for path in [
        "/",
        "/ubuntu",
        "/ubuntu/",
        "/ubuntu/dists/",
        "/ubuntu/ls-lR.gz",
        "/ubuntu/project/trace/foo",
        "/debian/dists/trixie/InRelease",
        "/ubuntux/dists/noble/InRelease",
        "/docker/dists/noble/InRelease",
    ] {
        assert!(matches!(refused(path), Error::NotFound), "{path}");
    }
    assert!(matches!(
        refused("/ubuntu/dists/../pool/x.deb"),
        Error::Invalid(_)
    ));
    assert!(matches!(
        refused("/ubuntu/pool/a%2fb.deb"),
        Error::Invalid(_)
    ));
    // The longest repository path wins: `/ubuntu-security` is not `/ubuntu`.
    assert_eq!(
        urls(&plan("/ubuntu-security/dists/noble-security/InRelease"))[0],
        "http://security.ubuntu.com/ubuntu/dists/noble-security/InRelease"
    );
}

#[test]
fn only_get_and_head_are_served() {
    let apt = apt();
    let head = apt
        .classify(&request(
            Method::Head,
            "http://cache.test",
            "/ubuntu/dists/noble/InRelease",
        ))
        .unwrap();
    assert_eq!(
        head.upstreams[0].method,
        Method::Get,
        "a HEAD that misses fills the cache"
    );
    for method in [Method::Post, Method::Put] {
        let error = apt
            .classify(&request(
                method,
                "http://cache.test",
                "/ubuntu/dists/noble/InRelease",
            ))
            .unwrap_err();
        assert!(matches!(error, Error::Unsupported(_)));
    }
}

#[test]
fn a_proxy_request_is_matched_by_the_upstreams_own_path() {
    let apt = apt();
    let proxied = |base: &str, path: &str| apt.classify(&request(Method::Get, base, path));
    // apt with Acquire::http::Proxy: `GET http://archive.ubuntu.com/ubuntu/dists/...`.
    let plan = proxied("http://archive.ubuntu.com", "/ubuntu/dists/noble/InRelease").unwrap();
    assert_eq!(
        plan.key.as_str(),
        "/ubuntu/dists/noble/InRelease",
        "the same entry as by path"
    );
    let plan = proxied(
        "http://security.ubuntu.com:80",
        "/ubuntu/dists/noble-security/InRelease",
    )
    .unwrap();
    assert_eq!(
        plan.key.as_str(),
        "/ubuntu-security/dists/noble-security/InRelease"
    );
    let plan = proxied(
        "http://download.docker.com",
        "/linux/ubuntu/dists/noble/InRelease",
    )
    .unwrap();
    assert_eq!(plan.key.as_str(), "/docker/ubuntu/dists/noble/InRelease");
    // A mirror named in a list is a proxy host too.
    let plan = proxied(
        "http://mirror.example.org",
        "/ubuntu/pool/main/a/apt/apt_3.deb",
    )
    .unwrap();
    assert_eq!(plan.key.as_str(), "/ubuntu/pool/main/a/apt/apt_3.deb");
    // On an upstream's host, only its own paths: never another repository's.
    for (base, path) in [
        (
            "http://archive.ubuntu.com",
            "/ubuntu-security/dists/noble/InRelease",
        ),
        (
            "http://archive.ubuntu.com",
            "/debian/dists/trixie/InRelease",
        ),
        (
            "http://download.docker.com",
            "/docker/ubuntu/dists/noble/InRelease",
        ),
    ] {
        let error = proxied(base, path).unwrap_err();
        assert!(matches!(error, Error::NotFound), "{base}{path}");
    }
    // Another port is not the upstream: the name is the cache's own.
    assert!(
        proxied(
            "http://archive.ubuntu.com:8080",
            "/ubuntu/dists/noble/InRelease"
        )
        .is_ok()
    );
    // A cache below a path prefix is never a proxy.
    assert!(
        proxied(
            "http://archive.ubuntu.com/apt",
            "/ubuntu/dists/noble/InRelease"
        )
        .is_ok()
    );
}

#[test]
fn a_repository_at_the_root_takes_every_path() {
    let apt = Apt::new(
        toml::from_str::<AptConfig>(
            "[[repository]]\npath = '/'\nupstream = 'http://deb.debian.org/debian'",
        )
        .unwrap(),
    );
    let plan = apt
        .classify(&request(
            Method::Get,
            "http://debian.cache.test",
            "/dists/trixie/InRelease",
        ))
        .unwrap();
    assert_eq!(plan.key.as_str(), "/dists/trixie/InRelease");
    assert_eq!(plan.group, None);
    assert_eq!(
        plan.upstreams[0].url,
        "http://deb.debian.org/debian/dists/trixie/InRelease"
    );
    let index = apt
        .classify(&request(
            Method::Get,
            "http://debian.cache.test",
            "/dists/trixie/main/binary-amd64/Packages.xz",
        ))
        .unwrap();
    assert_eq!(
        keys(&index),
        ["/dists/trixie/InRelease", "/dists/trixie/Release"]
    );
}

#[test]
fn the_negative_ttl_is_the_configured_one() {
    assert_eq!(apt().negative_ttl(), Duration::from_mins(1));
}

/// What a denylist reads of a request: (package, version).
fn artefact(path: &str) -> Option<(String, String)> {
    let request = request(Method::Get, "http://cache.test", path);
    let plan = apt().classify(&request).unwrap();
    apt().artefact_version(&request, &plan)
}

#[test]
fn a_denylist_reads_packages_and_versions_from_pool_file_names() {
    let pair = |p: &str, v: &str| Some((p.to_owned(), v.to_owned()));
    assert_eq!(
        artefact("/ubuntu/pool/main/g/gcc-13/g%2b%2b-13_13.3.0-6ubuntu2%7e24.04_amd64.deb"),
        pair("g++-13", "13.3.0-6ubuntu2~24.04")
    );
    assert_eq!(
        artefact("/ubuntu/pool/main/j/jq/jq_1.7.1-3.dsc"),
        pair("jq", "1.7.1-3")
    );
    assert_eq!(
        artefact("/docker/ubuntu/pool/stable/amd64/containerd.io_2.2.0-1_amd64.deb"),
        pair("containerd.io", "2.2.0-1")
    );
    // Not one version's package: source tarballs, signatures, indexes.
    for path in [
        "/ubuntu/pool/main/j/jq/jq_1.7.1.orig.tar.gz",
        "/ubuntu/pool/main/j/jq/jq_1.7.1.orig.tar.gz.asc",
        "/ubuntu/dists/noble/InRelease",
        "/ubuntu/dists/noble/main/binary-amd64/Packages.gz",
    ] {
        assert_eq!(artefact(path), None, "{path}");
    }
    // File names carry no epoch, so an entry's epoch is dropped.
    assert_eq!(apt().version_name("1:2.30-1"), "2.30-1");
    assert_eq!(apt().version_name("2.30-1"), "2.30-1");
    assert_eq!(apt().version_name("v1.0"), "v1.0");
}
