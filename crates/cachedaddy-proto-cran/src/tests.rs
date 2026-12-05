use std::time::Duration;

use cachedaddy_api::{Bytes, Class, ClientBase, Error, Headers, Method, Plan, Protocol, Request};

use crate::{Cran, CranConfig};

const CONFIG: &str = r#"
    [[repository]]
    path = "/cran"
    upstream = ["https://cloud.r-project.org", "http://cran.example.org/cran/"]

    [[repository]]
    path = "/bioc"
    upstream = "https://bioconductor.org/packages"
    index_ttl = "30s"
    binary_ttl = "2h"

    [[repository]]
    path = "/universe"
    upstream = "https://r.example.org"
    package_ttl = "10m"
"#;

/// The protocol of every test, built once (Miri runs these too).
fn cran() -> &'static Cran {
    static CRAN: std::sync::LazyLock<Cran> =
        std::sync::LazyLock::new(|| Cran::new(toml::from_str::<CranConfig>(CONFIG).unwrap()));
    &CRAN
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
    cran()
        .classify(&request(Method::Get, "http://cache.test", path))
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn urls(plan: &Plan) -> Vec<&str> {
    plan.upstreams.iter().map(|u| u.url.as_str()).collect()
}

const FIVE_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(5),
};

#[test]
fn indexes_are_mutable_and_never_rewritten() {
    for file in [
        "PACKAGES.rds",
        "PACKAGES.gz",
        "PACKAGES",
        "Meta/archive.rds",
    ] {
        let index = plan(&format!("/cran/src/contrib/{file}"));
        assert_eq!(index.key.as_str(), format!("/cran/src/contrib/{file}"));
        assert_eq!(index.class, FIVE_MINUTES, "{file}");
        assert!(!index.rewrite);
        assert_eq!(index.expected_digest, None);
        assert_eq!(index.fresh_after, []);
        assert_eq!(index.group.as_deref(), Some("cran"));
        assert_eq!(
            urls(&index),
            [
                format!("https://cloud.r-project.org/src/contrib/{file}"),
                format!("http://cran.example.org/cran/src/contrib/{file}"),
            ]
        );
    }
    let binary = plan("/cran/bin/windows/contrib/4.5/PACKAGES.rds");
    assert_eq!(binary.class, FIVE_MINUTES);
    let bioc = plan("/bioc/3.22/bioc/src/contrib/PACKAGES.rds");
    assert_eq!(
        bioc.class,
        Class::Mutable {
            ttl: Duration::from_secs(30)
        }
    );
    assert_eq!(
        urls(&bioc),
        ["https://bioconductor.org/packages/3.22/bioc/src/contrib/PACKAGES.rds"]
    );
}

#[test]
fn a_source_package_is_immutable_and_asked_of_the_archive_once_it_moved() {
    let current = plan("/cran/src/contrib/R6_2.6.1.tar.gz");
    assert_eq!(current.class, Class::Immutable);
    assert_eq!(current.expected_digest, None);
    assert_eq!(current.group.as_deref(), Some("cran/R6"));
    assert_eq!(
        current.key.as_str(),
        "/cran/src/contrib/Archive/R6/R6_2.6.1.tar.gz"
    );
    assert_eq!(
        urls(&current),
        [
            "https://cloud.r-project.org/src/contrib/R6_2.6.1.tar.gz",
            "http://cran.example.org/cran/src/contrib/R6_2.6.1.tar.gz",
            "https://cloud.r-project.org/src/contrib/Archive/R6/R6_2.6.1.tar.gz",
            "http://cran.example.org/cran/src/contrib/Archive/R6/R6_2.6.1.tar.gz",
        ]
    );
    // The archived path: the same entry, the archive asked first.
    let archived = plan("/cran/src/contrib/Archive/R6/R6_2.6.1.tar.gz");
    assert_eq!(archived.key, current.key);
    assert_eq!(archived.class, Class::Immutable);
    assert_eq!(
        urls(&archived),
        [
            "https://cloud.r-project.org/src/contrib/Archive/R6/R6_2.6.1.tar.gz",
            "http://cran.example.org/cran/src/contrib/Archive/R6/R6_2.6.1.tar.gz",
            "https://cloud.r-project.org/src/contrib/R6_2.6.1.tar.gz",
            "http://cran.example.org/cran/src/contrib/R6_2.6.1.tar.gz",
        ]
    );
    // Every upstream's 404 moves on to the next.
    for upstream in &current.upstreams {
        assert!(cran().missing_tries_next(upstream));
    }
    let deep = plan("/bioc/3.22/bioc/src/contrib/BiocGenerics_0.56.0.tar.gz");
    assert_eq!(deep.group.as_deref(), Some("bioc/BiocGenerics"));
    assert_eq!(
        urls(&deep),
        [
            "https://bioconductor.org/packages/3.22/bioc/src/contrib/BiocGenerics_0.56.0.tar.gz",
            "https://bioconductor.org/packages/3.22/bioc/src/contrib/Archive/BiocGenerics/BiocGenerics_0.56.0.tar.gz",
        ]
    );
}

