use std::time::Duration;

use cachedaddy_api::{
    Bytes, CacheKey, Checksum, Class, Digest, Document, Error, Headers, Method, Plan, Protocol,
    Request,
};
use sha2::{Digest as _, Sha256};

use crate::{Rpm, RpmConfig, kind, package_name};

const CONFIG: &str = r#"
    [[repository]]
    path = "/fedora"
    upstream = ["https://dl.fedoraproject.org/pub/fedora/linux", "http://mirror.example.org/fedora/"]

    [[repository]]
    path = "/rocky"
    upstream = "http://download.rockylinux.org/pub/rocky"
    metadata_ttl = "30s"
    paths = ["/10/**"]

    [[repository]]
    path = "/docker"
    upstream = "https://download.docker.com/linux/fedora"
"#;

const PRIMARY: &str = "4f91ba38153532356274486d93c1d5c94d6f3781c0a2ef59bc3994f2164a8ba1";

/// The protocol of every test, built once (Miri runs these too).
fn rpm() -> &'static Rpm {
    static RPM: std::sync::LazyLock<Rpm> =
        std::sync::LazyLock::new(|| Rpm::new(toml::from_str::<RpmConfig>(CONFIG).unwrap()));
    &RPM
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
    rpm()
        .classify(&get(path))
        .unwrap_or_else(|e| panic!("{path}: {e}"))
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

const UPDATES: &str = "/fedora/updates/43/Everything/x86_64";

#[test]
fn repomd_is_mutable_and_never_rewritten() {
    let index = plan(&format!("{UPDATES}/repodata/repomd.xml"));
    assert_eq!(
        index.key.as_str(),
        "/fedora/updates/43/Everything/x86_64/repodata/repomd.xml"
    );
    assert_eq!(index.class, TWO_MINUTES);
    assert!(!index.rewrite);
    assert_eq!(keys(&index), [] as [&str; 0]);
    assert_eq!(index.expected_digest, None);
    assert_eq!(
        urls(&index),
        [
            "https://dl.fedoraproject.org/pub/fedora/linux/updates/43/Everything/x86_64/repodata/repomd.xml",
            "http://mirror.example.org/fedora/updates/43/Everything/x86_64/repodata/repomd.xml",
        ]
    );
    assert_eq!(index.group.as_deref(), Some("fedora"));
    let rocky = plan("/rocky/10/BaseOS/x86_64/os/repodata/repomd.xml");
    assert_eq!(
        rocky.class,
        Class::Mutable {
            ttl: Duration::from_secs(30)
        }
    );
    // The key is mutable on its own.
    let key = plan(&format!("{UPDATES}/repodata/repomd.xml.key"));
    assert_eq!(key.class, TWO_MINUTES);
    assert_eq!(keys(&key), [] as [&str; 0]);
}

#[test]
fn metadata_named_by_checksum_is_immutable_and_checked_against_repomd() {
    let path = format!("{UPDATES}/repodata/{PRIMARY}-primary.xml.zst");
    let primary = plan(&path);
    assert_eq!(primary.class, Class::Immutable);
    assert_eq!(keys(&primary), [] as [&str; 0]);
    let documents = rpm().checksum_documents(&get(&path), &primary);
    assert_eq!(documents.len(), 1);
    assert_eq!(
        documents[0].path,
        "/fedora/updates/43/Everything/x86_64/repodata/repomd.xml"
    );
    assert!(documents[0].fetch);
    let repomd = format!(
        r#"<repomd xmlns="http://linux.duke.edu/metadata/repo"><data type="primary"><checksum type="sha256">{PRIMARY}</checksum><location href="repodata/{PRIMARY}-primary.xml.zst"/></data></repomd>"#
    );
    let named = rpm().document_checksums(
        &get(&path),
        &documents[0],
        Document {
            headers: Headers::new(),
            body: Bytes::from(repomd),
        },
    );
    assert_eq!(named, [Checksum::from_hex(PRIMARY).unwrap()]);
    // Every checksum length createrepo_c names files by.
    for len in [32, 40, 56, 64, 96, 128] {
        let name = format!("{}-comps-Everything.x86_64.xml", "a".repeat(len));
        assert_eq!(
            plan(&format!("{UPDATES}/repodata/{name}")).class,
            Class::Immutable,
            "{len}"
        );
    }
    // Nothing to check the index, its signature or key against.
    for name in ["repomd.xml", "repomd.xml.key"] {
        let path = format!("{UPDATES}/repodata/{name}");
        assert_eq!(rpm().checksum_documents(&get(&path), &plan(&path)), []);
    }
}

