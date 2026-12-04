//! Restores: a save found by its key and by a prefix, with ranges; the token's scopes in
//! order; an exact match before the newest prefix match; and an entry whose blob is gone
//! skipped.

use super::{Write, bytes, record};

#[tokio::test]
async fn a_save_is_restored_by_its_key_and_by_a_prefix_with_ranges() {
    let w = Write::new().await;
    // Larger than the cache's max_request_body: an upload is streamed.
    let data = bytes(1, 300_000);
    w.save("main", "npm-linux/abc", &data).await;
    assert_eq!(w.found("main", &["npm-linux/abc"]).await, "npm-linux/abc");
    assert_eq!(
        w.found("main", &["npm-linux/zzz", "npm-linux/"]).await,
        "npm-linux/abc",
        "a restore key matches by prefix"
    );
    assert_eq!(
        w.found("main", &["npm-lin"]).await,
        "npm-linux/abc",
        "the primary key matches by prefix too"
    );
    assert_eq!(w.lookup("main", &["pip-"]).await.text(), "Miss");

    let whole = w
        .download(&record("refs/heads/main", "npm-linux/abc"), None)
        .await;
    assert_eq!(whole.status, 200);
    assert_eq!(whole.body.as_deref().unwrap(), &data[..]);
    let part = w
        .download(
            &record("refs/heads/main", "npm-linux/abc"),
            Some("bytes=1000-1999"),
        )
        .await;
    assert_eq!(part.status, 206);
    assert_eq!(part.body.as_deref().unwrap(), &data[1000..2000]);
    let tail = w
        .download(
            &record("refs/heads/main", "npm-linux/abc"),
            Some("bytes=299990-"),
        )
        .await;
    assert_eq!(tail.body.as_deref().unwrap(), &data[299_990..]);
    assert_eq!(
        w.download(&record("refs/heads/main", "npm-linux/nope"), None)
            .await
            .status,
        404
    );
    w.stop().await;
}

#[tokio::test]
async fn restores_follow_the_token_scopes_in_order() {
    let w = Write::new().await;
    w.save("main", "deps-main", b"from main").await;
    w.save("feature", "deps-feature", b"from feature").await;
    // The same key in both: the branch's own wins for the branch.
    w.save("main", "both", b"main").await;
    w.save("feature", "both", b"feature").await;

    assert_eq!(w.found("feature", &["deps-main"]).await, "deps-main");
    assert_eq!(
        w.lookup("main", &["deps-feature"]).await.text(),
        "Miss",
        "a parent never sees a child branch's caches"
    );
    assert_eq!(
        w.lookup("sibling", &["deps-feature"]).await.text(),
        "Miss",
        "nor a sibling"
    );
    assert_eq!(
        w.lookup("other", &["deps-main"]).await.text(),
        "Miss",
        "nor another repository"
    );
    let both = w.lookup("feature", &["both"]).await.text();
    assert!(both.contains("refs/heads/feature"), "{both}");
    // Scopes are searched in order: the branch's prefix match comes before anything of main.
    let prefix = w.lookup("feature", &["deps-"]).await.text();
    assert!(prefix.contains("deps-feature"), "{prefix}");
    w.stop().await;
}

#[tokio::test]
async fn an_exact_match_beats_a_newer_prefix_match_and_the_newest_prefix_match_wins() {
    let w = Write::new().await;
    w.save("main", "node-1", b"1").await;
    w.save("main", "node-2", b"2").await;
    w.save("main", "node", b"exact").await;
    w.save("main", "node-3", b"3").await;
    assert_eq!(w.found("main", &["node"]).await, "node");
    assert_eq!(w.found("main", &["node-"]).await, "node-3");
    assert_eq!(w.found("main", &["nope", "node-"]).await, "node-3");
    w.stop().await;
}

#[tokio::test]
async fn an_entry_whose_blob_is_gone_is_dropped_and_the_search_goes_on() {
    let w = Write::new().await;
    w.save("main", "gone-old", b"older").await;
    w.save("main", "gone-new", b"newer").await;
    let digest = w
        .metadata
        .get_entry(Write::key("e/1/v1/refs%2Fheads%2Fmain/gone-new"))
        .await
        .unwrap()
        .unwrap()
        .digest;
    w.blob.delete(digest).await.unwrap();
    assert_eq!(w.found("main", &["gone-"]).await, "gone-old");
    assert_eq!(
        w.metadata
            .get_entry(Write::key("e/1/v1/refs%2Fheads%2Fmain/gone-new"))
            .await
            .unwrap(),
        None
    );
    w.stop().await;
}
