//! `classify`, `synthesise` and the hooks, on paths as the go command sends them (its
//! `modfetch/proxy.go` and `modfetch/sumdb.go`, checked 2026-11-29) and as proxy.golang.org and
//! sum.golang.org answer them.

use std::time::Duration;

use cachedaddy_api::{
    Bytes, Checksum, Class, Error, Headers, Method, Plan, Protocol as _, Request,
};

use crate::path::is_canonical;
use crate::{Go, GoConfig};

const PROXY: &str = "https://proxy.golang.org";
const SUM: &str = "https://sum.golang.org";
const METADATA: Class = Class::Mutable {
    ttl: Duration::from_mins(10),
};
/// The SHA-256 of `v1.8.0.mod` of cobra, proxy.golang.org's `ETag` for it.
const COBRA_MOD_SHA256: &str = "d0baff90f5cc5382efd40458aa0e091736abe4c7094b791dca3c42ea827c61bf";

fn cache(text: &str) -> Go {
    Go::new(toml::from_str::<GoConfig>(text).unwrap())
}

fn request(method: Method, target: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    Request {
        method,
        path: path.to_owned(),
        query,
        headers: Headers::new(),
        base_url: "http://cache.example.org/go".to_owned(),
        body: Bytes::new(),
    }
}

fn plan(go: &Go, target: &str) -> Result<Plan, Error> {
    go.classify(&request(Method::Get, target))
}

fn urls(plan: &Plan) -> Vec<&str> {
    plan.upstreams.iter().map(|u| u.url.as_str()).collect()
}

#[test]
fn a_canonical_versions_files_are_immutable() {
    let go = cache("");
    for (target, group) in [
        (
            "/github.com/spf13/cobra/@v/v1.8.0.info",
            "github.com/spf13/cobra",
        ),
        (
            "/github.com/spf13/cobra/@v/v1.8.0.mod",
            "github.com/spf13/cobra",
        ),
        (
            "/github.com/spf13/cobra/@v/v1.8.0.zip",
            "github.com/spf13/cobra",
        ),
        // A pre-release and a pseudo-version name one commit's files too.
        (
            "/golang.org/x/net/@v/v0.0.0-20191109021931-daa7c04131f5.zip",
            "golang.org/x/net",
        ),
        ("/example.com/m/@v/v1.0.0-rc.1.mod", "example.com/m"),
        (
            "/github.com/docker/docker/@v/v20.10.0+incompatible.zip",
            "github.com/docker/docker",
        ),
        // The go command's toolchains are modules too.
        (
            "/golang.org/toolchain/@v/v0.0.1-go1.25.5.linux-amd64.zip",
            "golang.org/toolchain",
        ),
    ] {
        let plan = plan(&go, target).unwrap();
        assert_eq!(plan.class, Class::Immutable, "{target}");
        assert_eq!(plan.key.as_str(), target);
        assert_eq!(urls(&plan), [format!("{PROXY}{target}")]);
        assert_eq!(plan.group.as_deref(), Some(group));
        assert_eq!(plan.expected_digest, None);
        assert!(!plan.rewrite);
        assert!(plan.upstreams[0].headers.iter().next().is_none());
    }
}

#[test]
fn lists_latest_and_queries_are_mutable() {
    let go = cache("");
    for target in [
        "/github.com/spf13/cobra/@v/list",
        "/github.com/spf13/cobra/@latest",
        // Queries the go command resolves with `.info`: a branch, a version prefix, a commit.
        "/github.com/spf13/cobra/@v/main.info",
        "/github.com/spf13/cobra/@v/v1.8.info",
        "/github.com/spf13/cobra/@v/a0a6ae020bb3.info",
        // Build metadata other than `+incompatible` is not canonical.
        "/github.com/spf13/cobra/@v/v1.8.0+meta.info",
    ] {
        let plan = plan(&go, target).unwrap();
        assert_eq!(plan.class, METADATA, "{target}");
        assert_eq!(urls(&plan), [format!("{PROXY}{target}")]);
        assert!(go.compressible(&plan), "{target}");
    }
    let ttl = cache("metadata_ttl = '1m'");
    assert_eq!(
        plan(&ttl, "/example.com/m/@v/list").unwrap().class,
        Class::Mutable {
            ttl: Duration::from_mins(1)
        }
    );
}

