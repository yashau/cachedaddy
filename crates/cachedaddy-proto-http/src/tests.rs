//! `classify` and the presets.

use std::time::Duration;

use cachedaddy_api::{Bytes, Class, Error, Headers, Method, Plan, Protocol as _, Request};

use crate::{Http, HttpConfig};

fn cache(text: &str) -> Http {
    Http::new(toml::from_str::<HttpConfig>(text).unwrap())
}

fn request(method: Method, target: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    // Fields a client may send; none of them may shape what is fetched for everyone.
    let mut headers = Headers::new();
    headers.append("accept", "application/json");
    headers.append("cookie", "session=1");
    Request {
        method,
        path: path.to_owned(),
        query,
        headers,
        base_url: "https://cache.example.org".to_owned(),
        body: Bytes::new(),
    }
}

fn plan(http: &Http, target: &str) -> Result<Plan, Error> {
    http.classify(&request(Method::Get, target))
}

fn urls(plan: &Plan) -> Vec<&str> {
    plan.upstreams.iter().map(|u| u.url.as_str()).collect()
}

const RELEASES: &str = r#"
    upstream = ["https://dl.example.org/mirror/", "https://backup.example.org"]
    paths = ["/releases/**", "/index.json"]
    deny_paths = ["/releases/private/**"]
    ttl = "3m"
    group = 2
    rules = [
        { path = "/releases/latest/**", class = "mutable", ttl = "1m" },
        { path = "/releases/*/*.sig", class = "pass-through" },
        { path = "/releases/**", class = "immutable" },
    ]
"#;

fn is_not_found(result: &Result<Plan, Error>) -> bool {
    matches!(result, Err(Error::NotFound))
}

fn is_invalid(result: &Result<Plan, Error>) -> bool {
    matches!(result, Err(Error::Invalid(_)))
}

#[test]
fn paths_outside_the_allowlist_or_on_the_denylist_are_not_found() {
    let http = cache(RELEASES);
    assert!(plan(&http, "/releases/v1/tool.tar.gz").is_ok());
    assert!(plan(&http, "/index.json").is_ok());
    for path in [
        "/",
        "/other",
        "/index.json/x",
        "/releasesx/v1",
        "/releases/private/key",
        "/releases/private/a/b",
    ] {
        assert!(is_not_found(&plan(&http, path)), "{path} was served");
    }
    // The denylist matches the normal path, so an escape or a doubled slash does not get past it.
    assert!(is_not_found(&plan(&http, "/releases//private/key")));
    assert!(is_not_found(&plan(&http, "/releases/priv%61te/key")));
}

#[test]
fn the_first_matching_rule_picks_the_class_and_the_rest_get_the_default() {
    let http = cache(RELEASES);
    assert_eq!(
        plan(&http, "/releases/latest/tool.tar.gz").unwrap().class,
        Class::Mutable {
            ttl: Duration::from_mins(1)
        }
    );
    assert_eq!(
        plan(&http, "/releases/v1/tool.sig").unwrap().class,
        Class::PassThrough
    );
    assert_eq!(
        plan(&http, "/releases/v1/tool.tar.gz").unwrap().class,
        Class::Immutable
    );
    // No rule: the cache's class (mutable by default) with the cache's ttl.
    assert_eq!(
        plan(&http, "/index.json").unwrap().class,
        Class::Mutable {
            ttl: Duration::from_mins(3)
        }
    );
    let immutable = cache("upstream = 'https://example.org'\npaths = ['/**']\nclass = 'immutable'");
    assert_eq!(plan(&immutable, "/x").unwrap().class, Class::Immutable);
}

