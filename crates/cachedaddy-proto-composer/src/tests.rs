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
fn metadata_is_mutable_compressible_and_grouped_by_package() {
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
        // Served as upstream sent it: one entry for every alias of the cache.
        assert!(!plan.rewrite, "{path}");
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
        // Dist mirror requests: `<vendor>/<name>/<version>/<reference>.<type>`, or without
        // the version.
        "/dists/monolog/{SHA}.zip",
        "/dists/monolog/monolog/{SHA_UPPER}.zip",
        "/dists/monolog/monolog/xyz.zip",
        "/dists/monolog/monolog/{SHA}",
        "/dists/Monolog/monolog/{SHA}.zip",
        "/dists/monolog/monolog/{SHA}.ZIP",
        "/dists/monolog/monolog/3.0.0.0/{SHA}",
        "/dists/monolog/monolog/3.0.0.0/.zip",
        "/dists/monolog/monolog/3.0.0.0/{SHA}.",
        "/dists/monolog/monolog/3.0.0.0/{SHA_UPPER}.zip",
        "/dists/monolog/monolog/3.0.0.0/xyz.zip",
        "/dists/monolog/monolog/3.0.0.0/{SHA}.ZIP",
        "/dists/monolog/monolog/../{SHA}.zip",
        "/dists/monolog/monolog//{SHA}.zip",
        "/dists/Monolog/monolog/3.0.0.0/{SHA}.zip",
        "/dists/monolog/monolog/3.0.0.0/x/{SHA}.zip",
        "/dists/monolog/monolog/github/Seldaek/monolog/{SHA}.zip",
    ] {
        let path = path
            .replace("{SHA_UPPER}", &SHA.to_uppercase())
            .replace("{SHA}", SHA);
        assert!(
            matches!(get(&composer, &path), Err(Error::NotFound)),
            "{path}"
        );
    }
}

/// A dist mirror request for `version` with `reference`, as Composer builds it from the
/// cache's `dist-url`.
fn mirror(version: &str, reference: &str) -> Request {
    request(
        Method::Get,
        &format!("/dists/monolog/monolog/{version}/{reference}.zip"),
    )
}

#[test]
fn a_mirror_request_is_planned_from_its_packages_metadata() {
    let composer = composer("");
    let request = mirror("3.9.0.0", SHA);
    let plan = composer.classify(&request).unwrap();
    assert_eq!(plan.class, Class::Dependent);
    assert_eq!(plan.upstreams, []);
    assert_eq!(plan.group.as_deref(), Some("monolog/monolog"));
    assert_eq!(
        composer.dependency(&request).unwrap(),
        "/p2/monolog/monolog.json"
    );
    // Dev versions are in `~dev.json`: branches, normalized or hashed (a `/` in the name).
    for version in [
        "dev-main",
        "3.x-dev",
        "3.9999999.9999999.9999999-dev",
        "0123456789abcdef0123456789abcdef",
    ] {
        assert_eq!(
            composer.dependency(&mirror(version, SHA)).unwrap(),
            "/p2/monolog/monolog~dev.json",
            "{version}"
        );
    }
    for version in ["1.0.0.0", "2.0.0.0-beta1", "20250101", "1.0.0.0-RC2"] {
        assert_eq!(
            composer.dependency(&mirror(version, SHA)).unwrap(),
            "/p2/monolog/monolog.json",
            "{version}"
        );
    }
    // The dependency is a metadata file the cache serves, cached.
    let metadata = get(&composer, "/p2/monolog/monolog~dev.json").unwrap();
    assert_eq!(metadata.class, TEN_MINUTES);
    // Any other request depends on nothing.
    assert!(matches!(
        composer.dependency(&request_for("/p2/monolog/monolog.json")),
        Err(Error::NotFound)
    ));
}

fn request_for(path: &str) -> Request {
    request(Method::Get, path)
}