#[test]
fn case_encoding_is_decoded_once_and_sent_as_the_go_command_sends_it() {
    let go = cache("");
    // The go command writes `!` as `%21` (url.PathEscape); both spellings are one object.
    let escaped = plan(&go, "/github.com/%21burnt%21sushi/toml/@v/v1.3.2.mod").unwrap();
    let plain = plan(&go, "/github.com/!burnt!sushi/toml/@v/v1.3.2.mod").unwrap();
    assert_eq!(escaped, plain);
    assert_eq!(
        plain.key.as_str(),
        "/github.com/!burnt!sushi/toml/@v/v1.3.2.mod"
    );
    assert_eq!(
        urls(&plain),
        [format!(
            "{PROXY}/github.com/%21burnt%21sushi/toml/@v/v1.3.2.mod"
        )]
    );
    assert_eq!(plain.group.as_deref(), Some("github.com/BurntSushi/toml"));
    // A version with uppercase letters: `v1.0.0-RC1`.
    let rc = plan(&go, "/example.com/m/@v/v1.0.0-%21r%21c1.zip").unwrap();
    assert_eq!(rc.class, Class::Immutable);
    assert_eq!(rc.key.as_str(), "/example.com/m/@v/v1.0.0-!r!c1.zip");
    // A query with a space and a `+` (kept as the go command keeps it).
    let query = plan(&go, "/example.com/m/@v/my%20branch+x.info").unwrap();
    assert_eq!(query.key.as_str(), "/example.com/m/@v/my branch+x.info");
    assert_eq!(
        urls(&query),
        [format!("{PROXY}/example.com/m/@v/my%20branch+x.info")]
    );
}

#[test]
fn what_the_go_command_never_asks_is_404_without_asking_upstream() {
    let go = cache("");
    for target in [
        // Not canonical: the go command fetches `.mod` and `.zip` by canonical version only,
        // and proxy.golang.org answers these 404 ("unrecognized version").
        "/github.com/spf13/cobra/@v/main.mod",
        "/github.com/spf13/cobra/@v/v1.8.zip",
        "/github.com/spf13/cobra/@v/v01.8.0.zip",
        "/github.com/spf13/cobra/@v/v1.8.0-01.zip",
        // Raw uppercase (proxy.golang.org: "invalid escaped module path"), bad escapes.
        "/github.com/BurntSushi/toml/@v/list",
        "/github.com/!Burnt/toml/@v/list",
        "/github.com/burnt!/@v/list",
        "/example.com/m/@v/V1.0.0.info",
        "/example.com/m/@v/v1.0.0!.info",
        // Not module paths.
        "/sumdbx/@v/list",
        "/example/m/@v/list",
        "/-example.com/m/@v/list",
        "/example.com//m/@v/list",
        "/example.com/./m/@v/list",
        "/example.com/../m/@v/list",
        "/example.com/.m/@v/list",
        "/example.com/m./@v/list",
        "/example.com/m%2Fn/@v/list",
        "/example.com/m n/@v/list",
        "/example.com/m%00/@v/list",
        "/example.com/m%zz/@v/list",
        "/example.com/m%c3%a9/@v/list",
        // Not paths of the protocol.
        "/",
        "/robots.txt",
        "/example.com/m",
        "/example.com/m/@v/",
        "/example.com/m/@v/v1.0.0",
        "/example.com/m/@v/v1.0.0.ziphash",
        "/example.com/m/@v/v1.0.0.info/x",
        "/example.com/m/@v/.info",
        "/example.com/m/@v/..info",
        "/example.com/m/@latest/x",
        "/example.com/m/@v/list/",
    ] {
        assert!(
            matches!(plan(&go, target), Err(Error::NotFound)),
            "{target}: {:?}",
            plan(&go, target)
        );
    }
}

