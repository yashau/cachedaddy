//! `classify` and `rewrite`.

use std::time::Duration;

use cachedaddy_api::{
    Algorithm, Bytes, Class, Document, Error, Headers, Method, Plan, Protocol as _, Request,
};
use serde_json::Value;

use crate::{Composer, ComposerConfig};

const BASE: &str = "http://cache.example.org/composer";
const SHA: &str = "1f5f55bb4a9a230ff6d8a4ceccea31d10b0142ac";

fn composer(text: &str) -> Composer {
    Composer::new(toml::from_str::<ComposerConfig>(text).unwrap())
}

fn request(method: Method, target: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut headers = Headers::new();
    headers.append("user-agent", "Composer/2.11.3");
    headers.append("authorization", "Bearer client-token");
    headers.append("accept", "application/json");
    Request {
        method,
        path: path.to_owned(),
        query,
        headers,
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn get(composer: &Composer, target: &str) -> Result<Plan, Error> {
    composer.classify(&request(Method::Get, target))
}

fn url(plan: &Plan) -> &str {
    assert_eq!(plan.upstreams.len(), 1);
    &plan.upstreams[0].url
}

const TEN_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(10),
};

#[test]
fn metadata_is_mutable_rewritten_compressible_and_grouped_by_package() {
    let composer = composer("");
    let plan = get(&composer, "/packages.json").unwrap();
    assert_eq!(plan.key.as_str(), "/packages.json");
    assert_eq!(plan.class, TEN_MINUTES);
    assert!(plan.rewrite);
    assert_eq!(url(&plan), "https://repo.packagist.org/packages.json");
    assert!(composer.compressible(&plan));
    for (path, name) in [
        ("/p2/monolog/monolog.json", "monolog/monolog"),
        ("/p2/monolog/monolog~dev.json", "monolog/monolog"),
        ("/p2/symfony/polyfill-php80.json", "symfony/polyfill-php80"),
        ("/p2/a.b/c_d-e.json", "a.b/c_d-e"),
    ] {
        let plan = get(&composer, path).unwrap();
        assert_eq!(plan.key.as_str(), path);
        assert_eq!(plan.class, TEN_MINUTES);
        assert!(plan.rewrite, "{path}");
        assert_eq!(plan.group.as_deref(), Some(name));
        assert_eq!(url(&plan), format!("https://repo.packagist.org{path}"));
        assert!(composer.compressible(&plan));
        assert!(plan.upstreams[0].headers.get("authorization").is_none());
    }
    let plan = get(&composer, "/lists/all/summary.json").unwrap();
    assert!(!plan.rewrite);
    assert_eq!(plan.class, TEN_MINUTES);
    assert_eq!(
        url(&plan),
        "https://repo.packagist.org/lists/all/summary.json"
    );
    let custom = crate::Composer::new(
        toml::from_str::<ComposerConfig>(
            "upstream = 'https://repo.example.org/sub/'\nmetadata_ttl = '2m'",
        )
        .unwrap(),
    );
    let plan = get(&custom, "/p2/a/b.json").unwrap();
    assert_eq!(url(&plan), "https://repo.example.org/sub/p2/a/b.json");
    assert_eq!(
        plan.class,
        Class::Mutable {
            ttl: Duration::from_mins(2)
        }
    );
}

#[test]
fn paths_of_no_shape_the_cache_serves_are_404() {
    let composer = composer("");
    for path in [
        "/",
        "/packages.json.gz",
        "/p2/monolog.json",
        "/p2/Monolog/monolog.json",
        "/p2/monolog/monolog",
        "/p2/a/b/c.json",
        "/p2/-a/b.json",
        "/p2/a/b-.json",
        "/p/monolog/monolog$abc.json",
        "/lists/all.json",
        "/lists/a/b/c.json",
        "/packages/monolog/monolog.json",
        "/providers/x.json",
        "/dists/monolog/monolog/github/Seldaek/monolog/abc.zip",
        "/dists/monolog/monolog/github/Seldaek/monolog/{SHA}",
        "/dists/monolog/monolog/github/../monolog/{SHA}.zip",
        "/dists/monolog/monolog/svn/x/y/z",
        "/dists/monolog/monolog/url/-/https/gitlab.com/a.zip",
        "/dists/Monolog/monolog/github/Seldaek/monolog/{SHA}.zip",
    ] {
        let path = path.replace("{SHA}", SHA);
        assert!(
            matches!(get(&composer, &path), Err(Error::NotFound)),
            "{path}"
        );
    }
}

#[test]
fn a_github_dist_is_immutable_from_codeload_by_commit() {
    let composer = composer("");
    let path = format!("/dists/monolog/monolog/github/Seldaek/monolog/{SHA}.zip");
    let plan = get(&composer, &path).unwrap();
    assert_eq!(plan.class, Class::Immutable);
    assert!(!plan.rewrite);
    assert!(!composer.compressible(&plan));
    assert_eq!(
        url(&plan),
        format!("https://codeload.github.com/Seldaek/monolog/legacy.zip/{SHA}")
    );
    assert_eq!(
        plan.key.as_str(),
        format!("/dists/github/seldaek/monolog/{SHA}")
    );
    assert_eq!(plan.group.as_deref(), Some("monolog/monolog"));
    assert_eq!(
        composer.request_checksums(&request(Method::Get, &path), &plan),
        []
    );
    // Another package of the same repository, or another spelling, is the same archive.
    let other = format!(
        "/dists/seld/fork/github/seldaek/MONOLOG/{}.zip",
        SHA.to_uppercase()
    );
    assert_eq!(get(&composer, &other).unwrap().key, plan.key);
}

#[test]
fn a_dist_on_an_allowed_host_is_verified_by_its_shasum_in_its_key() {
    let composer = composer("dist_hosts = ['gitlab.com', 'dl.example.org:8443']");
    let shasum = "0123456789abcdef0123456789abcdef01234567";
    let path = format!(
        "/dists/a/b/url/{}/https/gitlab.com/api/v4/projects/a%2Fb/repository/archive.zip",
        shasum.to_uppercase()
    );
    // GitLab's project id `a%2Fb` is one segment upstream: an encoded `/` is refused.
    assert!(matches!(get(&composer, &path), Err(Error::Invalid(_))));
    let path = format!(
        "/dists/a/b/url/{shasum}/https/gitlab.com/api/v4/projects/12/repository/archive.zip"
    );
    let request = request(Method::Get, &format!("{path}?sha={SHA}"));
    let plan = composer.classify(&request).unwrap();
    assert_eq!(plan.class, Class::Immutable);
    assert_eq!(
        url(&plan),
        format!("https://gitlab.com/api/v4/projects/12/repository/archive.zip?sha={SHA}")
    );
    assert_eq!(
        plan.key.as_str(),
        format!(
            "/dists/url/{shasum}/https/gitlab.com/api/v4/projects/12/repository/archive.zip?sha={SHA}"
        )
    );
    let checksums = composer.request_checksums(&request, &plan);
    assert_eq!(checksums.len(), 1);
    assert_eq!(checksums[0].algorithm, Algorithm::Sha1);
    let plan = get(
        &composer,
        "/dists/a/b/url/-/http/dl.example.org%3A8443/x/b-1.0.tgz",
    )
    .unwrap();
    assert_eq!(url(&plan), "http://dl.example.org:8443/x/b-1.0.tgz");
    assert_eq!(
        plan.key.as_str(),
        "/dists/url/-/http/dl.example.org:8443/x/b-1.0.tgz"
    );
    for path in [
        "/dists/a/b/url/-/https/bitbucket.org/o/r/get/x.zip",
        "/dists/a/b/url/-/ftp/gitlab.com/x.zip",
        "/dists/a/b/url/xyz/https/gitlab.com/x.zip",
    ] {
        assert!(
            matches!(get(&composer, path), Err(Error::NotFound)),
            "{path}"
        );
    }
    for path in [
        "/dists/a/b/url/-/https/gitlab.com/a/../x.zip",
        "/dists/a/b/url/-/https/gitlab.com/a/%2e%2E/x.zip",
        "/dists/a/b/url/-/https/gitlab.com/a%5cb/x.zip",
    ] {
        assert!(
            matches!(get(&composer, path), Err(Error::Invalid(_))),
            "{path}"
        );
    }
}

#[test]
fn online_endpoints_pass_through_to_the_api_or_are_refused() {
    let composer = composer("");
    for (method, target, upstream) in [
        (
            Method::Get,
            "/search.json?q=monolog&type=",
            "https://packagist.org/search.json?q=monolog&type=",
        ),
        (
            Method::Get,
            "/packages/list.json?filter=a*",
            "https://packagist.org/packages/list.json?filter=a*",
        ),
        (
            Method::Get,
            "/providers/psr/log-implementation.json",
            "https://packagist.org/providers/psr/log-implementation.json",
        ),
        (
            Method::Post,
            "/downloads/",
            "https://packagist.org/downloads/",
        ),
        (
            Method::Post,
            "/api/security-advisories/",
            "https://packagist.org/api/security-advisories/",
        ),
    ] {
        let mut request = request(method, target);
        request
            .headers
            .append("content-type", "application/x-www-form-urlencoded");
        let plan = composer.classify(&request).unwrap();
        assert_eq!(plan.class, Class::PassThrough, "{target}");
        assert_eq!(url(&plan), upstream);
        assert_eq!(plan.upstreams[0].method, method);
        let headers = &plan.upstreams[0].headers;
        assert_eq!(
            headers.get("content-type"),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(headers.get("authorization"), None);
    }
    // Writes and wrong methods.
    for (method, target) in [
        (Method::Post, "/packages.json"),
        (Method::Put, "/p2/a/b.json"),
        (Method::Post, "/search.json"),
        (Method::Get, "/downloads/"),
        (
            Method::Post,
            "/dists/monolog/monolog/github/Seldaek/monolog/x.zip",
        ),
    ] {
        let result = composer.classify(&request(method, target));
        assert!(
            matches!(result, Err(Error::Unsupported(_) | Error::NotFound)),
            "{target}"
        );
    }
    assert!(matches!(
        composer.classify(&request(Method::Post, "/packages.json")),
        Err(Error::Unsupported(_))
    ));
    let refuse = crate::Composer::new(toml::from_str("online = 'refuse'").unwrap());
    for target in [
        "/search.json?q=a",
        "/packages/list.json",
        "/providers/a/b.json",
    ] {
        assert!(
            matches!(get(&refuse, target), Err(Error::NotFound)),
            "{target}"
        );
    }
    let other = crate::Composer::new(toml::from_str("upstream = 'https://r.example.org'").unwrap());
    assert!(matches!(
        get(&other, "/search.json?q=a"),
        Err(Error::NotFound)
    ));
}

/// Packagist's `packages.json`, as served on 2026-11-29.
const ROOT: &str = r#"{"packages":[],"notify-batch":"https:\/\/packagist.org\/downloads\/","providers-url":"\/p\/%package%$%hash%.json","metadata-url":"https:\/\/repo.packagist.org\/p2\/%package%.json","metadata-changes-url":"https:\/\/packagist.org\/metadata\/changes.json","search":"https:\/\/packagist.org\/search.json?q=%query%&type=%type%","list":"https:\/\/packagist.org\/packages\/list.json","security-advisories":{"metadata":true,"api-url":"https:\/\/packagist.org\/api\/security-advisories\/"},"providers-api":"https:\/\/packagist.org\/providers\/%package%.json","warning":"Support for Composer 1 has been shutdown","warning-versions":"<1.999","providers":[],"filter":{"metadata":true,"lists":{"malware":{"enabled":true}},"summary-url":"https:\/\/repo.packagist.org\/lists\/all\/summary.json"},"mirrors":[{"dist-url":"https://m.example/%package%/%reference%.%type%","preferred":true}]}"#;

fn rewrite(composer: &Composer, path: &str, body: &str) -> Result<Value, Error> {
    let mut headers = Headers::new();
    headers.append("content-type", "text/plain");
    headers.append("last-modified", "Thu, 21 May 2026 08:42:02 GMT");
    let document = composer.rewrite(
        &request(Method::Get, path),
        Document {
            headers,
            body: Bytes::from(body.to_owned()),
        },
    )?;
    assert_eq!(
        document.headers.get("content-type"),
        Some("application/json")
    );
    assert_eq!(
        document.headers.get("last-modified"),
        Some("Thu, 21 May 2026 08:42:02 GMT")
    );
    Ok(serde_json::from_slice(&document.body).unwrap())
}

#[test]
fn packages_json_names_the_cache_for_everything_composer_reads() {
    let root = rewrite(&composer(""), "/packages.json", ROOT).unwrap();
    assert_eq!(root["metadata-url"], format!("{BASE}/p2/%package%.json"));
    assert_eq!(root["notify-batch"], format!("{BASE}/downloads/"));
    assert_eq!(
        root["search"],
        format!("{BASE}/search.json?q=%query%&type=%type%")
    );
    assert_eq!(root["list"], format!("{BASE}/packages/list.json"));
    assert_eq!(
        root["providers-api"],
        format!("{BASE}/providers/%package%.json")
    );
    assert_eq!(
        root["security-advisories"]["api-url"],
        format!("{BASE}/api/security-advisories/")
    );
    assert_eq!(root["security-advisories"]["metadata"], true);
    assert_eq!(
        root["filter"]["summary-url"],
        format!("{BASE}/lists/all/summary.json")
    );
    assert_eq!(root["filter"]["lists"]["malware"]["enabled"], true);
    for dropped in ["mirrors", "providers-url", "metadata-changes-url"] {
        assert!(root.get(dropped).is_none(), "{dropped}");
    }
    assert_eq!(root["packages"], Value::Array(Vec::new()));
    assert_eq!(root["warning-versions"], "<1.999");
    assert!(root.get("available-package-patterns").is_none());
    // Every URL left names the cache.
    let text = root.to_string();
    assert!(!text.contains("packagist.org"), "{text}");
}

#[test]
fn refused_online_endpoints_are_left_out_and_composer_stays_valid() {
    let root = rewrite(&composer("online = 'refuse'"), "/packages.json", ROOT).unwrap();
    for key in ["notify-batch", "search", "list", "providers-api"] {
        assert!(root.get(key).is_none(), "{key}");
    }
    assert!(root["security-advisories"].get("api-url").is_none());
    assert_eq!(root["security-advisories"]["metadata"], true);
    // Composer refuses advisories without an api-url unless a package list is given.
    assert_eq!(
        root["available-package-patterns"],
        serde_json::json!(["*/*"])
    );
    let text = root.to_string();
    assert!(!text.contains("packagist.org"), "{text}");
}

#[test]
fn a_root_file_that_is_not_metadata_v2_is_refused() {
    let composer = composer("");
    for body in [
        "[]",
        "<html>",
        r#"{"packages":{}}"#,
        r#"{"metadata-url":1}"#,
    ] {
        assert!(
            matches!(
                rewrite(&composer, "/packages.json", body),
                Err(Error::Invalid(_))
            ),
            "{body}"
        );
    }
}

#[test]
fn metadata_dists_name_the_cache_only_where_the_cache_serves_them() {
    let body = format!(
        r#"{{"minified":"composer/2.0","packages":{{"monolog/monolog":[{{"name":"monolog/monolog","version":"3.13.0","source":{{"url":"https://github.com/Seldaek/monolog.git","type":"git","reference":"{SHA}"}},"dist":{{"url":"https://api.github.com/repos/Seldaek/monolog/zipball/{SHA}","type":"zip","shasum":"","reference":"{SHA}"}}}},{{"version":"3.12.0","dist":{{"url":"https://api.github.com/repos/Seldaek/monolog/zipball/main","type":"zip"}}}},{{"version":"3.11.0","dist":{{"url":"https://gitlab.com/api/v4/projects/1/repository/archive.zip?sha={SHA}","type":"zip","shasum":"0123456789ABCDEF0123456789abcdef01234567"}}}},{{"version":"3.10.0","dist":{{"url":"https://example.net/m.zip","type":"zip"}}}}]}},"security-advisories":[]}}"#
    );
    let packagist = rewrite(&composer(""), "/p2/monolog/monolog.json", &body).unwrap();
    let versions = &packagist["packages"]["monolog/monolog"];
    assert_eq!(
        versions[0]["dist"]["url"],
        format!("{BASE}/dists/monolog/monolog/github/Seldaek/monolog/{SHA}.zip")
    );
    assert_eq!(
        versions[0]["source"]["url"],
        "https://github.com/Seldaek/monolog.git"
    );
    // Not by commit, or on a host not allowed: left as it is, so Composer fetches it itself.
    assert_eq!(
        versions[1]["dist"]["url"],
        "https://api.github.com/repos/Seldaek/monolog/zipball/main"
    );
    assert_eq!(
        versions[2]["dist"]["url"],
        format!("https://gitlab.com/api/v4/projects/1/repository/archive.zip?sha={SHA}")
    );
    assert_eq!(versions[3]["dist"]["url"], "https://example.net/m.zip");
    let gitlab = composer("dist_hosts = ['gitlab.com']");
    let allowed = rewrite(&gitlab, "/p2/monolog/monolog~dev.json", &body).unwrap();
    let link = allowed["packages"]["monolog/monolog"][2]["dist"]["url"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        link,
        format!(
            "{BASE}/dists/monolog/monolog/url/0123456789abcdef0123456789abcdef01234567/https/gitlab.com/api/v4/projects/1/repository/archive.zip?sha={SHA}"
        )
    );
    // Every link the cache writes, it serves.
    for version in allowed["packages"]["monolog/monolog"].as_array().unwrap() {
        let url = version["dist"]["url"].as_str().unwrap();
        if let Some(target) = url.strip_prefix(BASE) {
            let plan = get(&gitlab, target).unwrap();
            assert_eq!(plan.class, Class::Immutable, "{url}");
        }
    }
    assert!(matches!(
        rewrite(&gitlab, "/p2/monolog/monolog.json", "{"),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn an_older_metadata_file_is_not_taken() {
    let composer = composer("");
    let plan = get(&composer, "/p2/a/b.json").unwrap();
    assert_eq!(composer.kept_headers(&plan), ["last-modified"]);
    let at = |date: &str| {
        let mut headers = Headers::new();
        headers.append("last-modified", date);
        headers
    };
    let new = at("Mon, 16 Nov 2026 10:45:39 GMT");
    let old = at("Mon, 16 Nov 2026 10:45:38 GMT");
    assert!(composer.older(&plan, &new, &old));
    assert!(!composer.older(&plan, &old, &new));
    assert!(!composer.older(&plan, &new, &new));
    assert!(!composer.older(&plan, &new, &Headers::new()));
    assert!(!composer.older(&plan, &new, &at("garbage")));
    let dist = get(&composer, &format!("/dists/a/b/github/o/r/{SHA}.zip")).unwrap();
    assert!(!composer.older(&dist, &new, &old));
    assert_eq!(composer.kept_headers(&dist), [""; 0]);
}

#[test]
fn the_negative_ttl_is_configurable() {
    assert_eq!(composer("").negative_ttl(), Duration::from_mins(1));
    assert_eq!(
        composer("negative_ttl = '5s'").negative_ttl(),
        Duration::from_secs(5)
    );
}
