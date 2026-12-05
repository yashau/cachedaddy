//! Files at an old proxy's URLs (`legacy_files`): served from the project page's link, from the
//! same entry as the cache's own `/files/` URL, verified the same way.

use std::sync::Arc;

use cachedaddy_api::{CacheKey, CacheName, EntryKey};
use cachedaddy_core::Handler as _;

use super::{Cache, HOUR, HTML, METADATA, SDIST, TORCH, WHEEL, path_of, sha256};

const LEGACY: &str = r#"index_paths = ["/simple", "/index"]
legacy_files = ["project", "flat"]"#;

/// Whether the cache holds an entry under `key`.
async fn stored(cache: &Cache, key: &str) -> bool {
    cache.fetcher.idle().await;
    cache
        .instances
        .metadata
        .get_entry(EntryKey {
            cache: CacheName::new("pypi").unwrap(),
            key: CacheKey::new(key),
        })
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn old_file_urls_are_served_from_the_same_entries_as_the_caches_own() {
    let cache = Cache::start_with(HOUR, LEGACY).await;
    for (target, body) in [
        ("/pypi/index/six/six-1.0-py3-none-any.whl", WHEEL),
        (
            "/pypi/index/six/six-1.0-py3-none-any.whl.metadata",
            METADATA,
        ),
        ("/pypi/index/Six/six-1.0.tar.gz", SDIST),
        ("/pypi/index/six-1.0-py3-none-any.whl", WHEEL),
        ("/pypi/simple/six-1.0-py3-none-any.whl.metadata", METADATA),
        ("/pypi/simple/six/six-1.0.tar.gz", SDIST),
    ] {
        let reply = cache.get(target, "*/*").await;
        assert_eq!(
            (reply.status, reply.complete, reply.body.as_slice()),
            (200, true, body),
            "{target}"
        );
    }
    // The cache's own URL for the wheel is the same entry: no fetch of its own.
    let wheel = format!(
        "{}/{}/{}/packages/ab/six-1.0-py3-none-any.whl",
        cache.files(),
        sha256(WHEEL),
        sha256(METADATA)
    );
    let reply = cache.get(path_of(&wheel), "*/*").await;
    assert_eq!((reply.status, reply.body.as_slice()), (200, WHEEL));
    for (path, fetches) in [
        ("/simple/six/", 1),
        ("/packages/ab/six-1.0-py3-none-any.whl", 1),
        ("/packages/ab/six-1.0-py3-none-any.whl.metadata", 1),
        ("/packages/cd/six-1.0.tar.gz", 1),
    ] {
        assert_eq!(cache.upstream.count(path), fetches, "{path}");
    }
    assert_eq!(cache.upstream.total(), 4, "{:?}", cache.upstream.seen);
    let key = path_of(&wheel).strip_prefix("/pypi").unwrap();
    assert!(stored(&cache, key).await, "{key}");
    for path in [
        "/index/six/six-1.0-py3-none-any.whl",
        "/index/six-1.0-py3-none-any.whl",
    ] {
        assert!(!stored(&cache, path).await, "{path} stored twice");
    }
    cache.stop().await;
}

#[tokio::test]
async fn a_local_versions_plus_matches_however_it_is_quoted() {
    let cache = Cache::start_with(HOUR, LEGACY).await;
    for target in [
        "/pypi/index/torch-2.0%2Bcpu-cp312-cp312-linux_x86_64.whl",
        "/pypi/index/torch-2.0+cpu-cp312-cp312-linux_x86_64.whl",
        "/pypi/index/torch/torch-2.0%2bcpu-cp312-cp312-linux_x86_64.whl",
    ] {
        let reply = cache.get(target, "*/*").await;
        assert_eq!(
            (reply.status, reply.body.as_slice()),
            (200, TORCH),
            "{target}"
        );
    }
    assert_eq!(
        cache
            .upstream
            .count("/whl/torch-2.0%2Bcpu-cp312-cp312-linux_x86_64.whl"),
        1
    );
    cache.stop().await;
}

#[tokio::test]
async fn old_file_urls_the_page_does_not_link_through_the_cache_are_404() {
    let cache = Cache::start_with(HOUR, LEGACY).await;
    for target in [
        "/pypi/index/six/six-9.9.tar.gz",
        "/pypi/index/six/SIX-1.0.tar.gz",
        // Linked on a host the cache does not fetch from.
        "/pypi/index/six/six-0.9.tar.gz",
        "/pypi/index/six-0.9.tar.gz",
        // No such project upstream.
        "/pypi/index/nothing/nothing-1.0.tar.gz",
        "/pypi/index/six/x/six-1.0.tar.gz",
    ] {
        assert_eq!(cache.get(target, "*/*").await.status, 404, "{target}");
    }
    assert_eq!(cache.upstream.count("/simple/six/"), 1);
    assert_eq!(cache.upstream.count("/simple/nothing/"), 1);
    assert_eq!(cache.upstream.total(), 2, "{:?}", cache.upstream.seen);
    // Pages are what they were.
    for target in ["/pypi/index/six/", "/pypi/index/six", "/pypi/index/"] {
        assert_eq!(cache.get(target, HTML).await.status, 200, "{target}");
    }
    cache.stop().await;
}

#[tokio::test]
async fn an_old_file_url_that_does_not_match_its_digest_is_never_stored() {
    let cache = Cache::start_with(HOUR, LEGACY).await;
    for _ in 0..2 {
        let reply = cache.get("/pypi/index/bad/bad-1.0.tar.gz", "*/*").await;
        assert_eq!((reply.status, reply.complete), (200, false), "{reply:?}");
    }
    assert_eq!(cache.upstream.count("/packages/bad-1.0.tar.gz"), 2);
    cache.stop().await;
}

#[tokio::test]
async fn old_file_urls_are_404_unless_configured() {
    let cache = Cache::start_with(HOUR, r#"index_paths = ["/simple", "/index"]"#).await;
    for target in [
        "/pypi/index/six/six-1.0-py3-none-any.whl",
        "/pypi/simple/six/six-1.0.tar.gz",
    ] {
        assert_eq!(cache.get(target, "*/*").await.status, 404, "{target}");
    }
    assert_eq!(cache.upstream.total(), 0, "a refused path went upstream");
    cache.stop().await;
}

#[tokio::test]
async fn an_old_file_url_of_a_denied_version_is_refused() {
    let settings = format!("{LEGACY}\ndeny = [\"six@1.0\"]");
    let cache = Cache::start_with(HOUR, &settings).await;
    for target in [
        "/pypi/index/six/six-1.0-py3-none-any.whl",
        "/pypi/index/six-1.0.tar.gz",
    ] {
        assert_eq!(cache.get(target, "*/*").await.status, 403, "{target}");
    }
    assert_eq!(cache.upstream.count("/packages/cd/six-1.0.tar.gz"), 0);
    assert_eq!(
        cache
            .upstream
            .count("/packages/ab/six-1.0-py3-none-any.whl"),
        0
    );
    cache.stop().await;
}

#[tokio::test]
async fn sixteen_cold_old_lockfiles_make_one_fetch_per_object() {
    let cache = Arc::new(Cache::start_with(HOUR, LEGACY).await);
    let mut clients = Vec::new();
    for i in 0..16 {
        let cache = Arc::clone(&cache);
        clients.push(tokio::spawn(async move {
            let target = if i % 2 == 0 {
                "/pypi/index/six/six-1.0.tar.gz"
            } else {
                "/pypi/index/six-1.0.tar.gz"
            };
            cache.get(target, "*/*").await.body
        }));
    }
    for client in clients {
        assert_eq!(client.await.unwrap(), SDIST);
    }
    assert_eq!(cache.upstream.count("/simple/six/"), 1);
    assert_eq!(cache.upstream.count("/packages/cd/six-1.0.tar.gz"), 1);
    Arc::into_inner(cache).unwrap().stop().await;
}
