//! `classify` and `rewrite`.

use std::time::Duration;

use cachedaddy_api::{
    Algorithm, Bytes, Checksum, Class, Document, Error, Headers, Method, Plan, Protocol as _,
    Request,
};

use crate::{Npm, NpmConfig};

const BASE: &str = "https://npm.cache.example.org";
const CORGI: &str = "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*";

fn npm(text: &str) -> Npm {
    Npm::new(toml::from_str::<NpmConfig>(text).unwrap())
}

fn request(method: Method, target: &str, accept: Option<&str>) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut headers = Headers::new();
    if let Some(accept) = accept {
        headers.append("accept", accept);
    }
    // Fields npm sends; none may shape what is fetched for everyone.
    headers.append("npm-session", "abc");
    headers.append("authorization", "Bearer client-token");
    Request {
        method,
        path: path.to_owned(),
        query,
        headers,
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn get(npm: &Npm, target: &str) -> Result<Plan, Error> {
    npm.classify(&request(Method::Get, target, None))
}

fn url(plan: &Plan) -> &str {
    assert_eq!(plan.upstreams.len(), 1);
    &plan.upstreams[0].url
}

fn accept(plan: &Plan) -> Option<&str> {
    plan.upstreams[0].headers.get("accept")
}

const THIRTY_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(30),
};

#[test]
fn a_tarball_is_verified_against_the_integrity_pacote_sends() {
    let npm = npm("");
    let integrity = "sha512-z4PhNX7vuL3xVChQ1m2AB9Yg5AULVxXcg/SpIdNs6c5H0NE8XYXysP+DGNKHfuwvY7kxvUdBeoGlODJ6+SfaPg==";
    let mut request = request(Method::Get, "/typescript/-/typescript-5.0.0.tgz", None);
    request.headers.append("pacote-integrity", integrity);
    let plan = npm.classify(&request).unwrap();
    let checksums = npm.request_checksums(&request, &plan);
    assert_eq!(checksums, Checksum::from_sri(integrity));
    assert_eq!(checksums[0].algorithm, Algorithm::Sha512);
    // Without the field, or on a packument, none.
    let bare = request_without(&request);
    assert_eq!(npm.request_checksums(&bare, &plan), []);
    let mut packument = request_without(&request);
    packument.path = "/typescript".to_owned();
    packument.headers.append("pacote-integrity", integrity);
    let plan = npm.classify(&packument).unwrap();
    assert_eq!(npm.request_checksums(&packument, &plan), []);
}

fn request_without(request: &Request) -> Request {
    let mut headers = Headers::new();
    for (name, value) in request.headers.iter() {
        if name != "pacote-integrity" {
            headers.append(name, value);
        }
    }
    Request {
        headers,
        ..request.clone()
    }
}

#[test]
fn the_json_documents_are_compressible_and_tarballs_never() {
    let npm = npm("");
    for (target, compressible) in [
        ("/typescript", true),
        ("/@types%2fnode", true),
        ("/typescript/5.0.0", true),
        ("/-/package/typescript/dist-tags", true),
        ("/-/npm/v1/keys", true),
        ("/-/npm/v1/attestations/typescript@5.0.0", true),
        ("/typescript/-/typescript-5.0.0.tgz", false),
        ("/@types/node/-/node-20.0.0.tgz", false),
        ("/-/ping", false),
    ] {
        let plan = get(&npm, target).unwrap();
        assert_eq!(npm.compressible(&plan), compressible, "{target}");
    }
}

#[test]
fn a_packument_is_mutable_rewritten_and_its_two_forms_are_two_entries() {
    let npm = npm("");
    let full = get(&npm, "/react").unwrap();
    assert_eq!(full.key.as_str(), "/react");
    assert_eq!(full.class, THIRTY_MINUTES);
    assert!(full.rewrite);
    assert_eq!(url(&full), "https://registry.npmjs.org/react");
    assert_eq!(accept(&full), Some("application/json"));
    assert_eq!(full.group.as_deref(), Some("react"));
    assert_eq!(full.expected_digest, None);

    let corgi = npm
        .classify(&request(Method::Get, "/react", Some(CORGI)))
        .unwrap();
    assert_eq!(corgi.key.as_str(), "/react#install-v1");
    assert_eq!(url(&corgi), "https://registry.npmjs.org/react");
    assert_eq!(accept(&corgi), Some(CORGI));
    // No client field goes upstream: the object must not depend on who asked first.
    assert_eq!(corgi.upstreams[0].headers.iter().count(), 1);
}