#[test]
fn metadata_by_a_plain_name_is_bound_to_repomd() {
    for name in [
        "primary.xml.gz",
        "comps.xml",
        "abc-primary.xml.gz",
        &format!("{}-x.xml", "g".repeat(64)),
        &format!("{PRIMARY}-"),
    ] {
        let path = format!("/docker/43/x86_64/stable/repodata/{name}");
        let metadata = plan(&path);
        assert_eq!(metadata.class, TWO_MINUTES, "{name}");
        assert_eq!(
            keys(&metadata),
            ["/docker/43/x86_64/stable/repodata/repomd.xml"]
        );
        let documents = rpm().checksum_documents(&get(&path), &metadata);
        assert_eq!(
            documents[0].path,
            "/docker/43/x86_64/stable/repodata/repomd.xml"
        );
    }
}

#[test]
fn a_signature_is_planned_from_the_repomd_it_signs() {
    let path = format!("{UPDATES}/repodata/repomd.xml.asc");
    let signature = plan(&path);
    assert_eq!(signature.class, Class::Dependent);
    assert_eq!(signature.upstreams, []);
    assert_eq!(
        rpm().dependency(&get(&path)).unwrap(),
        "/fedora/updates/43/Everything/x86_64/repodata/repomd.xml"
    );
    let resolve = |body: &'static str| {
        rpm()
            .resolve(
                &get(&path),
                Document {
                    headers: Headers::new(),
                    body: Bytes::from_static(body.as_bytes()),
                },
            )
            .unwrap()
    };
    let one = resolve("<repomd>one</repomd>");
    let two = resolve("<repomd>two</repomd>");
    assert_eq!(one.class, TWO_MINUTES);
    assert_ne!(one.key, two.key, "one signature per repomd.xml");
    assert_eq!(one.key, resolve("<repomd>one</repomd>").key);
    // Planned from the index's digest alone, as the core asks: the same plan.
    assert!(rpm().resolves_by_digest(&get(&path)));
    let digest = Digest::from_bytes(Sha256::digest(b"<repomd>one</repomd>").into());
    assert_eq!(rpm().resolve_digest(&get(&path), &digest).unwrap(), one);
    assert!(one.key.as_str().ends_with(&format!("@sha256:{digest}")));
    assert!(
        one.key
            .as_str()
            .starts_with("/fedora/updates/43/Everything/x86_64/repodata/repomd.xml.asc@sha256:"),
        "{}",
        one.key.as_str()
    );
    assert_eq!(
        urls(&one)[0],
        "https://dl.fedoraproject.org/pub/fedora/linux/updates/43/Everything/x86_64/repodata/repomd.xml.asc"
    );
    // Nothing else depends on a document.
    for other in [
        "repodata/repomd.xml",
        "Packages/b/bash-5.2.37-1.fc43.x86_64.rpm",
    ] {
        let path = format!("{UPDATES}/{other}");
        assert!(matches!(
            rpm().dependency(&get(&path)),
            Err(Error::NotFound)
        ));
    }
}

#[test]
fn packages_are_immutable_unverified_and_grouped_by_name() {
    let path = format!("{UPDATES}/Packages/g/gcc-c++-15.2.1-3.fc43.x86_64.rpm");
    let package = plan(&path);
    assert_eq!(package.class, Class::Immutable);
    assert_eq!(package.expected_digest, None);
    assert_eq!(rpm().checksum_documents(&get(&path), &package), []);
    assert_eq!(package.group.as_deref(), Some("fedora/gcc-c++"));
    assert_eq!(
        urls(&package)[0],
        "https://dl.fedoraproject.org/pub/fedora/linux/updates/43/Everything/x86_64/Packages/g/gcc-c%2B%2B-15.2.1-3.fc43.x86_64.rpm"
    );
    // dnf's and curl's spellings are one entry.
    let encoded = plan(&format!(
        "{UPDATES}/Packages/g/gcc-c%2b%2b-15.2.1-3.fc43.x86_64.rpm"
    ));
    assert_eq!(encoded.key, package.key);
    assert_eq!(
        package_name("bash-5.2.37-1.fc43.src.rpm").as_deref(),
        Some("bash")
    );
    assert_eq!(
        package_name("python3-foo-1.0-1_1.1-2.fc43.noarch.drpm").as_deref(),
        Some("python3-foo")
    );
    assert_eq!(package_name("bash.rpm"), None);
    assert_eq!(package_name("-1-2.x86_64.rpm"), None);
    let delta = plan(&format!(
        "{UPDATES}/drpms/python3-foo-1.0-1_1.1-2.fc43.noarch.drpm"
    ));
    assert_eq!(delta.class, Class::Immutable);
}

