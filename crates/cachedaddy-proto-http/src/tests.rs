//! `classify` and the presets.

use std::time::Duration;

use cachedaddy_api::{
    Bytes, Class, Document, Error, Headers, Method, Plan, Protocol as _, Request, UpstreamRequest,
};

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
rewrite_links = false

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
rewrite_links = false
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
github_api = "https://api.github.com"
github_api_ttl = "1h"
rewrite_links = false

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
    // A tagged asset is planned from its release's JSON; its plan from there is immutable.
    let target = "/jdx/mise/releases/download/v2026.11.14/install.sh";
    assert_eq!(plan(&http, target).unwrap().class, Class::Dependent);
    let download = http.unresolved(&request(Method::Get, target)).unwrap();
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
        Class::Dependent
    );
    // Without the preset's API, a tagged asset is planned from nothing.
    let plain = cache(
        r#"
        preset = "github-releases"
        github_api = false
        "#,
    );
    assert_eq!(
        plan(&plain, "/o/r/releases/download/v1/x").unwrap().class,
        Class::Immutable
    );
    assert!(is_not_found(&plan(
        &plain,
        "/-/api/repos/o/r/releases/tags/v1"
    )));
}

#[test]
fn a_printed_preset_reads_back_the_same() {
    for preset in [
        "codeload",
        "mise-versions",
        "github-releases",
        "github-api",
        "homebrew-api",
        "go-vulndb",
    ] {
        let printed = expansion(preset);
        let config: HttpConfig = toml::from_str(&printed).unwrap();
        assert_eq!(toml::to_string(&config).unwrap(), printed, "{preset}");
    }
}

// ---------------------------------------------------------------------------------------------
// GitHub: tagged assets verified against their release's JSON, and the API's listings.

const HEX: &str = "31c0befe386fbd8d02e51c19870e04548008a2024d67fd99a4af5680c8d4ad18";

