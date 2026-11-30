//! `classify` and the hooks, on paths as the TUF clients build them (python-tuf's and go-tuf's
//! `Updater`, checked 2026-11-29) and as tuf-repo-cdn.sigstore.dev answers them.

use std::time::Duration;

use cachedaddy_api::{
    Algorithm, Bytes, CacheKey, Checksum, Class, Error, Headers, Method, Plan, Protocol as _,
    Request,
};

use crate::{Tuf, TufConfig};

const REPO: &str = "https://tuf-repo-cdn.sigstore.dev";
const MUTABLE: Class = Class::Mutable {
    ttl: Duration::from_mins(1),
};
/// The SHA-256 of Sigstore's `trusted_root.json` in `14.targets.json` (2026-11-29).
const TRUSTED_ROOT: &str = "6494e21ea73fa7ee769f85f57d5a3e6a08725eae1e38c755fc3517c9e6bc0b66";

fn cache(text: &str) -> Tuf {
    Tuf::new(toml::from_str::<TufConfig>(text).unwrap())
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
        base_url: "http://cache.example.org/tuf".to_owned(),
        body: Bytes::new(),
    }
}

fn plan(tuf: &Tuf, target: &str) -> Result<Plan, Error> {
    tuf.classify(&request(Method::Get, target))
}

fn urls(plan: &Plan) -> Vec<&str> {
    plan.upstreams.iter().map(|u| u.url.as_str()).collect()
}

fn headers(fields: &[(&str, &str)]) -> Headers {
    let mut headers = Headers::new();
    for (name, value) in fields {
        headers.append(name, *value);
    }
    headers
}

#[test]
fn metadata_named_by_its_version_is_immutable() {
    let tuf = cache("");
    for (target, group) in [
        ("/1.root.json", "root"),
        ("/16.root.json", "root"),
        ("/166.snapshot.json", "snapshot"),
        ("/14.targets.json", "targets"),
        ("/9.registry.npmjs.org.json", "registry.npmjs.org"),
    ] {
        let plan = plan(&tuf, target).unwrap();
        assert_eq!(plan.class, Class::Immutable, "{target}");
        assert_eq!(plan.key, CacheKey::new(target));
        assert_eq!(urls(&plan), [format!("{REPO}{target}")]);
        assert_eq!(plan.group.as_deref(), Some(group));
        assert_eq!(plan.expected_digest, None);
        assert_eq!(plan.fresh_after, Vec::<CacheKey>::new());
        assert!(!plan.rewrite);
    }
}

#[test]
fn the_timestamp_is_mutable_and_plain_names_are_never_older_than_it() {
    let tuf = cache("");
    let timestamp = plan(&tuf, "/timestamp.json").unwrap();
    assert_eq!(timestamp.class, MUTABLE);
    assert_eq!(timestamp.fresh_after, Vec::<CacheKey>::new());
    assert_eq!(urls(&timestamp), [format!("{REPO}/timestamp.json")]);
    assert_eq!(timestamp.group.as_deref(), Some("timestamp"));
    // A repository without consistent snapshots: every file by its plain name.
    for target in [
        "/snapshot.json",
        "/targets.json",
        "/root.json",
        "/rekor.json",
        "/targets/fulcio.crt.pem",
        "/targets/registry.npmjs.org/keys.json",
    ] {
        let plan = plan(&tuf, target).unwrap();
        assert_eq!(plan.class, MUTABLE, "{target}");
        assert_eq!(plan.fresh_after, [CacheKey::new("/timestamp.json")]);
        assert_eq!(plan.expected_digest, None);
    }
    // The query is no part of the request.
    let queried = plan(&tuf, "/timestamp.json?x=1").unwrap();
    assert_eq!(queried.key, timestamp.key);
    assert_eq!(urls(&queried), urls(&timestamp));
}

#[test]
fn a_consistent_snapshots_target_is_immutable_and_verified_by_its_name() {
    let tuf = cache("");
    let target = format!("/targets/{TRUSTED_ROOT}.trusted_root.json");
    let found = plan(&tuf, &target).unwrap();
    assert_eq!(found.class, Class::Immutable);
    assert_eq!(found.key, CacheKey::new(target.clone()));
    assert_eq!(urls(&found), [format!("{REPO}{target}")]);
    assert_eq!(
        found.expected_digest.map(|d| d.to_string()).as_deref(),
        Some(TRUSTED_ROOT)
    );
    assert_eq!(found.group.as_deref(), Some("trusted_root.json"));
    assert_eq!(found.fresh_after, Vec::<CacheKey>::new());
    assert_eq!(
        tuf.request_checksums(&request(Method::Get, &target), &found),
        Vec::<Checksum>::new()
    );

    // A SHA-512, in a delegated role's directory.
    let sha512 = "0f".repeat(64);
    let target = format!("/targets/registry.npmjs.org/{sha512}.keys.json");
    let found = plan(&tuf, &target).unwrap();
    assert_eq!(found.class, Class::Immutable);
    assert_eq!(found.expected_digest, None);
    assert_eq!(found.group.as_deref(), Some("registry.npmjs.org/keys.json"));
    let checksums = tuf.request_checksums(&request(Method::Get, &target), &found);
    assert_eq!(checksums.len(), 1);
    assert_eq!(checksums[0].algorithm, Algorithm::Sha512);
    assert_eq!(checksums[0].value, vec![0x0f; 64]);

    // Not checked, for a repository naming targets by another algorithm's digest.
    let unchecked = cache("verify_target_hashes = false");
    let found = plan(&unchecked, &target).unwrap();
    assert_eq!(found.class, Class::Immutable);
    assert_eq!(
        unchecked.request_checksums(&request(Method::Get, &target), &found),
        Vec::<Checksum>::new()
    );
    let target = format!("/targets/{TRUSTED_ROOT}.trusted_root.json");
    assert_eq!(plan(&unchecked, &target).unwrap().expected_digest, None);
}