#[test]
fn the_query_is_ignored_and_writes_are_refused() {
    let go = cache("");
    let with = plan(&go, "/example.com/m/@v/list?go-get=1").unwrap();
    assert_eq!(with, plan(&go, "/example.com/m/@v/list").unwrap());
    let head = go
        .classify(&request(Method::Head, "/example.com/m/@v/v1.0.0.zip"))
        .unwrap();
    assert_eq!(head.class, Class::Immutable);
    for method in [Method::Post, Method::Put] {
        assert!(matches!(
            go.classify(&request(method, "/example.com/m/@v/v1.0.0.zip")),
            Err(Error::Unsupported(_))
        ));
    }
}

#[test]
fn the_checksum_database_is_proxied_and_supported_is_answered_here() {
    let go = cache("");
    let supported = plan(&go, "/sumdb/sum.golang.org/supported").unwrap();
    assert_eq!(supported.class, Class::Synthesised);
    assert_eq!(supported.upstreams, []);
    let document = go
        .synthesise(&request(Method::Get, "/sumdb/sum.golang.org/supported"))
        .unwrap();
    assert!(document.body.is_empty());

    let latest = plan(&go, "/sumdb/sum.golang.org/latest").unwrap();
    assert_eq!(latest.class, METADATA);
    assert_eq!(urls(&latest), [format!("{SUM}/latest")]);
    assert!(go.compressible(&latest));

    let lookup = plan(
        &go,
        "/sumdb/sum.golang.org/lookup/github.com/%21burnt%21sushi/toml@v1.3.2",
    )
    .unwrap();
    assert_eq!(lookup.class, Class::Immutable);
    assert_eq!(
        lookup.key.as_str(),
        "/sumdb/sum.golang.org/lookup/github.com/!burnt!sushi/toml@v1.3.2"
    );
    assert_eq!(
        urls(&lookup),
        [format!(
            "{SUM}/lookup/github.com/%21burnt%21sushi/toml@v1.3.2"
        )]
    );
    assert_eq!(lookup.group.as_deref(), Some("github.com/BurntSushi/toml"));
    assert!(go.compressible(&lookup));

    for tile in [
        "tile/8/0/000",
        "tile/8/1/000.p/5",
        "tile/8/0/x283/060",
        "tile/8/0/x001/x234/567.p/255",
        "tile/8/data/x283/059",
        "tile/8/2/004",
    ] {
        let plan = plan(&go, &format!("/sumdb/sum.golang.org/{tile}")).unwrap();
        assert_eq!(plan.class, Class::Immutable, "{tile}");
        assert_eq!(urls(&plan), [format!("{SUM}/{tile}")]);
        assert_eq!(plan.group.as_deref(), Some("sumdb/sum.golang.org"));
        assert!(!go.compressible(&plan), "{tile}");
    }
}

#[test]
fn only_a_configured_database_and_its_own_paths_are_served() {
    let go = cache("");
    for target in [
        "/sumdb/sum.golang.org",
        "/sumdb/sum.golang.org/",
        "/sumdb/sum.golang.org/supported/x",
        "/sumdb/other.example/supported",
        "/sumdb/sum.golang.org.evil/supported",
        // A lookup of a version that is not canonical (sum.golang.org answers 400).
        "/sumdb/sum.golang.org/lookup/github.com/spf13/cobra@v1.8",
        "/sumdb/sum.golang.org/lookup/github.com/spf13/cobra",
        "/sumdb/sum.golang.org/lookup/github.com/Spf13/cobra@v1.8.0",
        // Tiles in any spelling but their own.
        "/sumdb/sum.golang.org/tile/8/0/00",
        "/sumdb/sum.golang.org/tile/8/0/0000",
        "/sumdb/sum.golang.org/tile/8/0/x000/001",
        "/sumdb/sum.golang.org/tile/8/0/283/060",
        "/sumdb/sum.golang.org/tile/08/0/000",
        "/sumdb/sum.golang.org/tile/0/0/000",
        "/sumdb/sum.golang.org/tile/31/0/000",
        "/sumdb/sum.golang.org/tile/8/64/000",
        "/sumdb/sum.golang.org/tile/8/0/000.p/256",
        "/sumdb/sum.golang.org/tile/8/0/000.p/0",
        "/sumdb/sum.golang.org/tile/8/0/000.p/05",
        "/sumdb/sum.golang.org/tile/8/0/000.p",
        "/sumdb/sum.golang.org/tile/8/0",
        "/sumdb/sum.golang.org/tile/8/0/000/",
    ] {
        assert!(
            matches!(plan(&go, target), Err(Error::NotFound)),
            "{target}: {:?}",
            plan(&go, target)
        );
    }
    let none = cache("sumdb = {}");
    assert!(matches!(
        plan(&none, "/sumdb/sum.golang.org/supported"),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        none.synthesise(&request(Method::Get, "/sumdb/sum.golang.org/supported")),
        Err(Error::NotFound)
    ));
}