#[test]
fn only_mutable_json_and_text_documents_are_compressible() {
    let http = cache(
        r#"
        upstream = "https://dl.example.org"
        paths = ["/**"]
        rules = [{ path = "/pinned/**", class = "immutable" }]
    "#,
    );
    for (target, compressible) in [
        ("/index.json", true),
        ("/data/node.toml", true),
        ("/data/github/jdx/mise/releases.JSON", true),
        ("/repodata.json?v=2", true),
        ("/notes.txt", true),
        ("/feed.xml", true),
        ("/data/python-index.gz", false),
        ("/tool.tar.gz", false),
        ("/releases/latest/download/kubectl", false),
        ("/data/.json", false),
        ("/json", false),
        ("/pinned/index.json", false),
    ] {
        let plan = plan(&http, target).unwrap();
        assert_eq!(http.compressible(&plan), compressible, "{target}");
    }
}

#[test]
fn the_key_is_the_normal_path_and_each_upstream_gets_it() {
    let http = cache(RELEASES);
    let plan = plan(&http, "/releases//v1/tool%2dx.tar.gz").unwrap();
    assert_eq!(plan.key.as_str(), "/releases/v1/tool-x.tar.gz");
    assert_eq!(
        urls(&plan),
        [
            "https://dl.example.org/mirror/releases/v1/tool-x.tar.gz",
            "https://backup.example.org/releases/v1/tool-x.tar.gz"
        ]
    );
    assert!(plan.upstreams.iter().all(|u| u.method == Method::Get));
    assert!(
        plan.upstreams
            .iter()
            .all(|u| u.headers.iter().next().is_none()),
        "no client field is sent upstream"
    );
    assert_eq!(plan.expected_digest, None);
    assert!(!plan.rewrite);
}

#[test]
fn a_head_is_fetched_with_get_unless_it_passes_through() {
    let http = cache(RELEASES);
    let head = http
        .classify(&request(Method::Head, "/releases/v1/tool.tar.gz"))
        .unwrap();
    assert_eq!(head.upstreams[0].method, Method::Get);
    assert_eq!(
        head.key,
        plan(&http, "/releases/v1/tool.tar.gz").unwrap().key
    );
    let pass = http
        .classify(&request(Method::Head, "/releases/v1/tool.sig"))
        .unwrap();
    assert_eq!(pass.upstreams[0].method, Method::Head);
}

#[test]
fn only_get_and_head_are_served() {
    let http = cache(RELEASES);
    for method in [Method::Post, Method::Put] {
        let result = http.classify(&request(method, "/releases/v1/tool.tar.gz"));
        assert!(
            matches!(result, Err(Error::Unsupported(_))),
            "{method:?}: {result:?}"
        );
    }
}

#[test]
fn traversal_and_encoded_slashes_are_refused_before_the_allowlist() {
    let http = cache(RELEASES);
    for path in [
        "/releases/../private/key",
        "/releases/%2e%2e/index.json",
        "/releases/v1%2Ftool",
        "/releases/v1%5ctool",
        "/releases/v1\\tool",
    ] {
        assert!(is_invalid(&plan(&http, path)), "{path} was not refused");
    }
}

#[test]
fn the_query_is_keyed_stripped_or_refused() {
    let key = cache("upstream = 'https://example.org'\npaths = ['/**']");
    let plan_a = plan(&key, "/list?page=2").unwrap();
    assert_eq!(plan_a.key.as_str(), "/list?page=2");
    assert_eq!(urls(&plan_a), ["https://example.org/list?page=2"]);
    assert_ne!(plan(&key, "/list?page=3").unwrap().key, plan_a.key);
    assert_eq!(plan(&key, "/list?").unwrap().key.as_str(), "/list");

    let strip = cache("upstream = 'https://example.org'\npaths = ['/**']\nquery = 'strip'");
    let stripped = plan(&strip, "/list?page=2").unwrap();
    assert_eq!(stripped.key.as_str(), "/list");
    assert_eq!(urls(&stripped), ["https://example.org/list"]);

    let refuse = cache("upstream = 'https://example.org'\npaths = ['/**']\nquery = 'refuse'");
    assert!(is_invalid(&plan(&refuse, "/list?page=2")));
    assert_eq!(plan(&refuse, "/list").unwrap().key.as_str(), "/list");
}