#[test]
fn the_abbreviated_form_is_chosen_by_accept_with_a_positive_quality() {
    let npm = npm("");
    for (accept, abbreviated) in [
        ("application/vnd.npm.install-v1+json", true),
        ("Application/VND.npm.install-v1+JSON;q=0.5", true),
        (
            "application/json, application/vnd.npm.install-v1+json",
            true,
        ),
        ("application/vnd.npm.install-v1+json; q=0", false),
        ("application/vnd.npm.install-v1+json;q=0.0, */*", false),
        ("application/json", false),
        ("*/*", false),
        ("", false),
    ] {
        let plan = npm
            .classify(&request(Method::Get, "/react", Some(accept)))
            .unwrap();
        assert_eq!(
            plan.key.as_str().ends_with("#install-v1"),
            abbreviated,
            "{accept}"
        );
    }
    let get = npm.classify(&request(Method::Get, "/react", None)).unwrap();
    assert_eq!(get.key.as_str(), "/react");
}

/// A HEAD has no body to choose by: whatever lets the abbreviated form through gets it (pnpm 12
/// sends `HEAD /<name>` with `Accept: */*`), and only an `Accept` that leaves it out gets the full
/// one.
#[test]
fn a_head_gets_the_abbreviated_form_unless_accept_rules_it_out() {
    let npm = npm("");
    for (accept, abbreviated) in [
        (Some("*/*"), true),
        (Some("application/*"), true),
        (None, true),
        (Some(CORGI), true),
        (Some("application/json"), false),
        (Some("application/vnd.npm.install-v1+json;q=0, */*"), false),
        (Some("*/*;q=0"), false),
    ] {
        let plan = npm
            .classify(&request(Method::Head, "/react", accept))
            .unwrap();
        assert_eq!(
            plan.key.as_str().ends_with("#install-v1"),
            abbreviated,
            "{accept:?}"
        );
        assert_eq!(plan.upstreams[0].method, Method::Get);
    }
}

#[test]
fn scoped_names_in_every_spelling_are_one_entry_fetched_encoded() {
    let npm = npm("");
    for path in [
        "/@types/node",
        "/@types%2fnode",
        "/@types%2Fnode",
        "/%40types%2Fnode",
    ] {
        let plan = get(&npm, path).unwrap();
        assert_eq!(plan.key.as_str(), "/@types/node", "{path}");
        assert_eq!(
            url(&plan),
            "https://registry.npmjs.org/@types%2fnode",
            "{path}"
        );
        assert_eq!(plan.group.as_deref(), Some("@types/node"));
    }
}

#[test]
fn tarballs_are_immutable_and_fetched_at_the_same_path() {
    let npm = npm("");
    let plan = get(&npm, "/react/-/react-19.0.0.tgz").unwrap();
    assert_eq!(plan.key.as_str(), "/react/-/react-19.0.0.tgz");
    assert_eq!(plan.class, Class::Immutable);
    assert!(!plan.rewrite);
    assert_eq!(
        url(&plan),
        "https://registry.npmjs.org/react/-/react-19.0.0.tgz"
    );
    assert_eq!(plan.upstreams[0].headers.iter().count(), 0);
    for path in [
        "/@babel/core/-/core-7.26.0.tgz",
        "/@babel%2fcore/-/core-7.26.0.tgz",
    ] {
        let plan = get(&npm, path).unwrap();
        assert_eq!(plan.key.as_str(), "/@babel/core/-/core-7.26.0.tgz");
        assert_eq!(
            url(&plan),
            "https://registry.npmjs.org/@babel/core/-/core-7.26.0.tgz"
        );
        assert_eq!(plan.group.as_deref(), Some("@babel/core"));
    }
    // A HEAD is fetched with GET, so it fills the cache.
    let head = npm
        .classify(&request(Method::Head, "/react/-/react-19.0.0.tgz", None))
        .unwrap();
    assert_eq!(head.upstreams[0].method, Method::Get);
}

