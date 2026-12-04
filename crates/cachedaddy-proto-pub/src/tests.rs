//! `classify`, the rewrite through the protocol, the checksums and the error documents.

use std::time::Duration;

use cachedaddy_api::{
    Aged, Artefact, Bytes, Checksum, ChecksumDocument, Class, ClientBase, Digest, Document, Error,
    Headers, Listing, Method, Plan, Protocol as _, Released, Request, Source,
};

use crate::{Pub, PubConfig};

const BASE: &str = "https://cache.example.org/pub";

const SHA: &str = "75cca69d1490965be98c73ceaea117e8a04dd21217b37b292c9ddbec0d955bc5";

fn cache(text: &str) -> Pub {
    Pub::new(toml::from_str::<PubConfig>(text).unwrap())
}

fn request(method: Method, target: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut headers = Headers::new();
    // Fields `dart pub` sends; none may shape what is fetched for everyone.
    headers.append("user-agent", "Dart pub 3.10.0");
    headers.append("accept", "application/vnd.pub.v2+json");
    headers.append("authorization", "Bearer client-token");
    headers.append("if-none-match", "\"aa\"");
    Request {
        method,
        path: path.to_owned(),
        query,
        headers,
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn get(cache: &Pub, target: &str) -> Result<Plan, Error> {
    cache.classify(&request(Method::Get, target))
}

#[test]
fn documents_are_mutable_asked_for_in_version_2_and_listings_rewritten() {
    let cache = cache("upstream = 'https://pub.example.org/prefix/'\nmetadata_ttl = '2m'");
    let ttl = Class::Mutable {
        ttl: Duration::from_mins(2),
    };
    for (path, upstream, rewrite) in [
        (
            "/api/packages/path",
            "https://pub.example.org/prefix/api/packages/path",
            true,
        ),
        (
            "/api/packages/path/advisories",
            "https://pub.example.org/prefix/api/packages/path/advisories",
            false,
        ),
        (
            "/api/packages/path/versions/1.4.3+1",
            "https://pub.example.org/prefix/api/packages/path/versions/1.4.3%2B1",
            true,
        ),
    ] {
        for method in [Method::Get, Method::Head] {
            let plan = cache.classify(&request(method, path)).unwrap();
            assert_eq!(plan.class, ttl, "{path}");
            assert_eq!(plan.rewrite, rewrite, "{path}");
            assert_eq!(plan.group.as_deref(), Some("path"));
            assert_eq!(plan.expected_digest, None);
            assert_eq!(plan.upstreams.len(), 1);
            assert_eq!(plan.upstreams[0].url, upstream);
            let fields: Vec<_> = plan.upstreams[0].headers.iter().collect();
            assert_eq!(fields, [("accept", "application/vnd.pub.v2+json")]);
            assert!(cache.compressible(&plan), "{path}");
        }
    }
    // A query changes nothing: the API takes none.
    assert_eq!(
        get(&cache, "/api/packages/path?x=1").unwrap(),
        get(&cache, "/api/packages/path").unwrap()
    );
    // Both spellings of `+` are one document.
    assert_eq!(
        get(&cache, "/api/packages/path/versions/1.4.3%2B1")
            .unwrap()
            .key,
        get(&cache, "/api/packages/path/versions/1.4.3+1")
            .unwrap()
            .key,
    );
}

#[test]
fn archives_are_immutable_and_verified_by_the_digest_their_url_names() {
    let cache = cache("");
    let plan = get(
        &cache,
        &format!("/packages/path/versions/1.9.1.tar.gz?sha256={SHA}"),
    )
    .unwrap();
    assert_eq!(plan.class, Class::Immutable);
    assert_eq!(plan.expected_digest, Some(SHA.parse::<Digest>().unwrap()));
    assert_eq!(
        plan.key.as_str(),
        format!("/packages/path/versions/1.9.1.tar.gz?sha256={SHA}")
    );
    assert_eq!(plan.upstreams.len(), 1);
    assert_eq!(
        plan.upstreams[0].url,
        "https://pub.dev/packages/path/versions/1.9.1.tar.gz"
    );
    assert!(plan.upstreams[0].headers.iter().next().is_none());
    assert_eq!(plan.group.as_deref(), Some("path"));
    assert!(!plan.rewrite);
    assert!(!cache.compressible(&plan));
    // Its digest names it already: no listing is read beside it.
    let with_digest = request(
        Method::Get,
        &format!("/packages/path/versions/1.9.1.tar.gz?sha256={SHA}"),
    );
    assert_eq!(
        cache.checksum_documents(&with_digest, &plan),
        Vec::<ChecksumDocument>::new()
    );

    // Another digest is another object; an upper-case one the same as its lower case.
    let other = get(
        &cache,
        &format!(
            "/packages/path/versions/1.9.1.tar.gz?sha256={}",
            "0".repeat(64)
        ),
    )
    .unwrap();
    assert_ne!(other.key, plan.key);
    let upper = get(
        &cache,
        &format!(
            "/packages/path/versions/1.9.1.tar.gz?sha256={}",
            SHA.to_ascii_uppercase()
        ),
    )
    .unwrap();
    assert_eq!(upper, plan);
}

#[test]
fn an_archive_without_a_digest_is_verified_against_its_listing() {
    let cache = cache("");
    let path = "/packages/path/versions/1.4.3%2B1.tar.gz";
    let plan = get(&cache, path).unwrap();
    assert_eq!(plan.class, Class::Immutable);
    assert_eq!(plan.expected_digest, None);
    assert_eq!(plan.key.as_str(), path);
    assert_eq!(
        plan.upstreams[0].url,
        "https://pub.dev/packages/path/versions/1.4.3%2B1.tar.gz"
    );
    // `+` written plainly is the same archive.
    assert_eq!(
        get(&cache, "/packages/path/versions/1.4.3+1.tar.gz").unwrap(),
        plan
    );
    // A query that names no digest is no digest.
    assert_eq!(
        get(&cache, "/packages/path/versions/1.4.3+1.tar.gz?sha256=xyz").unwrap(),
        plan
    );
    let request = request(Method::Get, path);
    let documents = cache.checksum_documents(&request, &plan);
    assert_eq!(
        documents,
        [ChecksumDocument {
            path: "/api/packages/path".to_owned(),
            headers: Headers::new(),
            fetch: true,
        }]
    );
    // The listing's own path is one the cache classifies, so the core can fetch it.
    assert!(get(&cache, &documents[0].path).is_ok());
    let listing = format!(
        r#"{{"name":"path","versions":[{{"version":"1.4.3+1","archive_url":"x","archive_sha256":"{SHA}"}}]}}"#
    );
    let read = cache.document_checksums(
        &request,
        &documents[0],
        Document {
            headers: Headers::new(),
            body: Bytes::from(listing),
        },
    );
    assert_eq!(read, [Checksum::from_hex(SHA).unwrap()]);
    // A listing without the version names nothing.
    let none = cache.document_checksums(
        &request,
        &documents[0],
        Document {
            headers: Headers::new(),
            body: Bytes::from_static(br#"{"name":"path","versions":[]}"#),
        },
    );
    assert_eq!(none, Vec::<Checksum>::new());
}

#[test]
fn writes_are_refused_and_other_paths_not_found() {
    let cache = cache("");
    for (method, path) in [
        (Method::Post, "/api/packages/path"),
        (Method::Put, "/packages/path/versions/1.0.0.tar.gz"),
        (Method::Post, "/api/packages/versions/newUpload"),
        (Method::Get, "/api/packages/versions/new"),
        (Method::Post, "/nothing"),
    ] {
        assert!(
            matches!(
                cache.classify(&request(method, path)),
                Err(Error::Unsupported(_))
            ),
            "{method:?} {path}"
        );
    }
    for path in [
        "/",
        "/api/packages/a-b",
        "/api/packages/path/versions",
        "/api/archives/path-1.9.1.tar.gz",
        "/packages/path",
        "/packages/path/versions/1.0.0.zip",
    ] {
        assert!(
            matches!(get(&cache, path), Err(Error::NotFound)),
            "{path} was accepted"
        );
    }
}

#[test]
fn the_rewrite_points_archives_at_the_alias_the_client_used() {
    let cache = cache("");
    let body = format!(
        r#"{{"name":"path","latest":{{"version":"1.9.1","archive_url":"https://pub.dev/api/archives/path-1.9.1.tar.gz","archive_sha256":"{SHA}"}},"versions":[{{"version":"1.9.1","archive_url":"https://pub.dev/api/archives/path-1.9.1.tar.gz","archive_sha256":"{SHA}"}}]}}"#
    );
    let mut headers = Headers::new();
    headers.append("content-type", "application/json; charset=\"utf-8\"");
    headers.append("etag", "W/\"10e25c97\"");
    let mut request = request(Method::Get, "/api/packages/path");
    request.base_url = "http://10.0.0.1:8080/dart".to_owned();
    let out = cache
        .rewrite(
            &request,
            Document {
                headers: headers.clone(),
                body: Bytes::from(body),
            },
        )
        .unwrap();
    assert_eq!(out.headers, headers);
    let text = String::from_utf8(out.body.to_vec()).unwrap();
    let url = format!("http://10.0.0.1:8080/dart/packages/path/versions/1.9.1.tar.gz?sha256={SHA}");
    assert_eq!(text.matches(&url).count(), 2, "{text}");
    assert!(!text.contains("pub.dev"), "{text}");
    // Every URL it gives classifies as the archive it names.
    let mut archive = request.clone();
    archive.path = "/packages/path/versions/1.9.1.tar.gz".to_owned();
    archive.query = Some(format!("sha256={SHA}"));
    assert_eq!(
        cache.classify(&archive).unwrap().expected_digest,
        Some(SHA.parse().unwrap())
    );
    // Advisories are served as written.
    request.path = "/api/packages/path/advisories".to_owned();
    assert!(cache.rewrite(&request, Document::default()).is_err());
}

#[test]
fn errors_are_the_spec_s_error_object() {
    let cache = cache("");
    for (status, code) in [(404, "NotFound"), (405, "MethodNotAllowed"), (502, "Error")] {
        let document = cache
            .error_document("/api/packages/x", status, "no such package")
            .unwrap();
        assert_eq!(
            document.headers.get("content-type"),
            Some("application/vnd.pub.v2+json")
        );
        let value: serde_json::Value = serde_json::from_slice(&document.body).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"error": {"code": code, "message": "no such package"}})
        );
    }
}

