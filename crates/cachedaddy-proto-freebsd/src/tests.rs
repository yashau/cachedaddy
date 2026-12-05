use std::time::Duration;

use cachedaddy_api::{Bytes, CacheKey, Class, Error, Headers, Method, Plan, Protocol, Request};

use crate::{Freebsd, FreebsdConfig, Kind, host, kind, package_name};

const CONFIG: &str = r#"
    [[repository]]
    path = "/freebsd"
    upstream = ["https://pkg.FreeBSD.org", "http://mirror.example.org/freebsd/"]

    [[repository]]
    path = "/poudriere"
    upstream = "https://packages.example.org/14amd64-default"
    index_ttl = "30s"
    paths = ["/meta.conf", "/*.pkg", "/All/**"]
"#;

/// The protocol of every test, built once (Miri runs these too).
fn freebsd() -> &'static Freebsd {
    static FREEBSD: std::sync::LazyLock<Freebsd> =
        std::sync::LazyLock::new(|| Freebsd::new(toml::from_str::<FreebsdConfig>(CONFIG).unwrap()));
    &FREEBSD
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
    freebsd()
        .classify(&request(Method::Get, "http://cache.test", path))
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn urls(plan: &Plan) -> Vec<&str> {
    plan.upstreams.iter().map(|u| u.url.as_str()).collect()
}

fn keys(texts: &[&str]) -> Vec<CacheKey> {
    texts.iter().map(|text| CacheKey::new(*text)).collect()
}

const TWO_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(2),
};

const REPO: &str = "/freebsd/FreeBSD:14:amd64/latest";

#[test]
fn meta_conf_is_mutable_and_bonded_to_nothing() {
    let meta = plan(&format!("{REPO}/meta.conf"));
    assert_eq!(meta.key.as_str(), format!("{REPO}/meta.conf"));
    assert_eq!(meta.class, TWO_MINUTES);
    assert!(!meta.rewrite);
    assert_eq!(meta.expected_digest, None);
    assert_eq!(meta.fresh_after, []);
    assert_eq!(
        urls(&meta),
        [
            "https://pkg.FreeBSD.org/FreeBSD:14:amd64/latest/meta.conf",
            "http://mirror.example.org/freebsd/FreeBSD:14:amd64/latest/meta.conf",
        ]
    );
    assert_eq!(meta.group.as_deref(), Some("freebsd"));
    assert_eq!(plan(&format!("{REPO}/meta.txz")).fresh_after, []);
}

#[test]
fn the_catalogue_is_mutable_never_rewritten_and_no_older_than_meta_conf() {
    for file in [
        "data.pkg",
        "packagesite.pkg",
        "files.pkg",
        "packagesite.txz",
        "data.tzst",
        "digests.txz",
    ] {
        let catalogue = plan(&format!("{REPO}/{file}"));
        assert_eq!(catalogue.class, TWO_MINUTES, "{file}");
        assert!(!catalogue.rewrite, "{file}: pkg checks its signature");
        assert_eq!(catalogue.expected_digest, None, "{file}");
        assert_eq!(
            catalogue.fresh_after,
            keys(&[&format!("{REPO}/meta.conf")]),
            "{file}"
        );
        assert_eq!(catalogue.group.as_deref(), Some("freebsd"), "{file}");
    }
    // A repository at the tree's root is bonded to the root's meta.conf.
    let root = plan("/poudriere/packagesite.pkg");
    assert_eq!(root.fresh_after, keys(&["/poudriere/meta.conf"]));
    assert_eq!(
        root.class,
        Class::Mutable {
            ttl: Duration::from_secs(30)
        }
    );
}

#[test]
fn packages_named_by_their_hash_are_immutable_and_grouped_by_name() {
    let path = format!("{REPO}/All/Hashed/py311-pip-25.1.1~2$97coga4d.pkg");
    let package = plan(&path);
    assert_eq!(package.class, Class::Immutable);
    assert_eq!(package.key.as_str(), path);
    assert_eq!(package.expected_digest, None);
    assert_eq!(package.fresh_after, []);
    assert_eq!(package.group.as_deref(), Some("freebsd/py311-pip"));
    // `~` sent encoded, as apt's mirrors want it; `$` as it is.
    assert_eq!(
        urls(&package)[0],
        "https://pkg.FreeBSD.org/FreeBSD:14:amd64/latest/All/Hashed/py311-pip-25.1.1%7E2$97coga4d.pkg"
    );
    // A base repository's packages are in Hashed/ at its root.
    let base = plan(
        "/freebsd/FreeBSD:15:amd64/base_latest/Hashed/FreeBSD-zstd-lib32-15.snap20261202052616~2$iqn95wja.pkg",
    );
    assert_eq!(base.class, Class::Immutable);
    assert_eq!(base.group.as_deref(), Some("freebsd/FreeBSD-zstd-lib32"));
}

#[test]
fn packages_named_by_their_version_alone_are_revalidated_after_meta_conf() {
    let package = plan(&format!("{REPO}/All/curl-8.17.0.pkg"));
    assert_eq!(package.class, TWO_MINUTES);
    assert_eq!(package.fresh_after, keys(&[&format!("{REPO}/meta.conf")]));
    assert_eq!(package.group.as_deref(), Some("freebsd/curl"));
    let old = plan(&format!("{REPO}/All/p5-Locale-gettext-1.07_3.txz"));
    assert_eq!(old.group.as_deref(), Some("freebsd/p5-Locale-gettext"));
    let root = plan("/poudriere/All/jq-1.8.1.pkg");
    assert_eq!(root.fresh_after, keys(&["/poudriere/meta.conf"]));
    assert_eq!(root.group.as_deref(), Some("poudriere/jq"));
}