#[test]
fn a_version_document_is_mutable_and_rewritten() {
    let npm = npm("metadata_ttl = '5m'");
    let plan = get(&npm, "/@babel%2fcore/latest").unwrap();
    assert_eq!(plan.key.as_str(), "/@babel/core/latest");
    assert_eq!(
        plan.class,
        Class::Mutable {
            ttl: Duration::from_mins(5)
        }
    );
    assert!(plan.rewrite);
    assert_eq!(
        url(&plan),
        "https://registry.npmjs.org/@babel%2fcore/latest"
    );
}

#[test]
fn a_private_upstream_keeps_its_path() {
    let npm = npm("upstream = 'https://npm.example.org/api/npm/main/'");
    assert_eq!(
        url(&get(&npm, "/@a/b").unwrap()),
        "https://npm.example.org/api/npm/main/@a%2fb"
    );
    assert_eq!(
        url(&get(&npm, "/@a/b/-/@a/b-1.0.0.tgz").unwrap()),
        "https://npm.example.org/api/npm/main/@a/b/-/@a/b-1.0.0.tgz"
    );
}

#[test]
fn dist_tags_and_signing_keys_are_mutable_and_not_rewritten() {
    let npm = npm("");
    for path in ["/-/package/@a%2fb/dist-tags", "/-/package/@a/b/dist-tags"] {
        let plan = get(&npm, path).unwrap();
        assert_eq!(plan.key.as_str(), "/-/package/@a/b/dist-tags");
        assert_eq!(plan.class, THIRTY_MINUTES);
        assert!(!plan.rewrite);
        assert_eq!(
            url(&plan),
            "https://registry.npmjs.org/-/package/@a%2fb/dist-tags"
        );
    }
    let keys = get(&npm, "/-/npm/v1/keys").unwrap();
    assert_eq!((keys.class, keys.rewrite), (THIRTY_MINUTES, false));
    assert_eq!(url(&keys), "https://registry.npmjs.org/-/npm/v1/keys");
    // A version's attestations, in either spelling of the scope's `/`, are one entry, kept
    // whatever `online` says.
    let refusing = self::npm("online = 'refuse'");
    for npm in [&npm, &refusing] {
        for path in [
            "/-/npm/v1/attestations/@sigstore%2fcli@0.8.0",
            "/-/npm/v1/attestations/@sigstore%2Fcli@0.8.0",
            // pnpm 12 writes the scope's `/` plainly.
            "/-/npm/v1/attestations/@sigstore/cli@0.8.0",
        ] {
            let plan = get(npm, path).unwrap();
            assert_eq!(
                plan.key.as_str(),
                "/-/npm/v1/attestations/@sigstore/cli@0.8.0"
            );
            assert_eq!((plan.class, plan.rewrite), (THIRTY_MINUTES, false));
            assert_eq!(
                url(&plan),
                "https://registry.npmjs.org/-/npm/v1/attestations/@sigstore%2fcli@0.8.0"
            );
        }
    }
    let unscoped = get(&npm, "/-/npm/v1/attestations/react@19.3.1").unwrap();
    assert_eq!(
        url(&unscoped),
        "https://registry.npmjs.org/-/npm/v1/attestations/react@19.3.1"
    );
}

#[test]
fn a_scoped_attestation_is_dated_by_its_package_in_either_spelling() {
    let npm = npm("");
    for path in [
        "/-/npm/v1/attestations/@sigstore%2fcli@0.8.0",
        "/-/npm/v1/attestations/@sigstore/cli@0.8.0",
    ] {
        let request = request(Method::Get, path, None);
        let plan = npm.classify(&request).unwrap();
        let Some(cachedaddy_api::Aged::Artefact(artefact)) = npm.aged(&request, &plan) else {
            panic!("{path}: not an artefact");
        };
        assert_eq!(
            (artefact.package.as_str(), artefact.version.as_str()),
            ("@sigstore/cli", "0.8.0"),
            "{path}"
        );
        assert_eq!(artefact.listing.path, "/@sigstore%2fcli", "{path}");
    }
}

