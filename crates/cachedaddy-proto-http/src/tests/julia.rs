//! The `julia` preset: Julia's package servers.

use std::time::Duration;

use cachedaddy_api::{Class, Error, Headers, Method, Protocol as _, Request, UpstreamRequest};

use super::{cache, expansion, is_invalid, is_not_found, plan, request, urls};

const UUID: &str = "7876af07-990d-54b4-ab0e-23690620f79a";
const TREE: &str = "0f2aa8e32d511f758a2ce49208181f7733a0936a";

/// A request with the fields Pkg sends a package server.
fn pkg_request(method: Method, path: &str) -> Request {
    let mut request = request(method, path);
    for (name, value) in [
        ("accept-encoding", "zstd, gzip"),
        ("julia-pkg-protocol", "1.0"),
        ("julia-version", "1.12.2"),
        (
            "julia-system",
            "x86_64-linux-gnu-libgfortran5-cxx11-julia_version+1.12.2",
        ),
        ("julia-ci-variables", "CI=t;GITHUB_ACTIONS=t"),
    ] {
        request.headers.append(name, value);
    }
    request
}

#[test]
fn julia_expands_to_a_minutes_registries_and_immutable_trees() {
    assert_eq!(
        expansion("julia"),
        r#"preset = "julia"
upstream = ["https://pkg.julialang.org"]
paths = ["/registries", "/registries.conservative", "/registries.eager", "/registry/*/{sha}", "/package/*/{sha}", "/artifact/{sha}"]
deny_paths = []
class = "mutable"
ttl = "1m"
negative_ttl = "1m"
query = "refuse"
group = 1
rewrite_links = false

[[rules]]
path = "/registry/*/{sha}"
class = "immutable"

[[rules]]
path = "/package/*/{sha}"
class = "immutable"

[[rules]]
path = "/artifact/{sha}"
class = "immutable"
"#
    );
}

#[test]
fn julia_serves_the_pkg_protocol_and_nothing_else() {
    let http = cache("preset = 'julia'");
    let minute = Class::Mutable {
        ttl: Duration::from_mins(1),
    };
    for (path, class, group) in [
        ("/registries".to_owned(), minute, "registries"),
        (
            "/registries.conservative".to_owned(),
            minute,
            "registries.conservative",
        ),
        ("/registries.eager".to_owned(), minute, "registries.eager"),
        (
            format!("/registry/23338594-aafe-5451-b93e-139f81909106/{TREE}"),
            Class::Immutable,
            "registry",
        ),
        (
            format!("/package/{UUID}/{TREE}"),
            Class::Immutable,
            "package",
        ),
        (format!("/artifact/{TREE}"), Class::Immutable, "artifact"),
    ] {
        for method in [Method::Get, Method::Head] {
            let plan = http.classify(&pkg_request(method, &path)).unwrap();
            assert_eq!(plan.class, class, "{path}");
            assert_eq!(urls(&plan), [format!("https://pkg.julialang.org{path}")]);
            // Fetched whole with GET, with no field of the client's: Pkg's own `Julia-*`
            // fields and its `Accept-Encoding: zstd, gzip` never pick what everyone is served.
            assert_eq!(plan.upstreams[0].method, Method::Get, "{path}");
            assert_eq!(plan.upstreams[0].headers.iter().count(), 0, "{path}");
            assert_eq!(plan.group.as_deref(), Some(group), "{path}");
            assert!(!plan.rewrite && plan.expected_digest.is_none(), "{path}");
            // A tarball (or the short `/registries` list, no extension) is never coded again.
            assert!(!http.compressible(&plan), "{path}");
        }
    }
    for other in [
        "/".to_owned(),
        "/registries/x".to_owned(),
        "/registries.json".to_owned(),
        format!("/registry/{UUID}"),
        format!("/package/{UUID}"),
        format!("/package/{UUID}/{TREE}.tar.zst"),
        format!("/package/{UUID}/{}", &TREE[..39]),
        format!("/package/{UUID}/{TREE}/x"),
        format!("/artifact/{UUID}"),
        format!("/artifact/{TREE}.tar.gz"),
        "/meta".to_owned(),
        "/meta/statistics".to_owned(),
    ] {
        assert!(is_not_found(&plan(&http, &other)), "{other} was served");
    }
    assert!(is_invalid(&plan(&http, &format!("/artifact/{TREE}?x=1"))));
    assert!(matches!(
        http.classify(&request(Method::Post, "/registries")),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn julia_follows_its_upstream_to_the_regional_servers_and_storage() {
    let upstream = UpstreamRequest {
        method: Method::Get,
        url: format!("https://pkg.julialang.org/artifact/{TREE}"),
        headers: Headers::new(),
    };
    let julia = cache("preset = 'julia'");
    assert_eq!(
        julia.redirect_hosts(&upstream),
        ["*.pkg.julialang.org", "storage.julialang.net"]
    );
    // Another preset, or none, names no host of its own.
    for text in [
        "preset = 'go-vulndb'",
        "upstream = 'https://pkg.julialang.org'\npaths = ['/**']",
    ] {
        assert!(cache(text).redirect_hosts(&upstream).is_empty(), "{text}");
    }
}