#[test]
fn other_upstreams_and_their_targets() {
    let tuf = cache(
        "upstream = ['https://tuf.example/metadata/', 'https://mirror.example']\n\
         targets = 'https://files.example/t'",
    );
    assert_eq!(
        urls(&plan(&tuf, "/2.root.json").unwrap()),
        [
            "https://tuf.example/metadata/2.root.json",
            "https://mirror.example/2.root.json"
        ]
    );
    assert_eq!(
        urls(&plan(&tuf, "/targets/a/b.txt").unwrap()),
        ["https://files.example/t/a/b.txt"]
    );
    // Targets follow the upstream when not named.
    let tuf = cache("upstream = 'https://tuf.example/repo'");
    assert_eq!(
        urls(&plan(&tuf, "/targets/x.pem").unwrap()),
        ["https://tuf.example/repo/targets/x.pem"]
    );
}

#[test]
fn one_spelling_of_a_role_for_every_client() {
    let tuf = cache("");
    // go-tuf's url.PathEscape keeps `:`; python-tuf's quote escapes it.
    let go = plan(&tuf, "/4.a:b.json").unwrap();
    let python = plan(&tuf, "/4.a%3ab.json").unwrap();
    assert_eq!(go.key, python.key);
    assert_eq!(go.key, CacheKey::new("/4.a%3Ab.json"));
    assert_eq!(urls(&go), [format!("{REPO}/4.a%3Ab.json")]);
}

#[test]
fn what_no_client_asks_for_is_404_and_a_write_is_405() {
    let tuf = cache("");
    for target in [
        "/",
        "/index.html",
        "/0.root.json",
        "/01.root.json",
        "/metadata/1.root.json",
        "/targets",
        "/targets/",
        "/targets/../1.root.json",
        "/targets/a%2Fb",
    ] {
        assert!(
            matches!(plan(&tuf, target), Err(Error::NotFound)),
            "{target}"
        );
    }
    for method in [Method::Post, Method::Put] {
        assert!(matches!(
            tuf.classify(&request(method, "/timestamp.json")),
            Err(Error::Unsupported(_))
        ));
    }
    assert!(tuf.classify(&request(Method::Head, "/1.root.json")).is_ok());
}

#[test]
fn a_refusal_is_the_repositorys_404() {
    let tuf = cache("");
    let probe = plan(&tuf, "/17.root.json").unwrap();
    for status in [401, 403] {
        let refusal = tuf.upstream_refused(&probe, status).unwrap();
        assert_eq!(refusal.status, 404);
        assert!(refusal.message.contains(&status.to_string()));
    }
    assert_eq!(tuf.negative_ttl(), Duration::from_mins(1));
    assert_eq!(
        cache("negative_ttl = '5s'").negative_ttl(),
        Duration::from_secs(5)
    );
}

#[test]
fn an_older_timestamp_is_not_taken() {
    let tuf = cache("");
    let timestamp = plan(&tuf, "/timestamp.json").unwrap();
    assert_eq!(tuf.kept_headers(&timestamp), ["last-modified"]);
    let stored = headers(&[("last-modified", "Sat, 28 Nov 2026 19:23:02 GMT")]);
    let behind = headers(&[("last-modified", "Fri, 27 Nov 2026 19:23:02 GMT")]);
    let ahead = headers(&[("last-modified", "Sun, 29 Nov 2026 19:23:02 GMT")]);
    assert!(tuf.older(&timestamp, &stored, &behind));
    assert!(!tuf.older(&timestamp, &stored, &stored));
    assert!(!tuf.older(&timestamp, &stored, &ahead));
    assert!(!tuf.older(&timestamp, &stored, &Headers::new()));
    assert!(!tuf.older(&timestamp, &Headers::new(), &behind));
    // An immutable file is never revalidated, and keeps nothing.
    let root = plan(&tuf, "/16.root.json").unwrap();
    assert_eq!(tuf.kept_headers(&root), Vec::<&str>::new());
    assert!(!tuf.older(&root, &stored, &behind));
}

#[test]
fn nothing_is_coded() {
    let tuf = cache("");
    for target in ["/timestamp.json", "/16.root.json", "/targets/a.pem"] {
        assert!(!tuf.compressible(&plan(&tuf, target).unwrap()), "{target}");
    }
}

#[test]
fn a_denylist_reads_a_targets_name_and_digest() {
    let tuf = cache("");
    let artefact = |target: &str| {
        let request = request(Method::Get, target);
        let plan = tuf.classify(&request).unwrap();
        tuf.artefact_version(&request, &plan)
    };
    assert_eq!(
        artefact(&format!("/targets/{TRUSTED_ROOT}.trusted_root.json")),
        Some(("trusted_root.json".to_owned(), TRUSTED_ROOT.to_owned()))
    );
    // Metadata, and a target asked for by its plain name, name no digest.
    assert_eq!(artefact("/5.root.json"), None);
    assert_eq!(artefact("/targets/trusted_root.json"), None);
    assert_eq!(tuf.version_name(" ABC "), "abc");
}