#[test]
fn online_endpoints_pass_through_with_their_body_fields() {
    let npm = npm("");
    let mut audit = request(
        Method::Post,
        "/-/npm/v1/security/advisories/bulk",
        Some("*/*"),
    );
    audit.headers.append("content-type", "application/json");
    audit.headers.append("content-encoding", "gzip");
    let plan = npm.classify(&audit).unwrap();
    assert_eq!(plan.class, Class::PassThrough);
    let upstream = &plan.upstreams[0];
    assert_eq!(upstream.method, Method::Post);
    assert_eq!(
        upstream.url,
        "https://registry.npmjs.org/-/npm/v1/security/advisories/bulk"
    );
    let fields: Vec<_> = upstream.headers.iter().collect();
    assert_eq!(
        fields,
        [
            ("accept", "*/*"),
            ("content-type", "application/json"),
            ("content-encoding", "gzip")
        ]
    );
    let quick = npm
        .classify(&request(
            Method::Post,
            "/-/npm/v1/security/audits/quick",
            None,
        ))
        .unwrap();
    assert_eq!(quick.class, Class::PassThrough);
    let search = get(&npm, "/-/v1/search?text=react&size=20").unwrap();
    assert_eq!(search.class, Class::PassThrough);
    assert_eq!(
        url(&search),
        "https://registry.npmjs.org/-/v1/search?text=react&size=20"
    );
    assert_eq!(
        get(&npm, "/-/ping?write=true").unwrap().class,
        Class::PassThrough
    );
}

#[test]
fn online_endpoints_can_be_refused() {
    let npm = npm("online = 'refuse'");
    for (method, path) in [
        (Method::Post, "/-/npm/v1/security/advisories/bulk"),
        (Method::Get, "/-/v1/search?text=react"),
        (Method::Get, "/-/ping"),
    ] {
        let result = npm.classify(&request(method, path, None));
        assert!(matches!(result, Err(Error::NotFound)), "{path}: {result:?}");
    }
    assert!(get(&npm, "/react").is_ok());
}

#[test]
fn writes_and_account_endpoints_are_refused() {
    let npm = npm("");
    for (method, path) in [
        (Method::Put, "/react"),
        (Method::Put, "/@a%2fb"),
        (Method::Post, "/react"),
        (Method::Put, "/-/user/org.couchdb.user:someone"),
        (Method::Post, "/-/v1/login"),
        (Method::Put, "/-/package/react/dist-tags/beta"),
        (Method::Post, "/-/v1/search"),
        (Method::Get, "/-/npm/v1/security/advisories/bulk"),
    ] {
        let result = npm.classify(&request(method, path, None));
        let write = method != Method::Get;
        assert!(
            matches!(result, Err(Error::Unsupported(_))) == write
                && matches!(result, Err(Error::NotFound)) != write,
            "{method:?} {path}: {result:?}"
        );
    }
    for path in [
        "/-/whoami",
        "/-/npm/v1/tokens",
        "/-/org/acme/user",
        "/-/team/acme/devs/user",
        "/-/all",
        "/-/package/react/dist-tags/beta",
        "/-/package/react/collaborators",
        "/-/npm/v1/attestations/a/b/c",
        "/-/npm/v1/attestations/a/b@1.0.0",
        "/-/npm/v1/attestations/a%2fb@1.0.0",
        "/-/npm/v1/attestations/@a/b/c@1.0.0",
        "/-/npm/v1/attestations/@a@1.0.0",
        "/-/npm/v1/attestations/react",
        "/-/npm/v1/attestations/react@",
        "/-",
        "/-/",
        "/",
        "/_all_docs",
    ] {
        let result = get(&npm, path);
        assert!(matches!(result, Err(Error::NotFound)), "{path}: {result:?}");
    }
}

fn rewrite(npm: &Npm, path: &str, body: &str) -> String {
    let document = Document {
        headers: {
            let mut headers = Headers::new();
            headers.append("content-type", "application/json");
            headers
        },
        body: Bytes::from(body.to_owned()),
    };
    let out = npm
        .rewrite(&request(Method::Get, path, Some(CORGI)), document)
        .unwrap();
    assert_eq!(out.headers.get("content-type"), Some("application/json"));
    // A packument has two forms at one URL; a version document has one.
    let vary = path.split('/').filter(|s| !s.is_empty()).count() == 1 || path.contains("%2f");
    assert_eq!(out.headers.get("vary"), vary.then_some("accept"), "{path}");
    String::from_utf8(out.body.to_vec()).unwrap()
}