#[test]
fn the_query_does_not_affect_matching() {
    let http = cache(RELEASES);
    assert_eq!(
        plan(&http, "/releases/latest/x?y=1").unwrap().class,
        Class::Mutable {
            ttl: Duration::from_mins(1)
        }
    );
    assert!(is_not_found(&plan(&http, "/other?/releases/x")));
}

#[test]
fn the_group_is_the_leading_segments() {
    let http = cache(RELEASES);
    let group = |path| plan(&http, path).unwrap().group;
    assert_eq!(
        group("/releases/v1/tool.tar.gz").as_deref(),
        Some("releases/v1")
    );
    assert_eq!(group("/index.json").as_deref(), Some("index.json"));
    let one = cache("upstream = 'https://example.org'\npaths = ['/**']");
    assert_eq!(plan(&one, "/a/b/c").unwrap().group.as_deref(), Some("a"));
    assert_eq!(plan(&one, "/").unwrap().group, None);
    let none = cache("upstream = 'https://example.org'\npaths = ['/**']\ngroup = 0");
    assert_eq!(plan(&none, "/a/b").unwrap().group, None);
}

#[test]
fn the_negative_ttl_is_the_cache_setting() {
    let default = cache("upstream = 'https://example.org'\npaths = ['/**']");
    assert_eq!(default.negative_ttl(), Duration::from_mins(1));
    let short = cache("upstream = 'https://example.org'\npaths = ['/**']\nnegative_ttl = '5s'");
    assert_eq!(short.negative_ttl(), Duration::from_secs(5));
}

// ---------------------------------------------------------------------------------------------
// Presets: each expansion, exactly as check-config prints it, and how it classifies.

fn expansion(preset: &str) -> String {
    let config: HttpConfig = toml::from_str(&format!("preset = '{preset}'")).unwrap();
    toml::to_string(&config).unwrap()
}

const SHA: &str = "aef66c462abe817e33aad91d97aa782a1e2ad2c7";

#[test]
fn codeload_expands_to_its_archives() {
    assert_eq!(
        expansion("codeload"),
        r#"preset = "codeload"
upstream = ["https://codeload.github.com"]
paths = ["/*/*/tar.gz/**", "/*/*/zip/**", "/*/*/legacy.tar.gz/**", "/*/*/legacy.zip/**"]
deny_paths = []
class = "mutable"
ttl = "10m"
negative_ttl = "1m"
query = "key"
group = 2

[[rules]]
path = "/*/*/tar.gz/{sha}"
class = "immutable"

[[rules]]
path = "/*/*/zip/{sha}"
class = "immutable"

[[rules]]
path = "/*/*/legacy.tar.gz/{sha}"
class = "immutable"

[[rules]]
path = "/*/*/legacy.zip/{sha}"
class = "immutable"
"#
    );
}

#[test]
fn codeload_keeps_commits_and_revalidates_branches_and_tags() {
    let http = cache("preset = 'codeload'");
    for format in ["tar.gz", "zip", "legacy.tar.gz", "legacy.zip"] {
        let by_commit = plan(&http, &format!("/github/codeql/{format}/{SHA}")).unwrap();
        assert_eq!(by_commit.class, Class::Immutable, "{format}");
        assert_eq!(
            urls(&by_commit),
            [format!(
                "https://codeload.github.com/github/codeql/{format}/{SHA}"
            )]
        );
        assert_eq!(by_commit.group.as_deref(), Some("github/codeql"));
        for reference in ["main", "refs/heads/main", "refs/tags/v1.0", &SHA[..12]] {
            assert_eq!(
                plan(&http, &format!("/github/codeql/{format}/{reference}"))
                    .unwrap()
                    .class,
                Class::Mutable {
                    ttl: Duration::from_mins(10)
                },
                "{format} {reference}"
            );
        }
    }
    for path in [
        "/github/codeql",
        "/github/codeql/tarball/main",
        "/github/tar.gz/main",
    ] {
        assert!(is_not_found(&plan(&http, path)), "{path} was served");
    }
}

