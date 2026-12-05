//! Referrers answers as registries send them: Docker Hub's (no filtering), a filtering
//! registry's, and answers that are not a referrers list.

use cachedaddy_api::{Bytes, Document, Error, Headers, Method, Protocol as _, Request};
use serde_json::Value;

use super::{FILTERS_FIELD, is_media_type, rewrite};
use crate::{INDEX, Oci, OciConfig};

const HEX: &str = "a3ed95caeb02ffe68cdd9fd84406680ae93d633cb16422d00e8a7c22955b46d4";
const NOTARY: &str = "application/vnd.cncf.notary.signature";
const BUNDLE: &str = "application/vnd.dev.sigstore.bundle.v0.3+json";

fn request(query: Option<&str>) -> Request {
    Request {
        method: Method::Get,
        path: format!("/v2/docker.io/library/alpine/referrers/sha256:{HEX}"),
        query: query.map(str::to_owned),
        headers: Headers::new(),
        base_url: "http://cache.example.org:18103".to_owned(),
        body: Bytes::new(),
    }
}

fn descriptor(kind: Option<&str>, n: u8) -> String {
    let kind = kind.map_or_else(String::new, |kind| format!(r#","artifactType":"{kind}""#));
    format!(
        r#"{{"mediaType":"application/vnd.oci.image.manifest.v1+json","size":881,"digest":"sha256:{}","annotations":{{"org.opencontainers.image.created":"2026-11-29T12:08:22Z"}}{kind}}}"#,
        format!("{n:02x}").repeat(32)
    )
}

/// A referrers list in Docker Hub's shape (compact, `mediaType` first).
fn list(descriptors: &[String]) -> String {
    format!(
        r#"{{"schemaVersion":2,"mediaType":"{INDEX}","manifests":[{}]}}"#,
        descriptors.join(",")
    )
}

fn document(fields: &[(&str, &str)], body: &str) -> Document {
    let mut headers = Headers::new();
    for (name, value) in fields {
        headers.append(name, value);
    }
    Document {
        headers,
        body: Bytes::from(body.to_owned()),
    }
}

fn index(fields: &[(&str, &str)], body: &str) -> Document {
    let mut all = vec![("content-type", INDEX)];
    all.extend_from_slice(fields);
    document(&all, body)
}

fn kinds(body: &[u8]) -> Vec<Option<String>> {
    let value: Value = serde_json::from_slice(body).unwrap();
    value["manifests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["artifactType"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn media_types_follow_rfc_6838() {
    for good in [
        NOTARY,
        BUNDLE,
        INDEX,
        "application/vnd.oci.empty.v1+json",
        "a/b",
    ] {
        assert!(is_media_type(good), "{good}");
    }
    for bad in [
        "",
        "application",
        "application/",
        "/json",
        "application/json; charset=utf-8",
        "application/a/b",
        "application/.json",
        "text/plain ",
        &format!("application/{}", "a".repeat(128)),
    ] {
        assert!(!is_media_type(bad), "{bad:?}");
    }
}

#[test]
fn an_unfiltered_list_keeps_the_registrys_bytes() {
    let body = list(&[descriptor(Some(NOTARY), 1), descriptor(None, 2)]);
    let out = rewrite(
        &request(None),
        index(&[("etag", "\"x\""), (FILTERS_FIELD, "artifactType")], &body),
    )
    .unwrap();
    assert_eq!(out.body, Bytes::from(body), "the registry's bytes");
    assert_eq!(out.headers.get("content-type"), Some(INDEX));
    assert_eq!(out.headers.get("etag"), Some("\"x\""));
    assert_eq!(
        out.headers.get(FILTERS_FIELD),
        None,
        "no filter asked, none applied"
    );
    // An empty list is an answer too: the registry supports the API and nothing refers.
    let empty = list(&[]);
    assert_eq!(
        rewrite(&request(None), index(&[], &empty)).unwrap().body,
        Bytes::from(empty)
    );
}

#[test]
fn a_filter_the_registry_did_not_apply_is_applied_here() {
    let body = list(&[
        descriptor(Some(NOTARY), 1),
        descriptor(Some(BUNDLE), 2),
        descriptor(None, 3),
        descriptor(Some(BUNDLE), 4),
    ]);
    let query = format!("artifactType={}", crate::token::encode(BUNDLE));
    let out = rewrite(&request(Some(&query)), index(&[], &body)).unwrap();
    assert_eq!(
        kinds(&out.body),
        [Some(BUNDLE.to_owned()), Some(BUNDLE.to_owned())]
    );
    assert_eq!(out.headers.get(FILTERS_FIELD), Some("artifactType"));
    assert_eq!(out.headers.get("content-type"), Some(INDEX));
    // What was written reads again, unchanged: it is a list of that type alone.
    let again = rewrite(&request(Some(&query)), out.clone()).unwrap();
    assert_eq!(again.body, out.body);
    // Nothing of the type: an empty list, still marked as filtered.
    let none = rewrite(
        &request(Some("artifactType=application%2Fx.none")),
        index(&[], &body),
    )
    .unwrap();
    assert_eq!(kinds(&none.body), []);
    assert_eq!(none.headers.get(FILTERS_FIELD), Some("artifactType"));
}

#[test]
fn a_filter_the_registry_applied_is_trusted() {
    // The registry says it filtered: its list is served as it is, its field kept.
    let body = list(&[descriptor(Some(NOTARY), 1)]);
    let out = rewrite(
        &request(Some("artifactType=application%2Fvnd.cncf.notary.signature")),
        index(&[(FILTERS_FIELD, "ArtifactType ")], &body),
    )
    .unwrap();
    assert_eq!(out.body, Bytes::from(body));
    assert_eq!(out.headers.get(FILTERS_FIELD), Some("artifactType"));
}

#[test]
fn an_answer_that_is_not_a_referrers_list_is_refused() {
    let good = descriptor(Some(NOTARY), 1);
    let manifest = "application/vnd.oci.image.manifest.v1+json";
    let cases: Vec<(Document, &str)> = vec![
        (document(&[], &list(&[])), "content type"),
        (
            document(&[("content-type", "application/json")], &list(&[])),
            "content type",
        ),
        (index(&[], "<html>"), "image index"),
        (index(&[], "[]"), "image index"),
        (
            index(
                &[],
                &format!(r#"{{"schemaVersion":1,"manifests":[{good}]}}"#),
            ),
            "schemaVersion",
        ),
        (
            index(
                &[],
                &format!(r#"{{"schemaVersion":2,"mediaType":"{manifest}","manifests":[]}}"#),
            ),
            "mediaType",
        ),
        (index(&[], r#"{"schemaVersion":2}"#), "manifests list"),
        (
            index(&[], r#"{"schemaVersion":2,"manifests":{}}"#),
            "manifests list",
        ),
        (index(&[], &list(&["1".to_owned()])), "not an object"),
        (
            index(&[], &list(&[good.replace(manifest, "manifest")])),
            "mediaType",
        ),
        (
            index(&[], &list(&[good.replace("sha256:01", "sha256:0g")])),
            "digest",
        ),
        (
            index(&[], &list(&[good.replace("sha256:", "sha256:aa")])),
            "digest",
        ),
        (index(&[], &list(&[good.replace("881", "-1")])), "size"),
        (index(&[], &list(&[good.replace("881", "1.5")])), "size"),
        (
            index(&[], &list(&[good.replace("881", "18446744073709551615")])),
            "size",
        ),
        (
            index(&[], &list(&[good.replace(NOTARY, "notary")])),
            "artifactType",
        ),
        (
            index(
                &[],
                &list(&[good.replace(r#""2026-11-29T12:08:22Z""#, "1")]),
            ),
            "annotations",
        ),
    ];
    for (document, why) in cases {
        let body = String::from_utf8_lossy(&document.body).into_owned();
        match rewrite(&request(None), document) {
            Err(Error::Invalid(message)) => {
                assert!(message.contains(why), "{body}: {message}");
            }
            other => panic!("{body}: {other:?}"),
        }
    }
}

#[test]
fn only_referrers_are_rewritten_and_their_filter_is_a_media_type() {
    let oci = Oci::new(toml::from_str::<OciConfig>("").unwrap());
    let classify = |target: &str| {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut request = request((!query.is_empty()).then_some(query));
        path.clone_into(&mut request.path);
        oci.classify(&request)
    };
    let referrers = format!("/v2/ghcr.io/a/b/referrers/sha256:{HEX}");
    assert!(classify(&referrers).unwrap().rewrite);
    assert!(
        classify(&format!(
            "{referrers}?artifactType=application%2Fvnd.cncf.notary.signature"
        ))
        .unwrap()
        .rewrite
    );
    for bad in [
        "artifactType=",
        "artifactType=notary",
        "artifactType=a%2Fb%3Bx%3D1",
    ] {
        assert!(
            matches!(
                classify(&format!("{referrers}?{bad}")),
                Err(Error::Invalid(_))
            ),
            "{bad}"
        );
    }
    for other in [
        "/v2/ghcr.io/a/b/manifests/v1".to_owned(),
        format!("/v2/ghcr.io/a/b/manifests/sha256-{HEX}"),
        format!("/v2/ghcr.io/a/b/blobs/sha256:{HEX}"),
        "/v2/ghcr.io/a/b/tags/list".to_owned(),
    ] {
        assert!(!classify(&other).unwrap().rewrite, "{other}");
    }
    // The tag schema's fallback is an ordinary tag of the repository.
    assert_eq!(
        classify(&format!("/v2/ghcr.io/a/b/manifests/sha256-{HEX}"))
            .unwrap()
            .key
            .as_str(),
        format!("ghcr.io/a/b/manifests/sha256-{HEX}#all")
    );
    let mut manifest = request(None);
    manifest.path = "/v2/ghcr.io/a/b/manifests/v1".to_owned();
    assert!(oci.rewrite(&manifest, index(&[], &list(&[]))).is_err());
    let rewritten = oci.rewrite(&request(None), index(&[], &list(&[]))).unwrap();
    assert_eq!(rewritten.headers.get("content-type"), Some(INDEX));
    assert_eq!(oci.stored_fields(), [FILTERS_FIELD]);
}