#[test]
fn paths_outside_a_repository_or_its_allowlist_are_404() {
    for path in [
        "/",
        "/fedora",
        "/fedora/",
        "/elsewhere/repodata/repomd.xml",
        "/fedora/releases/43/Everything/x86_64/iso/Fedora.iso",
        "/fedora/releases/43/Everything/x86_64/os/.treeinfo",
        "/fedora/updates/43/Everything/x86_64/repodata/",
        "/fedora/updates/43/Everything/x86_64/repodata/x/repomd.xml",
        "/rocky/9/BaseOS/x86_64/os/repodata/repomd.xml",
    ] {
        assert!(
            matches!(rpm().classify(&get(path)), Err(Error::NotFound)),
            "{path}"
        );
    }
    for path in ["/fedora/a/../repodata/repomd.xml", "/fedora/a%2frepodata"] {
        assert!(
            matches!(rpm().classify(&get(path)), Err(Error::Invalid(_))),
            "{path}"
        );
    }
}

#[test]
fn only_get_and_head_are_served() {
    let path = format!("{UPDATES}/repodata/repomd.xml");
    assert!(
        rpm()
            .classify(&request(Method::Head, "http://cache.test", &path))
            .is_ok()
    );
    for method in [Method::Post, Method::Put] {
        assert!(matches!(
            rpm().classify(&request(method, "http://cache.test", &path)),
            Err(Error::Unsupported(_))
        ));
    }
}

#[test]
fn a_proxy_request_is_matched_by_the_upstreams_own_path() {
    let proxied = rpm()
        .classify(&request(
            Method::Get,
            "http://download.rockylinux.org",
            "/pub/rocky/10/BaseOS/x86_64/os/repodata/repomd.xml",
        ))
        .unwrap();
    assert_eq!(
        proxied.key.as_str(),
        "/rocky/10/BaseOS/x86_64/os/repodata/repomd.xml"
    );
    assert!(matches!(
        rpm().classify(&request(
            Method::Get,
            "http://download.rockylinux.org",
            "/rocky/10/BaseOS/x86_64/os/repodata/repomd.xml",
        )),
        Err(Error::NotFound)
    ));
    let asc = "/pub/rocky/10/BaseOS/x86_64/os/repodata/repomd.xml.asc";
    assert_eq!(
        rpm()
            .dependency(&request(Method::Get, "http://download.rockylinux.org", asc))
            .unwrap(),
        "/pub/rocky/10/BaseOS/x86_64/os/repodata/repomd.xml"
    );
}

#[test]
fn kinds_by_name() {
    let segments = |path: &str| -> Vec<String> { path.split('/').map(str::to_owned).collect() };
    assert_eq!(kind(&segments("repodata/repomd.xml")), crate::Kind::Index);
    assert_eq!(kind(&segments("repomd.xml")), crate::Kind::Other);
    assert_eq!(kind(&segments("x/RPM-GPG-KEY-fedora")), crate::Kind::Other);
}

#[test]
fn the_files_zypper_asks_for_beside_repodata_are_mutable() {
    for path in [
        "/fedora/oss/media.1/media",
        "/fedora/oss/content",
        "/fedora/oss/x86_64/gpg-pubkey-29b700a4-62b07e22.asc",
    ] {
        let other = plan(path);
        assert_eq!(other.class, TWO_MINUTES, "{path}");
        assert_eq!(keys(&other), [] as [&str; 0], "{path}");
    }
}

#[test]
fn the_negative_ttl_is_the_configured_one() {
    assert_eq!(rpm().negative_ttl(), Duration::from_mins(1));
}