#[test]
fn mise_versions_expands_to_short_lived_lists() {
    assert_eq!(
        expansion("mise-versions"),
        r#"preset = "mise-versions"
upstream = ["https://mise-versions.jdx.dev"]
paths = ["/data/**", "/api/github/**"]
deny_paths = []
class = "mutable"
ttl = "5m"
negative_ttl = "1m"
query = "key"
group = 2
rules = []
"#
    );
    let http = cache("preset = 'mise-versions'");
    for path in [
        "/data/node.toml",
        "/data/index.v1.json",
        "/data/github/jdx/mise/releases.json",
        "/api/github/repos/jdx/mise/releases",
    ] {
        let plan = plan(&http, path).unwrap();
        assert_eq!(
            plan.class,
            Class::Mutable {
                ttl: Duration::from_mins(5)
            },
            "{path}"
        );
        assert_eq!(
            urls(&plan),
            [format!("https://mise-versions.jdx.dev{path}")]
        );
    }
    assert!(is_not_found(&plan(&http, "/t")));
    assert!(is_not_found(&plan(&http, "/")));
}

#[test]
fn github_releases_expands_to_downloads_and_latest() {
    assert_eq!(
        expansion("github-releases"),
        r#"preset = "github-releases"
upstream = ["https://github.com"]
paths = ["/*/*/releases/download/**", "/*/*/releases/latest/download/**"]
deny_paths = []
class = "mutable"
ttl = "10m"
negative_ttl = "1m"
query = "key"
group = 2

[[rules]]
path = "/*/*/releases/download/**"
class = "immutable"

[[rules]]
path = "/*/*/releases/latest/download/**"
class = "mutable"
ttl = "10m"
"#
    );
    let http = cache("preset = 'github-releases'");
    let download = plan(&http, "/jdx/mise/releases/download/v2026.11.14/install.sh").unwrap();
    assert_eq!(download.class, Class::Immutable);
    assert_eq!(
        urls(&download),
        ["https://github.com/jdx/mise/releases/download/v2026.11.14/install.sh"]
    );
    assert_eq!(download.group.as_deref(), Some("jdx/mise"));
    assert_eq!(
        plan(&http, "/jdx/mise/releases/latest/download/install.sh")
            .unwrap()
            .class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    for path in [
        "/jdx/mise",
        "/jdx/mise/releases/latest",
        "/jdx/mise/releases/tag/v1",
        "/jdx/mise/archive/refs/heads/main.tar.gz",
    ] {
        assert!(is_not_found(&plan(&http, path)), "{path} was served");
    }
}

#[test]
fn keys_set_beside_a_preset_replace_its_values_whole() {
    let config: HttpConfig = toml::from_str(
        r#"
        preset = "github-releases"
        upstream = "https://ghe.example.org"
        paths = ["/*/*/releases/download/**"]
        ttl = "1m"
        "#,
    )
    .unwrap();
    assert_eq!(config.upstream[0].as_str(), "https://ghe.example.org");
    assert_eq!(config.paths.len(), 1);
    assert_eq!(config.rules.len(), 2, "the preset's rules stay");
    assert_eq!(config.group, 2);
    let http = Http::new(config);
    assert!(is_not_found(&plan(
        &http,
        "/o/r/releases/latest/download/x"
    )));
    // The preset's latest rule keeps its own ttl; the cache's `ttl` is only the default.
    assert_eq!(
        plan(&http, "/o/r/releases/download/v1/x").unwrap().class,
        Class::Immutable
    );
}

#[test]
fn a_printed_preset_reads_back_the_same() {
    for preset in ["codeload", "mise-versions", "github-releases"] {
        let printed = expansion(preset);
        let config: HttpConfig = toml::from_str(&printed).unwrap();
        assert_eq!(toml::to_string(&config).unwrap(), printed, "{preset}");
    }
}
