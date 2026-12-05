use std::time::Duration;

use cachedaddy_api::{
    Algorithm, Bytes, Checksum, ChecksumDocument, Class, Document, Error, Headers, Method, Plan,
    Protocol as _, Request,
};

use crate::{Swift, SwiftConfig};

const UPSTREAM: &str = "https://registry.example.org/api/registry/swift";
const BASE: &str = "https://cache.example.org/swift";
const CHECKSUM: &str = "a2ac54cf25fbc1ad0028f03f0aa4b96833b83bb05a14e510892bb27dea4dc812";

fn swift() -> Swift {
    Swift::new(SwiftConfig::new(UPSTREAM).unwrap())
}

fn request(method: Method, target: &str, headers: &[(&str, &str)]) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut fields = Headers::new();
    for (name, value) in headers {
        fields.append(name, *value);
    }
    Request {
        method,
        path: path.to_owned(),
        query,
        headers: fields,
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn get(target: &str) -> Request {
    request(
        Method::Get,
        target,
        &[("accept", "application/vnd.swift.registry.v1+json")],
    )
}

fn plan(target: &str) -> Plan {
    swift().classify(&get(target)).unwrap()
}

fn upstream(plan: &Plan) -> (&str, Option<&str>) {
    let upstream = &plan.upstreams[0];
    (upstream.url.as_str(), upstream.headers.get("accept"))
}

#[test]
fn each_endpoint_has_its_class_key_and_upstream() {
    let list = plan("/Mona/LinkedList");
    assert_eq!(list.key.as_str(), "/mona/linkedlist");
    assert_eq!(
        list.class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    assert!(list.rewrite);
    assert_eq!(list.group.as_deref(), Some("mona.linkedlist"));
    assert_eq!(
        upstream(&list),
        (
            "https://registry.example.org/api/registry/swift/Mona/LinkedList",
            Some("application/vnd.swift.registry.v1+json")
        )
    );
    assert_eq!(plan("/mona/linkedlist.json").key, list.key);

    let page = plan("/mona/LinkedList?page=2");
    assert_eq!(page.key.as_str(), "/mona/linkedlist?page=2");
    assert_eq!(
        upstream(&page).0,
        "https://registry.example.org/api/registry/swift/mona/LinkedList?page=2"
    );

    let release = plan("/mona/LinkedList/1.1.1");
    assert_eq!(release.key.as_str(), "/mona/linkedlist/1.1.1");
    assert_eq!(
        release.class,
        Class::Mutable {
            ttl: Duration::from_hours(1)
        }
    );
    assert!(release.rewrite);
    assert_eq!(plan("/mona/LinkedList/1.1.1.json?x=1").key, release.key);
    assert_eq!(
        upstream(&release).0,
        "https://registry.example.org/api/registry/swift/mona/LinkedList/1.1.1"
    );

    let manifest = plan("/mona/LinkedList/1.1.1/Package.swift?other=1");
    assert_eq!(
        manifest.key.as_str(),
        "/mona/linkedlist/1.1.1/Package.swift"
    );
    assert_eq!(manifest.class, Class::Immutable);
    assert!(manifest.rewrite);
    assert_eq!(
        upstream(&manifest),
        (
            "https://registry.example.org/api/registry/swift/mona/LinkedList/1.1.1/Package.swift",
            Some("application/vnd.swift.registry.v1+swift")
        )
    );
    let variant = plan("/mona/LinkedList/1.1.1/Package.swift?swift-version=4.2");
    assert_eq!(
        variant.key.as_str(),
        "/mona/linkedlist/1.1.1/Package.swift?swift-version=4.2"
    );
    assert_eq!(
        upstream(&variant).0,
        "https://registry.example.org/api/registry/swift/mona/LinkedList/1.1.1/Package.swift?swift-version=4.2"
    );

    let archive = plan("/mona/LinkedList/1.1.1.zip?token=x");
    assert_eq!(archive.key.as_str(), "/mona/linkedlist/1.1.1.zip");
    assert_eq!(archive.class, Class::Immutable);
    assert!(!archive.rewrite);
    assert_eq!(
        upstream(&archive),
        (
            "https://registry.example.org/api/registry/swift/mona/LinkedList/1.1.1.zip",
            Some("application/vnd.swift.registry.v1+zip")
        )
    );

    let lookup = plan("/identifiers?url=https%3A%2F%2Fexample.org%2Fmona%2FLinkedList");
    assert_eq!(
        lookup.key.as_str(),
        "/identifiers?url=https%3A%2F%2Fexample.org%2Fmona%2FLinkedList"
    );
    assert!(!lookup.rewrite);
    assert_eq!(lookup.group, None);
    assert_eq!(
        upstream(&lookup).0,
        "https://registry.example.org/api/registry/swift/identifiers?url=https%3A%2F%2Fexample.org%2Fmona%2FLinkedList"
    );

    let availability = plan("/availability");
    assert_eq!(availability.class, Class::Synthesised);
    assert_eq!(availability.upstreams, Vec::new());
}

/// `swift package-registry login` posts to `/login`, or to the registry's URL itself when it has
/// a path: the cache answers 200, never asking upstream (the core has checked the credentials).
#[test]
fn a_login_is_answered_by_the_cache() {
    let swift = swift();
    for target in ["/login", "/", ""] {
        let login = request(Method::Post, target, &[("authorization", "Bearer token")]);
        let plan = swift.classify(&login).unwrap();
        assert_eq!(plan.class, Class::Synthesised, "{target}");
        assert_eq!(plan.upstreams, Vec::new(), "{target}");
        let answer = swift.synthesise(&login).unwrap();
        assert_eq!(answer.headers.get("content-version"), Some("1"), "{target}");
        assert!(answer.body.is_empty(), "{target}");
    }
    // Only a POST: a read of /login is a path no registry has.
    assert!(matches!(
        swift.classify(&get("/login")),
        Err(Error::NotFound)
    ));
}

#[test]
fn writes_other_paths_and_other_api_versions_are_refused() {
    let swift = swift();
    for method in [Method::Put, Method::Post] {
        let refused = swift.classify(&request(method, "/mona/LinkedList/1.1.1", &[]));
        assert!(matches!(refused, Err(Error::Unsupported(_))), "{refused:?}");
    }
    for target in ["/login/x", "/mona/LinkedList", "/availability"] {
        assert!(
            matches!(
                swift.classify(&request(Method::Post, target, &[])),
                Err(Error::Unsupported(_))
            ),
            "{target}"
        );
    }
    for target in [
        "/login",
        "/mona",
        "/mona/LinkedList/1.1.1/Package@swift-5.swift",
    ] {
        assert!(
            matches!(swift.classify(&get(target)), Err(Error::NotFound)),
            "{target}"
        );
    }
    for bad in [
        "/identifiers",
        "/identifiers?url=",
        "/mona/LinkedList/1.1.1/Package.swift?swift-version=latest",
    ] {
        assert!(
            matches!(swift.classify(&get(bad)), Err(Error::Invalid(_))),
            "{bad}"
        );
    }
    let v2 = request(
        Method::Get,
        "/mona/LinkedList",
        &[("accept", "application/vnd.swift.registry.v2+json")],
    );
    assert!(matches!(swift.classify(&v2), Err(Error::Invalid(_))));
    for accept in [
        "application/vnd.swift.registry.v1",
        "application/vnd.swift.registry+json",
        "application/json, */*;q=0.1",
        "Application/Vnd.Swift.Registry.V1+Zip",
    ] {
        let fine = request(Method::Head, "/mona/LinkedList", &[("accept", accept)]);
        assert!(swift.classify(&fine).is_ok(), "{accept}");
    }
    assert!(
        swift
            .classify(&request(Method::Get, "/mona/LinkedList", &[]))
            .is_ok()
    );
}

#[test]
fn availability_is_answered_in_version_1() {
    let document = swift().synthesise(&get("/availability")).unwrap();
    assert_eq!(document.headers.get("content-version"), Some("1"));
    assert!(document.body.is_empty());
    assert!(swift().synthesise(&get("/mona/LinkedList")).is_err());
}

fn document(headers: &[(&str, &str)], body: &str) -> Document {
    let mut fields = Headers::new();
    for (name, value) in headers {
        fields.append(name, *value);
    }
    Document {
        headers: fields,
        body: Bytes::from(body.to_owned()),
    }
}

#[test]
fn a_release_list_and_its_links_point_at_the_cache() {
    let fetched = document(
        &[
            ("content-type", "application/json; charset=utf-8"),
            ("content-version", "1"),
            (
                "link",
                "<https://example.org/mona/LinkedList>; rel=\"canonical\", \
                 </api/registry/swift/mona/LinkedList/1.1.1>; rel=\"latest-version\", \
                 <https://registry.example.org/api/registry/swift/mona/LinkedList?page=2>; rel=\"next\"",
            ),
        ],
        r#"{"releases":{"1.1.1":{"url":"/api/registry/swift/mona/LinkedList/1.1.1"},"1.1.0":{"url":"https://registry.example.org/api/registry/swift/mona/LinkedList/1.1.0","problem":{"status":410}}}}"#,
    );
    let rewritten = swift().rewrite(&get("/mona/LinkedList"), fetched).unwrap();
    assert_eq!(
        rewritten.headers.get("link"),
        Some(
            "<https://example.org/mona/LinkedList>; rel=\"canonical\", \
             <https://cache.example.org/swift/mona/LinkedList/1.1.1>; rel=\"latest-version\", \
             <https://cache.example.org/swift/mona/LinkedList?page=2>; rel=\"next\""
        )
    );
    assert_eq!(rewritten.headers.get("content-version"), Some("1"));
    assert_eq!(
        rewritten.headers.get("content-type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(
        rewritten.body,
        r#"{"releases":{"1.1.1":{"url":"https://cache.example.org/swift/mona/LinkedList/1.1.1"},"1.1.0":{"url":"https://cache.example.org/swift/mona/LinkedList/1.1.0","problem":{"status":410}}}}"#
    );
    // Rewritten once more, it stays as it is: its links name the cache now.
    let again = swift()
        .rewrite(&get("/mona/LinkedList"), rewritten.clone())
        .unwrap();
    assert_eq!(again, rewritten);
    let broken = swift().rewrite(&get("/mona/LinkedList"), document(&[], "<html>"));
    assert!(matches!(broken, Err(Error::Invalid(_))));
}

#[test]
fn metadata_and_manifests_keep_their_bodies_and_move_their_links() {
    let metadata = format!(
        r#"{{"id":"mona.LinkedList","version":"1.1.1","resources":[{{"name":"source-archive","type":"application/zip","checksum":"{CHECKSUM}","signing":{{"signatureBase64Encoded":"l1TdTeIuGdNsO1FQ0ptD64F5nSSOsQ5WzhM6/7KsHRuLHfTsggnyIWr0DxMcBj5F40zfplwntXAgS0ynlqvlFw==","signatureFormat":"cms-1.0.0"}}}}],"metadata":{{}},"publishedAt":"2023-02-16T04:00:00.000Z"}}"#
    );
    let fetched = document(
        &[(
            "link",
            "<https://registry.example.org/api/registry/swift/mona/LinkedList/1.0.0>; rel=\"predecessor-version\"",
        )],
        &metadata,
    );
    let rewritten = swift()
        .rewrite(&get("/mona/LinkedList/1.1.1"), fetched)
        .unwrap();
    assert_eq!(rewritten.body, metadata.as_bytes());
    assert_eq!(
        rewritten.headers.get("link"),
        Some(
            "<https://cache.example.org/swift/mona/LinkedList/1.0.0>; rel=\"predecessor-version\""
        )
    );

    let manifest = "// swift-tools-version:5.7\nimport PackageDescription\n";
    let fetched = document(
        &[
            ("content-type", "text/x-swift"),
            (
                "link",
                "</api/registry/swift/mona/LinkedList/1.1.1/Package.swift?swift-version=5.8>; rel=\"alternate\"; filename=\"Package@swift-5.8.swift\"; swift-tools-version=\"5.8\"",
            ),
        ],
        manifest,
    );
    let rewritten = swift()
        .rewrite(&get("/mona/LinkedList/1.1.1/Package.swift"), fetched)
        .unwrap();
    assert_eq!(rewritten.body, manifest.as_bytes());
    assert_eq!(
        rewritten.headers.get("link"),
        Some(
            "<https://cache.example.org/swift/mona/LinkedList/1.1.1/Package.swift?swift-version=5.8>; rel=\"alternate\"; filename=\"Package@swift-5.8.swift\"; swift-tools-version=\"5.8\""
        )
    );
}

#[test]
fn an_archive_is_checked_against_its_release_s_metadata_and_digest() {
    let swift = swift();
    let archive = get("/Mona/LinkedList/1.1.1.zip");
    let plan = swift.classify(&archive).unwrap();
    let sources = swift.checksum_documents(&archive, &plan);
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].path, "/Mona/LinkedList/1.1.1");
    assert!(sources[0].fetch);
    // The document is the metadata entry clients read.
    let source_plan = swift
        .classify(&request(Method::Get, &sources[0].path, &[]))
        .unwrap();
    assert_eq!(source_plan.key.as_str(), "/mona/linkedlist/1.1.1");

    let metadata = format!(
        r#"{{"id":"mona.LinkedList","version":"1.1.1","resources":[{{"name":"other","checksum":"{}"}},{{"name":"source-archive","type":"application/zip","checksum":"{CHECKSUM}"}}]}}"#,
        "0".repeat(64)
    );
    let read = swift.document_checksums(&archive, &sources[0], document(&[], &metadata));
    assert_eq!(read, vec![Checksum::from_hex(CHECKSUM).unwrap()]);
    for none in [
        r#"{"resources":[]}"#,
        r#"{"resources":[{"name":"source-archive"}]}"#,
        r#"{"resources":[{"name":"source-archive","checksum":"abc"}]}"#,
        "not json",
    ] {
        assert!(
            swift
                .document_checksums(&archive, &sources[0], document(&[], none))
                .is_empty(),
            "{none}"
        );
    }
    let not_archive = get("/mona/LinkedList/1.1.1");
    assert_eq!(
        swift.checksum_documents(&not_archive, &swift.classify(&not_archive).unwrap()),
        Vec::<ChecksumDocument>::new()
    );
    let unrelated = ChecksumDocument {
        path: "/mona/LinkedList/1.1.1".to_owned(),
        headers: Headers::new(),
        fetch: true,
    };
    assert_eq!(
        swift.document_checksums(&not_archive, &unrelated, document(&[], &metadata)),
        Vec::<Checksum>::new()
    );

    let sha = Checksum::from_hex(CHECKSUM).unwrap();
    let mut fields = Headers::new();
    fields.append(
        "digest",
        "sha-256=oqxUzyX7wa0AKPA/CqS5aDO4O7BaFOUQiSuyfepNyBI=",
    );
    assert_eq!(swift.answer_checksums(&plan, &fields), vec![sha.clone()]);
    let mut fields = Headers::new();
    fields.append("digest", format!("md5=abc, SHA-256={CHECKSUM}"));
    assert_eq!(swift.answer_checksums(&plan, &fields), vec![sha]);
    let mut fields = Headers::new();
    fields.append("digest", "sha-256=short, sha-512=x");
    assert_eq!(swift.answer_checksums(&plan, &fields), Vec::new());
    let mut fields = Headers::new();
    fields.append(
        "digest",
        "sha-256=oqxUzyX7wa0AKPA/CqS5aDO4O7BaFOUQiSuyfepNyBI=",
    );
    assert_eq!(
        swift.answer_checksums(&swift.classify(&not_archive).unwrap(), &fields),
        Vec::<Checksum>::new()
    );
    assert_eq!(sha_of(&fields), Algorithm::Sha256);
}

fn sha_of(fields: &Headers) -> Algorithm {
    super::digest_field(fields.get("digest").unwrap())[0].algorithm
}

#[test]
fn errors_are_problem_details_in_version_1() {
    let document = swift()
        .error_document("/mona/LinkedList", 404, "not found")
        .unwrap();
    assert_eq!(
        document.headers.get("content-type"),
        Some("application/problem+json")
    );
    assert_eq!(document.headers.get("content-version"), Some("1"));
    let body: serde_json::Value = serde_json::from_slice(&document.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"status": 404, "detail": "not found"})
    );
}

