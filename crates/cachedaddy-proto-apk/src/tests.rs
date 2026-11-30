use std::time::Duration;

use cachedaddy_api::{Bytes, Class, Error, Headers, Method, Plan, Protocol, Request};

use crate::{Apk, ApkConfig, Kind, kind, package_name};

const CONFIG: &str = r#"
    [[repository]]
    path = "/alpine"
    upstream = ["https://dl-cdn.alpinelinux.org/alpine", "http://mirror.example.org/alpine/"]

    [[repository]]
    path = "/edge"
    upstream = "http://cdn.alpinelinux.org/edge"
    index_ttl = "30s"
    paths = ["/main/**", "/community/**"]
"#;

/// The protocol of every test, built once (Miri runs these too).
fn apk() -> &'static Apk {
    static APK: std::sync::LazyLock<Apk> =
        std::sync::LazyLock::new(|| Apk::new(toml::from_str::<ApkConfig>(CONFIG).unwrap()));
    &APK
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
    apk()
        .classify(&request(Method::Get, "http://cache.test", path))
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn urls(plan: &Plan) -> Vec<&str> {
    plan.upstreams.iter().map(|u| u.url.as_str()).collect()
}

const TWO_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(2),
};

#[test]
fn the_index_is_mutable_and_never_rewritten() {
    let index = plan("/alpine/v3.22/main/x86_64/APKINDEX.tar.gz");
    assert_eq!(
        index.key.as_str(),
        "/alpine/v3.22/main/x86_64/APKINDEX.tar.gz"
    );
    assert_eq!(index.class, TWO_MINUTES);
    assert!(!index.rewrite, "never rewritten: apk checks its signature");
    assert_eq!(index.expected_digest, None);
    assert_eq!(index.fresh_after, []);
    assert_eq!(
        urls(&index),
        [
            "https://dl-cdn.alpinelinux.org/alpine/v3.22/main/x86_64/APKINDEX.tar.gz",
            "http://mirror.example.org/alpine/v3.22/main/x86_64/APKINDEX.tar.gz",
        ]
    );
    assert_eq!(index.group.as_deref(), Some("alpine"));
    let v3 = plan("/alpine/edge/main/x86_64/Packages.adb");
    assert_eq!(v3.class, TWO_MINUTES);
    let edge = plan("/edge/main/aarch64/APKINDEX.tar.gz");
    assert_eq!(
        edge.class,
        Class::Mutable {
            ttl: Duration::from_secs(30)
        }
    );
    assert_eq!(
        urls(&edge),
        ["http://cdn.alpinelinux.org/edge/main/aarch64/APKINDEX.tar.gz"]
    );
}

#[test]
fn packages_are_immutable_unverified_and_grouped_by_name() {
    let package = plan("/alpine/v3.22/main/x86_64/libstdc++-14.2.0-r6.apk");
    assert_eq!(package.class, Class::Immutable);
    assert_eq!(package.expected_digest, None);
    assert_eq!(package.group.as_deref(), Some("alpine/libstdc++"));
    assert_eq!(
        urls(&package)[0],
        "https://dl-cdn.alpinelinux.org/alpine/v3.22/main/x86_64/libstdc%2B%2B-14.2.0-r6.apk"
    );
    let encoded = plan("/alpine/v3.22/main/x86_64/libstdc%2b%2b-14.2.0-r6.apk");
    assert_eq!(encoded.key, package.key);
    assert_eq!(
        package_name("py3-pip-25.1-r0.apk").as_deref(),
        Some("py3-pip")
    );
    assert_eq!(package_name("jq-1.8.0_rc1-r10.apk").as_deref(), Some("jq"));
    assert_eq!(package_name("jq-1.8.0.apk").as_deref(), Some("jq"));
    assert_eq!(
        package_name("font-noto-cjk-2.004-r1.apk").as_deref(),
        Some("font-noto-cjk")
    );
    // A name may hold `-<digit>` itself: the version starts at the last one.
    assert_eq!(
        package_name("lib-3d-tools-1.0-r0.apk").as_deref(),
        Some("lib-3d-tools")
    );
    for file in ["jq.apk", "jq-r0.apk", "-1-r0.apk", "jq-1.8.0-r0.tar.gz"] {
        assert_eq!(package_name(file), None, "{file}");
    }
}

#[test]
fn kinds_by_name() {
    let segments = |path: &str| -> Vec<String> { path.split('/').map(str::to_owned).collect() };
    assert_eq!(kind(&segments("x86_64/APKINDEX.tar.gz")), Kind::Index);
    assert_eq!(kind(&segments("APKINDEX.tar.gz.sig")), Kind::Other);
    assert_eq!(
        kind(&segments("x86_64/jq-1.8.0-r0.apk")),
        Kind::Package("jq".to_owned())
    );
}

#[test]
fn paths_outside_a_repository_or_its_allowlist_are_404() {
    for path in [
        "/",
        "/alpine",
        "/alpine/",
        "/elsewhere/v3.22/main/x86_64/APKINDEX.tar.gz",
        "/alpine/v3.22/releases/x86_64/alpine-minirootfs-3.22.0-x86_64.tar.gz",
        "/alpine/last-updated",
        "/alpine/v3.22/main/x86_64/",
        "/edge/testing/x86_64/APKINDEX.tar.gz",
    ] {
        assert!(
            matches!(
                apk().classify(&request(Method::Get, "http://cache.test", path)),
                Err(Error::NotFound)
            ),
            "{path}"
        );
    }
    assert!(matches!(
        apk().classify(&request(
            Method::Get,
            "http://cache.test",
            "/alpine/v3.22/%2e%2e/x.apk"
        )),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn only_get_and_head_are_served() {
    let path = "/alpine/v3.22/main/x86_64/APKINDEX.tar.gz";
    assert!(
        apk()
            .classify(&request(Method::Head, "http://cache.test", path))
            .is_ok()
    );
    for method in [Method::Post, Method::Put] {
        assert!(matches!(
            apk().classify(&request(method, "http://cache.test", path)),
            Err(Error::Unsupported(_))
        ));
    }
}

#[test]
fn a_proxy_request_is_matched_by_the_upstreams_own_path() {
    let proxied = apk()
        .classify(&request(
            Method::Get,
            "http://cdn.alpinelinux.org",
            "/edge/main/x86_64/APKINDEX.tar.gz",
        ))
        .unwrap();
    assert_eq!(proxied.key.as_str(), "/edge/main/x86_64/APKINDEX.tar.gz");
    let proxied = apk()
        .classify(&request(
            Method::Get,
            "http://dl-cdn.alpinelinux.org",
            "/alpine/v3.22/main/x86_64/jq-1.8.0-r0.apk",
        ))
        .unwrap();
    assert_eq!(
        proxied.key.as_str(),
        "/alpine/v3.22/main/x86_64/jq-1.8.0-r0.apk"
    );
    assert!(matches!(
        apk().classify(&request(
            Method::Get,
            "http://cdn.alpinelinux.org",
            "/alpine/v3.22/main/x86_64/APKINDEX.tar.gz",
        )),
        Err(Error::NotFound)
    ));
}

#[test]
fn the_negative_ttl_is_the_configured_one() {
    assert_eq!(apk().negative_ttl(), Duration::from_mins(1));
}