#[test]
fn several_databases_with_paths_in_their_names_and_mirrors() {
    let go = cache(
        r#"
        upstream = ["https://goproxy.example/go/", "https://mirror.example"]
        [sumdb]
        "sum.golang.org" = "https://sum.golang.google.cn"
        "sumdb.example.com" = "https://sumdb.example.com"
        "sumdb.example.com/inner" = ["https://a.example/db", "https://b.example/db"]
        "#,
    );
    assert_eq!(
        urls(&plan(&go, "/example.com/m/@v/list").unwrap()),
        [
            "https://goproxy.example/go/example.com/m/@v/list",
            "https://mirror.example/example.com/m/@v/list"
        ]
    );
    assert_eq!(
        urls(&plan(&go, "/sumdb/sum.golang.org/tile/8/0/000").unwrap()),
        ["https://sum.golang.google.cn/tile/8/0/000"]
    );
    // The longest name the path starts with.
    let inner = plan(&go, "/sumdb/sumdb.example.com/inner/latest").unwrap();
    assert_eq!(inner.key.as_str(), "/sumdb/sumdb.example.com/inner/latest");
    assert_eq!(
        urls(&inner),
        ["https://a.example/db/latest", "https://b.example/db/latest"]
    );
    let outer = plan(&go, "/sumdb/sumdb.example.com/tile/8/0/000").unwrap();
    assert_eq!(urls(&outer), ["https://sumdb.example.com/tile/8/0/000"]);
    assert!(!go.compressible(&outer));
    let inner_tile = plan(&go, "/sumdb/sumdb.example.com/inner/tile/8/0/000").unwrap();
    assert!(!go.compressible(&inner_tile));
}

#[test]
fn zips_are_never_coded_and_everything_else_may_be() {
    let go = cache("");
    let zip = plan(&go, "/example.com/m/@v/v1.0.0.zip").unwrap();
    assert!(!go.compressible(&zip));
    for target in [
        "/example.com/m/@v/v1.0.0.info",
        "/example.com/m/@v/v1.0.0.mod",
        // A query whose name ends in `.zip` is still an info document.
        "/example.com/m/@v/x.zip.info",
    ] {
        assert!(go.compressible(&plan(&go, target).unwrap()), "{target}");
    }
}