#[test]
fn a_repository_that_rebuilds_versions_revalidates_its_source_packages() {
    let package = plan("/universe/src/contrib/pkg_1.0.tar.gz");
    assert_eq!(
        package.class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    assert_eq!(package.group.as_deref(), Some("universe/pkg"));
}

#[test]
fn binary_packages_are_revalidated_after_the_binary_ttl() {
    let windows = plan("/cran/bin/windows/contrib/4.5/R6_2.6.1.zip");
    assert_eq!(
        windows.class,
        Class::Mutable {
            ttl: Duration::from_hours(24)
        }
    );
    assert_eq!(
        windows.key.as_str(),
        "/cran/bin/windows/contrib/4.5/R6_2.6.1.zip"
    );
    assert_eq!(windows.group.as_deref(), Some("cran/R6"));
    assert_eq!(
        urls(&windows),
        [
            "https://cloud.r-project.org/bin/windows/contrib/4.5/R6_2.6.1.zip",
            "http://cran.example.org/cran/bin/windows/contrib/4.5/R6_2.6.1.zip",
        ]
    );
    let mac = plan("/bioc/3.22/bioc/bin/macosx/big-sur-arm64/contrib/4.5/S4Vectors_0.48.0.tgz");
    assert_eq!(
        mac.class,
        Class::Mutable {
            ttl: Duration::from_hours(2)
        }
    );
    assert_eq!(mac.group.as_deref(), Some("bioc/S4Vectors"));
}

#[test]
fn paths_outside_a_repository_or_its_layout_are_404() {
    for path in [
        "/",
        "/cran",
        "/cran/",
        "/elsewhere/src/contrib/PACKAGES",
        "/cran/src/contrib/",
        "/cran/src/contrib/Archive/R6/",
        "/cran/src/contrib/Archive/R6/digest_0.6.0.tar.gz",
        "/cran/web/packages/R6/index.html",
        "/cran/src/base/R-4/R-4.5.2.tar.gz",
        "/cran/bin/windows/base/R-4.5.2-win.exe",
        "/cran/PACKAGES",
    ] {
        assert!(
            matches!(
                cran().classify(&request(Method::Get, "http://cache.test", path)),
                Err(Error::NotFound)
            ),
            "{path}"
        );
    }
    assert!(matches!(
        cran().classify(&request(
            Method::Get,
            "http://cache.test",
            "/cran/src/contrib/%2e%2e/R6_2.6.1.tar.gz"
        )),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn only_get_and_head_are_served() {
    let path = "/cran/src/contrib/PACKAGES.rds";
    assert!(
        cran()
            .classify(&request(Method::Head, "http://cache.test", path))
            .is_ok()
    );
    for method in [Method::Post, Method::Put] {
        assert!(matches!(
            cran().classify(&request(method, "http://cache.test", path)),
            Err(Error::Unsupported(_))
        ));
    }
}

#[test]
fn a_proxy_request_is_matched_by_the_upstreams_own_path() {
    let proxied = cran()
        .classify(&request(
            Method::Get,
            "http://cloud.r-project.org",
            "/src/contrib/R6_2.6.1.tar.gz",
        ))
        .unwrap();
    assert_eq!(
        proxied.key.as_str(),
        "/cran/src/contrib/Archive/R6/R6_2.6.1.tar.gz"
    );
    let proxied = cran()
        .classify(&request(
            Method::Get,
            "http://bioconductor.org",
            "/packages/3.22/bioc/src/contrib/PACKAGES.rds",
        ))
        .unwrap();
    assert_eq!(
        proxied.key.as_str(),
        "/bioc/3.22/bioc/src/contrib/PACKAGES.rds"
    );
}

#[test]
fn the_negative_ttl_is_the_configured_one() {
    assert_eq!(cran().negative_ttl(), Duration::from_mins(1));
}

#[test]
fn clients_are_told_the_repository_url() {
    let description = cran().describe(&ClientBase::new("https", "cache.example.org", ""));
    assert_eq!(description.reference, "ecosystems/cran");
    assert_eq!(
        description.clients[0].setting,
        r#"options(repos = c(CRAN = "https://cache.example.org/cran"))"#
    );
    assert!(
        description
            .clients
            .iter()
            .any(|c| c.setting == "http_proxy=https://cache.example.org/")
    );
    let prefixed = cran().describe(&ClientBase::new("https", "cache.example.org", "/r"));
    assert_eq!(
        prefixed.clients[0].setting,
        r#"options(repos = c(CRAN = "https://cache.example.org/r/cran"))"#
    );
    assert!(
        !prefixed
            .clients
            .iter()
            .any(|c| c.setting.starts_with("http_proxy"))
    );
}