/// A minified metadata file of monolog/monolog: a GitHub archive by commit, one not by commit,
/// one on GitLab with a SHA-1, one on another host, and a tarball.
fn metadata() -> Document {
    let body = format!(
        r#"{{"minified":"composer/2.0","packages":{{"monolog/monolog":[{{"name":"monolog/monolog","version":"3.9.0","version_normalized":"3.9.0.0","source":{{"url":"https://github.com/Seldaek/monolog.git","type":"git","reference":"{SHA}"}},"dist":{{"url":"https://api.github.com/repos/Seldaek/monolog/zipball/{SHA}","type":"zip","shasum":"","reference":"{SHA}"}}}},{{"version":"3.8.0","dist":{{"url":"https://api.github.com/repos/Seldaek/monolog/zipball/main","type":"zip","reference":"aaaa"}}}},{{"version":"3.7.0","dist":{{"url":"https://gitlab.com/api/v4/projects/vendor%2Fproject/repository/archive.zip?sha=bbbb","type":"zip","shasum":"0123456789ABCDEF0123456789abcdef01234567","reference":"bbbb"}}}},{{"version":"3.6.0","dist":{{"url":"https://example.net/m.zip","type":"zip","reference":"cccc"}}}},{{"version":"3.5.0","dist":{{"url":"https://gitlab.com/m.tar","type":"tar","reference":"dddd"}}}},{{"version":"3.4.0","dist":{{"url":"http://u:p@dl.example.org:8443/m.zip","type":"zip","reference":"eeee"}}}}]}},"security-advisories":[]}}"#
    );
    Document {
        headers: Headers::new(),
        body: Bytes::from(body),
    }
}

#[test]
fn a_github_archive_is_fetched_from_codeload_by_commit() {
    let composer = composer("");
    let request = mirror("3.9.0.0", SHA);
    let plan = composer.resolve(&request, metadata()).unwrap();
    assert_eq!(plan.class, Class::Immutable);
    assert!(!plan.rewrite);
    assert!(!composer.compressible(&plan));
    assert_eq!(
        url(&plan),
        format!("https://codeload.github.com/Seldaek/monolog/legacy.zip/{SHA}")
    );
    // Without the package: packages built from one repository share it; lowercase, as GitHub's
    // names are case-insensitive.
    assert_eq!(
        plan.key.as_str(),
        format!("/dists/github/seldaek/monolog/{SHA}")
    );
    assert_eq!(plan.group.as_deref(), Some("monolog/monolog"));
    assert_eq!(composer.request_checksums(&request, &plan), []);
    // The version in the path only picks the file: the reference names the archive.
    let other = composer
        .resolve(&mirror("dev-main", SHA), metadata())
        .unwrap();
    assert_eq!(other.key, plan.key);
    let custom =
        crate::Composer::new(toml::from_str("codeload = 'https://codeload.example.org/'").unwrap());
    assert_eq!(
        url(&custom.resolve(&request, metadata()).unwrap()),
        format!("https://codeload.example.org/Seldaek/monolog/legacy.zip/{SHA}")
    );
}