#[test]
fn an_archive_is_one_version_for_the_denylist() {
    let cache = cache("");
    for (target, expected) in [
        (
            format!("/packages/path/versions/1.4.3%2B1.tar.gz?sha256={SHA}"),
            Some(("path".to_owned(), "1.4.3+1".to_owned())),
        ),
        ("/api/packages/path".to_owned(), None),
        ("/api/packages/path/versions/1.0.0".to_owned(), None),
    ] {
        let request = request(Method::Get, &target);
        let plan = cache.classify(&request).unwrap();
        assert_eq!(
            cache.artefact_version(&request, &plan),
            expected,
            "{target}"
        );
    }
}

#[test]
fn negative_ttl_and_description_come_from_the_settings() {
    let cache = cache("negative_ttl = '5s'");
    assert_eq!(cache.negative_ttl(), Duration::from_secs(5));
    let base = ClientBase::new("https", "cache.example.org", "/pub");
    let description = cache.describe(&base);
    assert_eq!(description.reference, "ecosystems/pub");
    assert!(
        description
            .clients
            .iter()
            .any(|client| client.setting == "export PUB_HOSTED_URL=https://cache.example.org/pub"),
        "{description:?}"
    );
    assert!(description.credentials.iter().any(|client| {
        client
            .setting
            .contains("dart pub token add https://cache.example.org/pub")
    }),);
}