fn release_json(assets: &str) -> Document {
    Document {
        headers: Headers::new(),
        body: Bytes::from(format!(r#"{{"tag_name":"v1.0","assets":{assets}}}"#)),
    }
}

#[test]
fn a_tagged_asset_depends_on_its_release_json_from_the_api() {
    let http = cache("preset = 'github-releases'");
    let asset = request(
        Method::Get,
        "/cli/cli/releases/download/v1.0/gh%20cli.tar.gz",
    );
    assert_eq!(http.classify(&asset).unwrap().class, Class::Dependent);
    assert_eq!(
        http.classify(&request(Method::Head, &asset.path))
            .unwrap()
            .class,
        Class::Dependent
    );
    let json = http.dependency(&asset).unwrap();
    assert_eq!(json, "/-/api/repos/cli/cli/releases/tags/v1.0");

    // The JSON: mutable for the API's TTL, from the API, asked the same way every time.
    let json_plan = plan(&http, &json).unwrap();
    assert_eq!(
        json_plan.class,
        Class::Mutable {
            ttl: Duration::from_hours(1)
        }
    );
    assert_eq!(
        urls(&json_plan),
        ["https://api.github.com/repos/cli/cli/releases/tags/v1.0"]
    );
    let fields = &json_plan.upstreams[0].headers;
    assert_eq!(fields.get("accept"), Some("application/vnd.github+json"));
    assert_eq!(fields.get("x-github-api-version"), Some("2022-11-28"));
    assert_eq!(fields.get("cookie"), None);
    assert_eq!(json_plan.group.as_deref(), Some("cli/cli"));
    // A query is neither kept nor sent; other API shapes below the prefix are not served.
    assert_eq!(
        plan(&http, &format!("{json}?x=1")).unwrap().key.as_str(),
        json
    );
    for other in [
        "/-/api/repos/cli/cli/releases/latest",
        "/-/api/repos/cli/cli",
        "/-/api/user",
    ] {
        assert!(is_not_found(&plan(&http, other)), "{other} was served");
    }

    // Resolved: the asset by its decoded name, verified by the digest the JSON gives it.
    let resolved = http
        .resolve(
            &asset,
            release_json(&format!(
                r#"[{{"name":"other","digest":"sha256:{}"}},{{"name":"gh cli.tar.gz","digest":"sha256:{HEX}"}}]"#,
                "0".repeat(64)
            )),
        )
        .unwrap();
    assert_eq!(resolved.class, Class::Immutable);
    assert_eq!(
        resolved.expected_digest.map(|d| d.to_string()).as_deref(),
        Some(HEX)
    );
    assert_eq!(
        urls(&resolved),
        ["https://github.com/cli/cli/releases/download/v1.0/gh%20cli.tar.gz"]
    );
    // No digest (an asset older than GitHub's digests), no such asset, or no JSON: unverified.
    for assets in [
        r#"[{"name":"gh cli.tar.gz","digest":null}]"#,
        r#"[{"name":"another.tar.gz","digest":"sha256:00"}]"#,
        "not json",
    ] {
        let resolved = http.resolve(&asset, release_json(assets)).unwrap();
        assert_eq!(resolved.class, Class::Immutable, "{assets}");
        assert_eq!(resolved.expected_digest, None, "{assets}");
    }
    let unresolved = http.unresolved(&asset).unwrap();
    assert_eq!(
        (unresolved.class, unresolved.expected_digest),
        (Class::Immutable, None)
    );
}

#[test]
fn only_tagged_assets_depend_on_a_release_json() {
    let http = cache("preset = 'github-releases'");
    assert_eq!(
        plan(&http, "/o/r/releases/latest/download/x.zip")
            .unwrap()
            .class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    // A tag holding a `/` is not verified: its JSON's path would need an encoded `/`.
    assert_eq!(
        plan(&http, "/o/r/releases/download/release/v1/x.zip")
            .unwrap()
            .class,
        Class::Immutable
    );
}

#[test]
fn the_token_goes_to_the_api_alone() {
    let http = cache("preset = 'github-releases'");
    let to = |url: &str| UpstreamRequest {
        method: Method::Get,
        url: url.to_owned(),
        headers: Headers::new(),
    };
    assert!(http.upstream_credentials(&to("https://api.github.com/repos/o/r/releases/tags/v1")));
    for url in [
        "https://github.com/o/r/releases/download/v1/x",
        "https://api.github.com.example.org/repos/o/r",
        "https://release-assets.githubusercontent.com/x",
    ] {
        assert!(!http.upstream_credentials(&to(url)), "{url}");
    }
    // A cache without `github_api` sends them to its upstreams as always.
    let api = cache("preset = 'github-api'");
    assert!(api.upstream_credentials(&to("https://api.github.com/repos/o/r/releases")));
    let plain = cache(RELEASES);
    assert!(plain.upstream_credentials(&to("https://dl.example.org/mirror/releases/v1/x")));
}

#[test]
fn release_downloads_follow_github_to_its_asset_storage() {
    let upstream = UpstreamRequest {
        method: Method::Get,
        url: "https://github.com/o/r/releases/download/v1/x.tar.gz".to_owned(),
        headers: Headers::new(),
    };
    // Without `fetch.redirect_hosts`: the preset names the host its downloads redirect to.
    assert_eq!(
        cache("preset = 'github-releases'").redirect_hosts(&upstream),
        ["release-assets.githubusercontent.com"]
    );
    assert_eq!(
        cache("preset = 'github-api'").redirect_hosts(&upstream),
        [] as [&str; 0]
    );
}

#[test]
fn a_refused_release_json_is_remembered_and_nothing_else_is() {
    let http = cache("preset = 'github-releases'");
    let json = plan(&http, "/-/api/repos/o/r/releases/tags/v1").unwrap();
    for status in [401, 403] {
        let refusal = http.upstream_refused(&json, status).unwrap();
        assert_eq!(refusal.status, 403);
        assert!(
            refusal.message.contains("rate limited"),
            "{}",
            refusal.message
        );
    }
    let latest = plan(&http, "/o/r/releases/latest/download/x").unwrap();
    assert_eq!(http.upstream_refused(&latest, 403), None);
}

#[test]
fn a_release_json_ttl_needs_the_api() {
    let config: HttpConfig = toml::from_str(
        "preset = 'github-releases'\ngithub_api = 'https://ghe.example.org/api/v3'\ngithub_api_ttl = '10m'",
    )
    .unwrap();
    let http = Http::new(config);
    let json = plan(&http, "/-/api/repos/o/r/releases/tags/v1").unwrap();
    assert_eq!(
        urls(&json),
        ["https://ghe.example.org/api/v3/repos/o/r/releases/tags/v1"]
    );
    assert_eq!(
        json.class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    for text in [
        "preset = 'github-releases'\ngithub_api = false\ngithub_api_ttl = '10m'",
        "upstream = 'https://example.org'\npaths = ['/**']\ngithub_api_ttl = '10m'",
        "preset = 'github-releases'\ngithub_api_ttl = '0s'",
        "preset = 'github-releases'\ngithub_api = true",
        "preset = 'github-releases'\ngithub_api = 'api.github.com'",
    ] {
        assert!(
            toml::from_str::<HttpConfig>(text).is_err(),
            "{text:?} was accepted"
        );
    }
}

#[test]
fn github_api_expands_to_the_release_and_tag_listings() {
    assert_eq!(
        expansion("github-api"),
        r#"preset = "github-api"
upstream = ["https://api.github.com"]
paths = ["/repos/*/*/releases", "/repos/*/*/releases/latest", "/repos/*/*/releases/tags/*", "/repos/*/*/tags", "/repositories/*/releases", "/repositories/*/tags"]
deny_paths = []
class = "mutable"
ttl = "5m"
negative_ttl = "1m"
query = "key"
group = 3
rewrite_links = true
rules = []
"#
    );
    let http = cache("preset = 'github-api'");
    for target in [
        "/repos/cli/cli/releases?per_page=100",
        "/repos/cli/cli/releases/latest",
        "/repos/cli/cli/releases/tags/v2.60.0",
        "/repos/cli/cli/tags?per_page=100",
        "/repositories/212613049/releases?per_page=100&page=2",
        "/repositories/212613049/tags?page=3",
    ] {
        let plan = plan(&http, target).unwrap();
        assert_eq!(
            plan.class,
            Class::Mutable {
                ttl: Duration::from_mins(5)
            },
            "{target}"
        );
        assert!(plan.rewrite, "{target}");
        assert_eq!(plan.key.as_str(), target);
        assert_eq!(urls(&plan), [format!("https://api.github.com{target}")]);
        // No client field reaches the API: the core adds the cache's token alone.
        assert!(
            plan.upstreams[0].headers.iter().next().is_none(),
            "{target}"
        );
    }
    assert_eq!(
        plan(&http, "/repos/cli/cli/releases")
            .unwrap()
            .group
            .as_deref(),
        Some("repos/cli/cli")
    );
    for other in [
        "/user",
        "/repos/cli/cli",
        "/repos/cli/cli/releases/123",
        "/repos/cli/cli/releases/assets/1",
        "/repos/cli/cli/releases/tags/release/v1",
        "/repos/cli/cli/git/refs/tags",
        "/repos/cli/cli/commits",
        "/graphql",
        "/search/repositories",
    ] {
        assert!(is_not_found(&plan(&http, other)), "{other} was served");
    }
    assert!(matches!(
        http.classify(&request(Method::Post, "/repos/cli/cli/releases")),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn a_listing_keeps_its_body_and_points_its_link_at_the_cache() {
    let http = cache("preset = 'github-api'");
    assert_eq!(http.stored_fields(), ["link"]);
    let mut headers = Headers::new();
    headers.append("content-type", "application/json; charset=utf-8");
    headers.append(
        "link",
        "<https://api.github.com/repositories/1/releases?page=2>; rel=\"next\", <https://api.github.com/repositories/1/releases?page=9>; rel=\"last\"",
    );
    let mut request = request(Method::Get, "/repos/o/r/releases");
    request.base_url = "http://cache.example.org:8080/gh-api".to_owned();
    let body = Bytes::from_static(b"[{\"url\":\"https://api.github.com/repos/o/r/releases/1\"}]");
    let rewritten = http
        .rewrite(
            &request,
            Document {
                headers,
                body: body.clone(),
            },
        )
        .unwrap();
    assert_eq!(rewritten.body, body, "the body is upstream's");
    assert_eq!(
        rewritten.headers.get("content-type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(
        rewritten.headers.get("link"),
        Some(
            "<http://cache.example.org:8080/gh-api/repositories/1/releases?page=2>; rel=\"next\", <http://cache.example.org:8080/gh-api/repositories/1/releases?page=9>; rel=\"last\""
        )
    );
    // Other caches neither rewrite nor keep the field.
    let plain = cache(RELEASES);
    assert_eq!(plain.stored_fields(), &[] as &[&str]);
    assert!(!plan(&plain, "/index.json").unwrap().rewrite);
}

// ---------------------------------------------------------------------------------------------
// Homebrew's JSON API.

#[test]
fn homebrew_api_expands_to_the_json_api() {
    assert_eq!(
        expansion("homebrew-api"),
        r#"preset = "homebrew-api"
upstream = ["https://formulae.brew.sh/api"]
paths = ["/*.jws.json", "/formula.json", "/cask.json", "/internal/*.json", "/formula/*.json", "/cask/*.json"]
deny_paths = []
class = "mutable"
ttl = "5m"
negative_ttl = "1m"
query = "key"
group = 1
rewrite_links = false
rules = []
"#
    );
}

#[test]
fn homebrew_api_serves_brews_files_untouched_and_nothing_else() {
    let http = cache("preset = 'homebrew-api'");
    for (path, group) in [
        // What brew 7 reads, signed.
        ("/internal/packages.x86_64_linux.jws.json", "internal"),
        ("/internal/packages.arm64_tahoe.jws.json", "internal"),
        // What brew 4 read, signed.
        ("/formula.jws.json", "formula.jws.json"),
        ("/cask.jws.json", "cask.jws.json"),
        (
            "/formula_tap_migrations.jws.json",
            "formula_tap_migrations.jws.json",
        ),
        (
            "/cask_tap_migrations.jws.json",
            "cask_tap_migrations.jws.json",
        ),
        // The documented unsigned listings and one package's metadata.
        ("/formula.json", "formula.json"),
        ("/cask.json", "cask.json"),
        ("/formula/jq.json", "formula"),
        ("/formula/openssl@3.json", "formula"),
        ("/cask/firefox.json", "cask"),
    ] {
        let plan = plan(&http, path).unwrap();
        assert_eq!(
            plan.class,
            Class::Mutable {
                ttl: Duration::from_mins(5)
            },
            "{path}"
        );
        assert_eq!(urls(&plan), [format!("https://formulae.brew.sh/api{path}")]);
        assert_eq!(plan.key.as_str(), path);
        assert_eq!(plan.group.as_deref(), Some(group), "{path}");
        // A signed document is served as upstream sent it: no rewrite, no expected digest.
        assert!(!plan.rewrite, "{path}");
        assert_eq!(plan.expected_digest, None, "{path}");
        assert!(
            plan.upstreams[0].headers.iter().next().is_none(),
            "{path}: no client field goes upstream"
        );
        // JSON, stored and served with a content coding.
        assert!(http.compressible(&plan), "{path}");
    }
    for other in [
        "/",
        "/openapi.json",
        "/analytics/install/30d.json",
        "/formula/jq.rb",
        "/internal/packages.x86_64_linux.jws.json/x",
        "/v2/homebrew/core/jq/manifests/1.8.1",
    ] {
        assert!(is_not_found(&plan(&http, other)), "{other} was served");
    }
    assert!(matches!(
        http.classify(&request(Method::Post, "/formula.jws.json")),
        Err(Error::Unsupported(_))
    ));
}

// ---------------------------------------------------------------------------------------------
// The Go vulnerability database.

#[test]
fn go_vulndb_expands_to_short_indexes_and_hourly_reports() {
    assert_eq!(
        expansion("go-vulndb"),
        r#"preset = "go-vulndb"
upstream = ["https://vuln.go.dev"]
paths = ["/index/*.json", "/index/*.json.gz", "/ID/*.json", "/ID/*.json.gz", "/vulndb.zip"]
deny_paths = []
class = "mutable"
ttl = "5m"
negative_ttl = "1m"
query = "key"
group = 1
rewrite_links = false

[[rules]]
path = "/ID/**"
class = "mutable"
ttl = "1h"

[[rules]]
path = "/vulndb.zip"
class = "mutable"
ttl = "1h"
"#
    );
}

#[test]
fn go_vulndb_serves_the_databases_files_as_sent_and_nothing_else() {
    let http = cache("preset = 'go-vulndb'");
    let (index, report) = (Duration::from_mins(5), Duration::from_hours(1));
    for (path, ttl, group, coded) in [
        // What govulncheck reads over HTTP: the gzipped forms, never re-coded.
        ("/index/db.json.gz", index, "index", false),
        ("/index/modules.json.gz", index, "index", false),
        ("/ID/GO-2022-0191.json.gz", report, "ID", false),
        // The plain forms the API also documents, and the bulk download.
        ("/index/db.json", index, "index", true),
        ("/index/vulns.json", index, "index", true),
        ("/index/vulns.json.gz", index, "index", false),
        ("/ID/GO-2022-0191.json", report, "ID", true),
        ("/vulndb.zip", report, "vulndb.zip", false),
    ] {
        for method in [Method::Get, Method::Head] {
            let plan = http.classify(&request(method, path)).unwrap();
            assert_eq!(plan.class, Class::Mutable { ttl }, "{path}");
            assert_eq!(urls(&plan), [format!("https://vuln.go.dev{path}")]);
            assert_eq!(plan.group.as_deref(), Some(group), "{path}");
            assert!(!plan.rewrite && plan.expected_digest.is_none(), "{path}");
            assert_eq!(http.compressible(&plan), coded, "{path}");
        }
    }
    for other in [
        "/",
        "/index.json",
        "/ID/index.json/x",
        "/ID/GO-2022-0191.yaml",
        "/golang.org/x/text.json",
        "/aliases.json",
        "/index/modules.json.br",
    ] {
        assert!(is_not_found(&plan(&http, other)), "{other} was served");
    }
}

#[test]
fn the_github_api_spends_its_anonymous_hourly_limit() {
    let http = cache("preset = 'github-api'");
    let upstream = |url: &str| UpstreamRequest {
        method: Method::Get,
        url: url.to_owned(),
        headers: Headers::new(),
    };
    let budget = http
        .upstream_budget(&upstream("https://api.github.com/repos/cli/cli/releases"))
        .unwrap();
    assert_eq!(budget.scope, "github-api");
    assert_eq!(budget.requests, Some((60, Duration::from_hours(1))));
    // Not another host, nor one that merely starts with the API's name.
    assert_eq!(
        http.upstream_budget(&upstream("https://github.com/cli/cli/releases")),
        None
    );
    assert_eq!(
        http.upstream_budget(&upstream("https://api.github.com.example.org/x")),
        None
    );
}

mod julia;
mod playwright;