#[test]
fn a_latest_signature_is_no_older_than_the_file_it_signs() {
    let file = plan(&format!("{REPO}/Latest/pkg.pkg"));
    assert_eq!(file.class, TWO_MINUTES);
    assert_eq!(file.fresh_after, []);
    let signature = plan(&format!("{REPO}/Latest/pkg.pkg.sig"));
    assert_eq!(signature.class, TWO_MINUTES);
    assert_eq!(
        signature.fresh_after,
        keys(&[&format!("{REPO}/Latest/pkg.pkg")])
    );
    assert_eq!(
        plan(&format!("{REPO}/Latest/pkg.txz.sig")).fresh_after,
        keys(&[&format!("{REPO}/Latest/pkg.txz")])
    );
}

#[test]
fn kinds_and_package_names() {
    let segments = |path: &str| -> Vec<String> { path.split('/').map(str::to_owned).collect() };
    assert_eq!(kind(&segments("meta.conf")), Kind::Meta);
    assert_eq!(kind(&segments("a/b/data.pkg")), Kind::Catalogue(2));
    assert_eq!(
        kind(&segments("a/All/Hashed/x-1~h.pkg")),
        Kind::Hashed("x".to_owned())
    );
    assert_eq!(
        kind(&segments("a/All/x-1.pkg")),
        Kind::Package("x".to_owned(), 1)
    );
    assert_eq!(kind(&segments("a/All/readme")), Kind::Other);
    assert_eq!(kind(&segments("a/Latest/x/y.pkg")), Kind::Other);
    assert_eq!(kind(&segments("a/b/notes.html")), Kind::Other);
    assert_eq!(package_name("rust-1.91.0.pkg").as_deref(), Some("rust"));
    assert_eq!(
        package_name("py311-pip-25.1.1~2$97coga4d.pkg").as_deref(),
        Some("py311-pip")
    );
    assert_eq!(
        package_name("FreeBSD-clang-15.0p1.pkg").as_deref(),
        Some("FreeBSD-clang")
    );
    assert_eq!(package_name("pkg.pkg"), None);
    assert_eq!(package_name("-1.0.pkg"), None);
    assert_eq!(package_name("x-.pkg"), None);
    assert_eq!(package_name("x-1.0.deb"), None);
}

#[test]
fn pkg_freebsd_org_may_redirect_to_its_base_cdn() {
    let redirected = plan("/freebsd/FreeBSD:15:amd64/base_release_0/meta.conf");
    assert_eq!(
        freebsd().redirect_hosts(&redirected.upstreams[0]),
        ["*.pkgbase.freebsd.org"]
    );
    assert!(
        freebsd()
            .redirect_hosts(&redirected.upstreams[1])
            .is_empty(),
        "a mirror's redirects are its own business"
    );
    assert_eq!(host("https://PKG.FreeBSD.org:443/x"), "PKG.FreeBSD.org");
    assert_eq!(host("http://pkg.freebsd.org"), "pkg.freebsd.org");
}

#[test]
fn writes_and_paths_outside_the_allowlist_are_refused() {
    for method in [Method::Post, Method::Put] {
        let refused = freebsd().classify(&request(
            method,
            "http://cache.test",
            &format!("{REPO}/meta.conf"),
        ));
        assert!(
            matches!(refused, Err(Error::Unsupported(_))),
            "{method:?}: {refused:?}"
        );
    }
    let refuse = |path: &str| {
        freebsd()
            .classify(&request(Method::Get, "http://cache.test", path))
            .unwrap_err()
    };
    for path in [
        "/freebsd/FreeBSD:14:amd64/latest/",
        "/freebsd/FreeBSD:14:amd64/latest/index.html",
        "/freebsd/FreeBSD:14:amd64/latest/meta",
        "/freebsd/FreeBSD:14:amd64/latest/Latest/pkg.pkg.asc",
        "/freebsd",
        "/elsewhere/meta.conf",
        "/poudriere/sub/meta.conf",
        "/poudriere/Latest/pkg.pkg",
    ] {
        assert!(matches!(refuse(path), Error::NotFound), "{path}");
    }
    for path in [
        "/freebsd/FreeBSD:14:amd64/%2e%2e/meta.conf",
        "/freebsd/FreeBSD:14:amd64/latest/./meta.conf",
        "relative/meta.conf",
    ] {
        assert!(matches!(refuse(path), Error::Invalid(_)), "{path}");
    }
    assert!(
        freebsd()
            .classify(&request(
                Method::Head,
                "http://cache.test",
                &format!("{REPO}/meta.conf")
            ))
            .is_ok()
    );
}

#[test]
fn a_proxy_request_is_matched_by_the_upstreams_path() {
    let proxied = freebsd()
        .classify(&request(
            Method::Get,
            "http://pkg.freebsd.org",
            "/FreeBSD:14:amd64/latest/meta.conf",
        ))
        .unwrap();
    assert_eq!(proxied.key.as_str(), format!("{REPO}/meta.conf"));
    let mirror = freebsd()
        .classify(&request(
            Method::Get,
            "http://mirror.example.org",
            "/freebsd/FreeBSD:14:amd64/latest/data.pkg",
        ))
        .unwrap();
    assert_eq!(mirror.key.as_str(), format!("{REPO}/data.pkg"));
    assert_eq!(mirror.fresh_after, keys(&[&format!("{REPO}/meta.conf")]));
}

#[test]
fn negative_ttl_is_the_configured_one() {
    assert_eq!(freebsd().negative_ttl(), Duration::from_mins(1));
}