#[test]
fn an_etag_naming_the_bodys_sha256_is_checked() {
    let go = cache("");
    let plan = plan(&go, "/github.com/spf13/cobra/@v/v1.8.0.mod").unwrap();
    let answer = |fields: &[(&str, &str)]| {
        let mut headers = Headers::new();
        for (name, value) in fields {
            headers.append(name, *value);
        }
        headers
    };
    let quoted = format!("\"{COBRA_MOD_SHA256}\"");
    assert_eq!(
        go.answer_checksums(&plan, &answer(&[("etag", &quoted)])),
        [Checksum::from_hex(COBRA_MOD_SHA256).unwrap()]
    );
    let identity = answer(&[("etag", &quoted), ("content-encoding", "identity")]);
    assert_eq!(go.answer_checksums(&plan, &identity).len(), 1);
    for fields in [
        // A coded body's ETag may name either form.
        vec![("etag", quoted.as_str()), ("content-encoding", "gzip")],
        // Weak, unquoted, or another length (goproxy.cn's is 32 digits; a SHA-1 is 40).
        vec![("etag", &format!("W/{quoted}"))],
        vec![("etag", COBRA_MOD_SHA256)],
        vec![("etag", "\"8a43e03a2c7fa945e4e75df55ad0b2ac\"")],
        vec![("etag", "\"31a6e1717665b9fb4646a906d52abae65a7eefbc\"")],
        vec![("etag", &format!("\"{}\"", "z".repeat(64)))],
        vec![],
    ] {
        assert!(
            go.answer_checksums(&plan, &answer(&fields)).is_empty(),
            "{fields:?}"
        );
    }
    let off = cache("etag_sha256 = false");
    assert_eq!(
        off.answer_checksums(&plan, &answer(&[("etag", &quoted)])),
        []
    );
}

#[test]
fn negative_answers_are_remembered_for_a_minute() {
    assert_eq!(cache("").negative_ttl(), Duration::from_mins(1));
    assert_eq!(
        cache("negative_ttl = '5s'").negative_ttl(),
        Duration::from_secs(5)
    );
}

#[test]
fn canonical_versions_as_golang_org_x_mod_has_them() {
    for v in [
        "v0.0.0",
        "v1.2.3",
        "v10.20.30",
        "v1.0.0-rc.1",
        "v1.0.0-RC1",
        "v1.0.0-0",
        "v1.0.0-alpha-beta.x-y",
        "v0.0.0-20191109021931-daa7c04131f5",
        "v1.2.4-0.20191109021931-daa7c04131f5",
        "v2.0.0+incompatible",
        "v2.0.0-rc1+incompatible",
    ] {
        assert!(is_canonical(v), "{v}");
    }
    for v in [
        "",
        "v",
        "1.2.3",
        "v1",
        "v1.2",
        "v1.2.3.4",
        "v01.2.3",
        "v1.02.3",
        "v1.2.03",
        "v1.2.3-",
        "v1.2.3-01",
        "v1.2.3-a..b",
        "v1.2.3-a_b",
        "v1.2.3+build",
        "v1.2.3+incompatible.x",
        "v1.2.3+",
        "V1.2.3",
        "v1.2.3 ",
        "main",
        "latest",
    ] {
        assert!(!is_canonical(v), "{v}");
    }
}

#[test]
fn proxy_golang_orgs_storage_is_a_redirect_host_for_it_alone() {
    let go = cache("");
    // A toolchain's zip: proxy.golang.org answers 302 to storage.googleapis.com.
    let zip = plan(
        &go,
        "/golang.org/toolchain/@v/v0.0.1-go1.27.4.linux-amd64.zip",
    )
    .unwrap();
    assert_eq!(
        go.redirect_hosts(&zip.upstreams[0]),
        ["storage.googleapis.com"]
    );
    let latest = plan(&go, "/sumdb/sum.golang.org/latest").unwrap();
    assert_eq!(go.redirect_hosts(&latest.upstreams[0]), [] as [String; 0]);
    let other = cache("upstream = 'https://goproxy.example'");
    let zip = plan(&other, "/example.com/m/@v/v1.0.0.zip").unwrap();
    assert_eq!(other.redirect_hosts(&zip.upstreams[0]), [] as [String; 0]);
}

#[test]
fn versions_for_a_denylist_carry_their_leading_v() {
    let go = cache("");
    assert_eq!(go.version_name("1.2.3"), "v1.2.3");
    assert_eq!(go.version_name("v1.2.3"), "v1.2.3");
    assert_eq!(
        go.version_name("v0.0.0-20240101000000-abcdefabcdef"),
        "v0.0.0-20240101000000-abcdefabcdef"
    );
}