#[test]
fn an_archive_the_cache_does_not_serve_is_404_so_composer_takes_its_own_url() {
    let composer = composer("");
    for (reference, why) in [
        ("ffff", "no version has the reference"),
        ("aaaa", "a GitHub archive by branch, not by commit"),
        ("bbbb", "a host not in dist_hosts"),
        ("cccc", "a host not in dist_hosts"),
    ] {
        assert!(
            matches!(
                composer.resolve(&mirror("1.0.0.0", reference), metadata()),
                Err(Error::NotFound)
            ),
            "{why}"
        );
    }
    let gitlab = crate::Composer::new(
        toml::from_str("dist_hosts = ['gitlab.com', 'dl.example.org:8443']").unwrap(),
    );
    // Another type than the one asked for.
    assert!(matches!(
        gitlab.resolve(&mirror("3.5.0.0", "dddd"), metadata()),
        Err(Error::NotFound)
    ));
    // A URL with credentials in it.
    assert!(matches!(
        gitlab.resolve(&mirror("3.4.0.0", "eeee"), metadata()),
        Err(Error::NotFound)
    ));
    // Not a metadata file: 502 in the core.
    let garbage = Document {
        headers: Headers::new(),
        body: Bytes::from_static(b"<html>"),
    };
    assert!(matches!(
        composer.resolve(&mirror("1.0.0.0", SHA), garbage),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn an_archive_on_an_allowed_host_is_verified_by_its_shasum_in_its_key() {
    let composer = composer("dist_hosts = ['gitlab.com']");
    let request = mirror("3.7.0.0", "bbbb");
    let plan = composer.resolve(&request, metadata()).unwrap();
    assert_eq!(plan.class, Class::Immutable);
    assert_eq!(
        url(&plan),
        "https://gitlab.com/api/v4/projects/vendor%2Fproject/repository/archive.zip?sha=bbbb"
    );
    assert_eq!(
        plan.key.as_str(),
        "/dists/url/0123456789abcdef0123456789abcdef01234567/https/gitlab.com/api/v4/projects/vendor%2Fproject/repository/archive.zip?sha=bbbb"
    );
    let checksums = composer.request_checksums(&request, &plan);
    assert_eq!(checksums.len(), 1);
    assert_eq!(checksums[0].algorithm, Algorithm::Sha1);
    // Without a shasum: kept unverified, under `-`.
    let tar = crate::Composer::new(toml::from_str("dist_hosts = ['gitlab.com']").unwrap());
    let request = request_for("/dists/monolog/monolog/3.5.0.0/dddd.tar");
    let plan = tar.resolve(&request, metadata()).unwrap();
    assert_eq!(plan.key.as_str(), "/dists/url/-/https/gitlab.com/m.tar");
    assert_eq!(tar.request_checksums(&request, &plan), []);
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
    // The cache is the preferred dist mirror, in place of upstream's.
    assert_eq!(
        root["mirrors"],
        serde_json::json!([{
            "dist-url": format!("{BASE}/dists/%package%/%version%/%reference%.%type%"),
            "preferred": true,
        }])
    );
    for dropped in ["providers-url", "metadata-changes-url"] {
        assert!(root.get(dropped).is_none(), "{dropped}");
    }
    assert_eq!(root["packages"], Value::Array(Vec::new()));
    assert_eq!(root["warning-versions"], "<1.999");
    assert!(root.get("available-package-patterns").is_none());
    // Every URL left names the cache.
    let text = root.to_string();
    assert!(!text.contains("packagist.org"), "{text}");
    assert!(!text.contains("m.example"), "{text}");
    // Every mirror request Composer makes from it, the cache plans.
    let template = root["mirrors"][0]["dist-url"].as_str().unwrap();
    let target = template
        .strip_prefix(BASE)
        .unwrap()
        .replace("%package%", "monolog/monolog")
        .replace("%version%", "3.9.0.0")
        .replace("%reference%", SHA)
        .replace("%type%", "zip");
    assert_eq!(get(&composer(""), &target).unwrap().class, Class::Dependent);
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
fn package_metadata_is_never_rewritten() {
    let composer = composer("");
    let result = composer.rewrite(
        &request(Method::Get, "/p2/monolog/monolog.json"),
        metadata(),
    );
    assert!(matches!(result, Err(Error::Invalid(_))));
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
    let dist = composer
        .resolve(&mirror("3.9.0.0", SHA), metadata())
        .unwrap();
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

#[test]
fn packagist_is_asked_at_most_ten_at_once() {
    let budget = |url: &str| {
        composer("").upstream_budget(&cachedaddy_api::UpstreamRequest {
            method: Method::Get,
            url: url.to_owned(),
            headers: Headers::new(),
        })
    };
    for url in [
        "https://repo.packagist.org/p2/monolog/monolog.json",
        "https://packagist.org/search.json?q=monolog",
    ] {
        let budget = budget(url).unwrap();
        assert_eq!(budget.scope, "packagist", "{url}");
        assert_eq!((budget.requests, budget.concurrent), (None, Some(10)));
    }
    // A dist archive on GitHub, or another Composer repository, is not Packagist's.
    assert_eq!(
        budget(&format!("https://codeload.github.com/x/y/legacy.zip/{SHA}")),
        None
    );
    assert_eq!(budget("https://repo.example.org/p2/a/b.json"), None);
}

/// A dist request without a version, as a lock written through a mirror whose template is
/// `<base>/dists/%package%/%reference%.%type%` makes it.
fn unversioned(reference: &str, kind: &str) -> Request {
    request_for(&format!("/dists/monolog/monolog/{reference}.{kind}"))
}

#[test]
fn a_dist_request_without_a_version_is_looked_up_in_releases_then_branches() {
    let composer = composer("");
    let request = unversioned(SHA, "zip");
    let plan = composer.classify(&request).unwrap();
    assert_eq!(plan.class, Class::Dependent);
    assert_eq!(plan.upstreams, []);
    assert_eq!(plan.group.as_deref(), Some("monolog/monolog"));
    assert!(composer.resolves_to_path(&request));
    assert_eq!(
        composer.dependency(&request).unwrap(),
        "/p2/monolog/monolog.json"
    );
    assert_eq!(
        composer.fallback_dependency(&request).as_deref(),
        Some("/p2/monolog/monolog~dev.json")
    );
    // A mirror request names its file and is planned from it, alone.
    let versioned = mirror("3.9.0.0", SHA);
    assert!(!composer.resolves_to_path(&versioned));
    assert_eq!(composer.fallback_dependency(&versioned), None);
    assert_eq!(
        composer.fallback_dependency(&request_for("/p2/monolog/monolog.json")),
        None
    );
    // Judged as the mirror request it is served as, not by its own path.
    assert_eq!(composer.aged(&request, &plan), None);
}

#[test]
fn a_dist_request_without_a_version_is_served_as_the_mirror_request_for_its_version() {
    let composer = composer("");
    assert_eq!(
        composer
            .resolve_path(&unversioned(SHA, "zip"), metadata())
            .unwrap(),
        format!("/dists/monolog/monolog/3.9.0.0/{SHA}.zip")
    );
    // A version without a `version_normalized` is named by its `version`.
    assert_eq!(
        composer
            .resolve_path(&unversioned("dddd", "tar"), metadata())
            .unwrap(),
        "/dists/monolog/monolog/3.5.0/dddd.tar"
    );
    // A branch: its normalized version, hashed with MD5 when it holds a `/`, as Composer fills
    // `%version%`; either is a dev version, looked up in `~dev.json`.
    let branches = |version: &str| Document {
        headers: Headers::new(),
        body: Bytes::from(format!(
            r#"{{"minified":"composer/2.0","packages":{{"monolog/monolog":[{{"version":"dev-feature/x","version_normalized":"{version}","dist":{{"url":"https://api.github.com/repos/Seldaek/monolog/zipball/{SHA}","type":"zip","reference":"{SHA}"}}}}]}}}}"#
        )),
    };
    for (version, served) in [
        ("dev-feature/x", "c59df8ffc3722ccf3e45eda9c4e4bf20"),
        ("dev-main", "dev-main"),
    ] {
        let path = composer
            .resolve_path(&unversioned(SHA, "zip"), branches(version))
            .unwrap();
        assert_eq!(path, format!("/dists/monolog/monolog/{served}/{SHA}.zip"));
        assert_eq!(
            composer.dependency(&request_for(&path)).unwrap(),
            "/p2/monolog/monolog~dev.json"
        );
    }
    // No version has the reference, or not of that type: not found, so the core looks in the
    // next file, then answers 404.
    for (reference, kind) in [("ffff", "zip"), ("dddd", "zip")] {
        assert!(
            matches!(
                composer.resolve_path(&unversioned(reference, kind), metadata()),
                Err(Error::NotFound)
            ),
            "{reference}.{kind}"
        );
    }
    let garbage = Document {
        headers: Headers::new(),
        body: Bytes::from_static(b"<html>"),
    };
    assert!(matches!(
        composer.resolve_path(&unversioned(SHA, "zip"), garbage),
        Err(Error::Invalid(_))
    ));
}