#[test]
fn every_tarball_on_the_upstream_names_the_cache_and_nothing_else_changes() {
    let npm = npm("");
    let packument = r#"{"name":"@a/b","dist-tags":{"latest":"1.0.1"},"versions":{
"1.0.0":{"name":"@a/b","dist":{"integrity":"sha512-x","shasum":"y","tarball":"https://registry.npmjs.org/@a/b/-/b-1.0.0.tgz"},"homepage":"https://registry.npmjs.org/@a/b/-/b-1.0.0.tgz"},
"1.0.1":{"dist":{"tarball":"http://registry.npmjs.org/@a/b/-/b-1.0.1.tgz","signatures":[{"keyid":"k","sig":"s"}]}},
"1.0.2":{"dist":{"tarball":"https://elsewhere.example/@a/b/-/b-1.0.2.tgz"}},
"1.0.3":{"dist":{"tarball":"https://registry.npmjs.org/@a/b/-/b-1.0.3.tgz?token=1"}},
"1.0.4":{"dist":{"tarball":"https://registry.npmjs.org/download/@a/b/1.0.4"}}},
"time":{"modified":"2026-01-01T00:00:00.000Z"}}"#;
    let out = rewrite(&npm, "/@a%2fb", packument);
    let expected = packument
        .replace(
            r#""tarball":"https://registry.npmjs.org/@a/b/-/b-1.0.0.tgz""#,
            &format!(r#""tarball":"{BASE}/@a/b/-/b-1.0.0.tgz""#),
        )
        .replace(
            "http://registry.npmjs.org/@a/b/-/b-1.0.1.tgz",
            &format!("{BASE}/@a/b/-/b-1.0.1.tgz"),
        );
    assert_eq!(out, expected);
    // The homepage, a foreign host, a URL with a query and a path that is not a tarball's stay.
    assert!(out.contains(r#""homepage":"https://registry.npmjs.org/@a/b/-/b-1.0.0.tgz""#));
    assert!(out.contains("https://elsewhere.example/"));
    assert!(out.contains("b-1.0.3.tgz?token=1"));
    assert!(out.contains("https://registry.npmjs.org/download/"));
}

#[test]
fn a_version_document_has_its_one_tarball_rewritten() {
    let npm = npm("upstream = 'https://npm.example.org/api/npm/main'");
    let doc = r#"{"name":"a","version":"1.0.0","dist":{"tarball":"https://npm.example.org/api/npm/main/a/-/a-1.0.0.tgz"}}"#;
    let out = rewrite(&npm, "/a/1.0.0", doc);
    assert_eq!(
        out,
        format!(
            r#"{{"name":"a","version":"1.0.0","dist":{{"tarball":"{BASE}/a/-/a-1.0.0.tgz"}}}}"#
        )
    );
}

#[test]
fn a_document_that_is_not_json_is_refused() {
    let npm = npm("");
    let document = Document {
        headers: Headers::new(),
        body: Bytes::from_static(b"<html>rate limited</html>"),
    };
    let result = npm.rewrite(&request(Method::Get, "/react", None), document);
    assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
}

#[test]
fn the_negative_ttl_is_the_configured_one() {
    assert_eq!(npm("").negative_ttl(), Duration::from_mins(1));
    assert_eq!(
        npm("negative_ttl = '5s'").negative_ttl(),
        Duration::from_secs(5)
    );
}

#[test]
fn doubled_slashes_classify_like_single_ones() {
    let npm = npm("");
    for (doubled, single) in [
        ("//pnpm", "/pnpm"),
        ("//@types%2fnode", "/@types%2fnode"),
        ("//@types//node", "/@types/node"),
        ("/react//1.0.0", "/react/1.0.0"),
        ("//react//-//react-1.0.0.tgz", "/react/-/react-1.0.0.tgz"),
        (
            "//-//package//react//dist-tags",
            "/-/package/react/dist-tags",
        ),
        (
            "//-//npm//v1//attestations//@sigstore/cli@0.8.0",
            "/-/npm/v1/attestations/@sigstore/cli@0.8.0",
        ),
    ] {
        let (a, b) = (get(&npm, doubled).unwrap(), get(&npm, single).unwrap());
        assert_eq!(a.key, b.key, "{doubled}");
        assert_eq!(url(&a), url(&b), "{doubled}");
        assert_eq!(a.class, b.class, "{doubled}");
        assert!(!url(&a).replacen("://", "", 1).contains("//"), "{doubled}");
    }
    // Only runs are collapsed: a trailing slash is still no package path.
    assert!(matches!(get(&npm, "//react/"), Err(Error::NotFound)));
}