#[test]
fn a_minimum_release_age_dates_listings_version_documents_and_archives() {
    let cache = cache("");
    let aged = |target: &str| {
        let request = request(Method::Get, target);
        let plan = cache.classify(&request).unwrap();
        cache.aged(&request, &plan)
    };
    let listing = Some(Aged::Listing(Listing {
        package: "path".to_owned(),
        source: None,
        view: String::new(),
    }));
    assert_eq!(aged("/api/packages/path"), listing);
    assert_eq!(aged("/api/packages/path/versions/1.4.3%2B1"), listing);
    assert_eq!(aged("/api/packages/path/advisories"), None);
    let artefact = Some(Aged::Artefact(Artefact {
        package: "path".to_owned(),
        version: "1.4.3+1".to_owned(),
        released: None,
        listing: Source::path("/api/packages/path"),
    }));
    assert_eq!(
        aged(&format!(
            "/packages/path/versions/1.4.3%2B1.tar.gz?sha256={SHA}"
        )),
        artefact
    );
    assert_eq!(aged("/packages/path/versions/1.4.3+1.tar.gz"), artefact);
    // The status a held version is refused with is the one every client reads as "no such
    // version".
    assert_eq!(
        cache.withheld_status(&request(Method::Get, "/api/packages/path")),
        404
    );
}

