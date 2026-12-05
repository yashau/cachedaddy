//! The referrers API through the cache: a registry that serves it (Docker Hub's shape, never
//! filtering), one that does not (ghcr.io's 404, its referrers under the tag schema's tag), and
//! one whose answer is not a referrers list.

use std::sync::atomic::Ordering;
use std::time::Duration;

use http::Method;

use super::{BUNDLE, Cache, INDEX_TYPE, NOTARY, index, referrers, sha256};

/// The subject the lists are asked about.
fn subject() -> String {
    sha256(index(1).as_bytes())
}

fn kinds(body: &[u8]) -> Vec<String> {
    let value: serde_json::Value = serde_json::from_slice(body).unwrap();
    value["manifests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["artifactType"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_referrers_list_is_cached_and_filtered_when_the_registry_did_not() {
    let cache = Cache::start().await;
    cache.upstream.signed.store(true, Ordering::SeqCst);
    let target = format!("/v2/library/alpine/referrers/{}", subject());
    for _ in 0..2 {
        let list = cache.get(&target).await;
        assert_eq!(list.status, 200, "{}", list.text());
        assert_eq!(list.header("content-type"), INDEX_TYPE);
        assert_eq!(list.text(), referrers(true), "the registry's bytes");
        assert_eq!(list.header("oci-filters-applied"), "");
    }
    // The first try, and its retry with the token the challenge led to; then cached.
    let asked = cache.upstream.requests(&target);
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[1].1["authorization"], "Bearer anonymous");

    // The registry ignores the filter, so the cache applies it, and says so.
    let filtered =
        format!("{target}?artifactType=application%2Fvnd.dev.sigstore.bundle.v0.3%2Bjson");
    for _ in 0..2 {
        let list = cache.get(&filtered).await;
        assert_eq!(list.status, 200, "{}", list.text());
        assert_eq!(list.header("content-type"), INDEX_TYPE);
        assert_eq!(kinds(&list.body), [BUNDLE]);
        assert_eq!(list.header("oci-filters-applied"), "artifactType");
    }
    assert_eq!(
        cache.upstream.count(&Method::GET, &filtered),
        1,
        "the filter is sent on, and its list cached"
    );
    let notary = cache
        .get(&format!(
            "{target}?artifactType=application%2Fvnd.cncf.notary.signature"
        ))
        .await;
    assert_eq!(kinds(&notary.body), [NOTARY]);

    let bad = cache.get(&format!("{target}?artifactType=notary")).await;
    assert_eq!(bad.status, 400, "{}", bad.text());
    cache.stop().await;
}

#[tokio::test]
async fn a_registry_without_the_api_is_a_404_and_its_tag_schema_is_served() {
    let cache = Cache::start().await;
    let target = format!("/v2/legacy/app/referrers/{}", subject());
    for round in 0..3 {
        let missing = cache.get(&target).await;
        assert_eq!(
            missing.status,
            404,
            "a 404, so the client falls back to the tag schema: {}",
            missing.text()
        );
        // The registry's own code, not `NAME_UNKNOWN`, which a client reads as a repository
        // that may not exist yet rather than a registry without the API.
        assert_eq!(missing.code(), "MANIFEST_UNKNOWN");
        // The registry's 404 passed on, then remembered.
        let expected = if round == 0 {
            "cachedaddy; fwd=uri-miss; fwd-status=404"
        } else {
            "cachedaddy; hit"
        };
        assert_eq!(missing.header("cache-status"), expected);
    }
    assert_eq!(
        cache.upstream.count(&Method::GET, &target),
        2,
        "the first try and the token's retry, then remembered"
    );
    // The fallback: the tag `sha256-<hex>`, an ordinary tag.
    let tag = format!("/v2/legacy/app/manifests/{}", subject().replace(':', "-"));
    for _ in 0..2 {
        let fallback = cache.get(&tag).await;
        assert_eq!(fallback.status, 200, "{}", fallback.text());
        assert_eq!(fallback.header("content-type"), INDEX_TYPE);
        assert_eq!(fallback.text(), referrers(false));
    }
    assert_eq!(cache.upstream.count(&Method::GET, &tag), 1);
    cache.stop().await;
}

#[tokio::test]
async fn an_answer_that_is_not_a_referrers_list_is_never_stored() {
    let cache = Cache::start().await;
    let target = format!("/v2/broken/app/referrers/{}", subject());
    let first = cache.get(&target).await;
    assert_eq!(first.status, 502, "{}", first.text());
    let second = cache.get(&target).await;
    assert_eq!(second.status, 502, "{}", second.text());
    assert_eq!(
        cache.upstream.count(&Method::GET, &target),
        3,
        "nothing was stored, so the second asks again (with the token it now holds)"
    );
    cache.stop().await;
}

#[tokio::test]
async fn a_list_past_its_ttl_is_fetched_again_and_served_stale_while_upstream_fails() {
    let cache = Cache::start_with_ttl("1s").await;
    let target = format!("/v2/library/alpine/referrers/{}", subject());
    assert_eq!(kinds(&cache.get(&target).await.body), [NOTARY]);

    // Signed since: past the ttl the list is asked again, and the new entry shows.
    cache.upstream.signed.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(kinds(&cache.get(&target).await.body), [NOTARY, BUNDLE]);

    // The registry fails: the last list is served, marked stale.
    cache.upstream.failing.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let stale = cache.get(&target).await;
    assert_eq!(stale.status, 200, "{}", stale.text());
    assert_eq!(kinds(&stale.body), [NOTARY, BUNDLE]);
    assert!(stale.header("warning").contains("110"), "{stale:?}");
    cache.stop().await;
}