#[test]
fn every_answer_keeps_its_version_signature_and_digest_fields() {
    assert_eq!(
        swift().stored_fields(),
        [
            "content-version",
            "link",
            "digest",
            "x-swift-package-signature-format",
            "x-swift-package-signature"
        ]
    );
}

#[test]
fn only_documents_are_coded_and_versions_are_named_for_a_denylist() {
    let swift = swift();
    for target in [
        "/mona/LinkedList",
        "/mona/LinkedList/1.1.1",
        "/mona/LinkedList/1.1.1/Package.swift",
        "/identifiers?url=x",
    ] {
        assert!(swift.compressible(&plan(target)), "{target}");
    }
    assert!(!swift.compressible(&plan("/mona/LinkedList/1.1.1.zip")));
    assert!(!swift.compressible(&plan("/availability")));
    let named = |target: &str| swift.artefact_version(&get(target), &plan(target));
    assert_eq!(
        named("/Mona/LinkedList/1.1.1.zip"),
        Some(("mona.linkedlist".to_owned(), "1.1.1".to_owned()))
    );
    assert_eq!(
        named("/mona/LinkedList/2.0.0/Package.swift?swift-version=5"),
        Some(("mona.linkedlist".to_owned(), "2.0.0".to_owned()))
    );
    assert_eq!(named("/mona/LinkedList/1.1.1"), None);
    assert_eq!(named("/mona/LinkedList"), None);
    assert_eq!(swift.package_name(" Mona.LinkedList "), "mona.linkedlist");
}

#[test]
fn tuists_registry_spends_its_anonymous_limit() {
    let budget = |upstream: &str, url: &str| {
        Swift::new(SwiftConfig::new(upstream).unwrap()).upstream_budget(
            &cachedaddy_api::UpstreamRequest {
                method: Method::Get,
                url: url.to_owned(),
                headers: Headers::new(),
            },
        )
    };
    let tuist = "https://tuist.dev/api/registry/swift";
    let read = budget(tuist, &format!("{tuist}/mona/linkedlist")).unwrap();
    assert_eq!(read.scope, "tuist-registry");
    assert_eq!(read.requests, Some((1000, Duration::from_mins(1))));
    assert_eq!(
        budget(UPSTREAM, &format!("{UPSTREAM}/mona/linkedlist")),
        None
    );
}