#[test]
fn a_held_version_leaves_its_listing_and_its_document_is_refused() {
    let cache = cache("");
    let listing = br#"{"name":"path","latest":{"version":"2.0.0","published":"2026-12-04T00:00:00Z"},"versions":[{"version":"1.0.0","published":"2026-01-01T00:00:00Z"},{"version":"2.0.0","published":"2026-12-04T00:00:00Z"}]}"#;
    let document = |body: &[u8]| Document {
        headers: Headers::new(),
        body: Bytes::copy_from_slice(body),
    };
    let times = cache
        .release_times(
            &request(Method::Get, "/api/packages/path"),
            &document(listing),
            &[],
            std::time::UNIX_EPOCH,
        )
        .unwrap();
    assert_eq!(times.versions.len(), 2);
    assert_eq!(times.more, []);
    let held = ["2.0.0".to_owned()];
    let out = cache
        .withhold(
            &request(Method::Get, "/api/packages/path"),
            document(listing),
            &[],
            &held,
        )
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&out.body).unwrap();
    assert_eq!(value["latest"]["version"], "1.0.0");
    assert_eq!(value["versions"].as_array().unwrap().len(), 1);
    // Nothing held: the listing as it was.
    let same = cache
        .withhold(
            &request(Method::Get, "/api/packages/path"),
            document(listing),
            &[],
            &[],
        )
        .unwrap();
    assert_eq!(same.body.as_ref(), listing.as_slice());
    // A version document is dated by its own `published`, and refused when it is held.
    let version = br#"{"version":"2.0.0","published":"2026-12-04T00:00:00Z"}"#;
    let times = cache
        .release_times(
            &request(Method::Get, "/api/packages/path/versions/2.0.0"),
            &document(version),
            &[],
            std::time::UNIX_EPOCH,
        )
        .unwrap();
    assert!(matches!(
        times.versions.as_slice(),
        [(name, Released::At(_))] if name == "2.0.0"
    ));
    assert!(matches!(
        cache.withhold(
            &request(Method::Get, "/api/packages/path/versions/2.0.0"),
            document(version),
            &[],
            &held,
        ),
        Err(Error::NotFound)
    ));
    // A document naming another version than its path (a fuzzer's find): judged by the version
    // it names, which is the one its time dates.
    assert!(matches!(
        cache.withhold(
            &request(Method::Get, "/api/packages/path/versions/1.1.0%2B2"),
            document(version),
            &[],
            &held,
        ),
        Err(Error::NotFound)
    ));
    let older = br#"{"version":"1.0.0","published":"2026-01-01T00:00:00Z"}"#;
    assert!(
        cache
            .withhold(
                &request(Method::Get, "/api/packages/path/versions/1.0.0"),
                document(older),
                &[],
                &held,
            )
            .is_ok()
    );
}
