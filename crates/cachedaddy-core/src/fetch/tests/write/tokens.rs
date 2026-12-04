//! Job tokens: checked by the route's validator, their permissions kept, and every one
//! refused without a validator.

use super::Write;

#[tokio::test]
async fn tokens_are_checked_and_their_permissions_kept() {
    let w = Write::new().await;
    w.save("main", "k", b"bytes").await;
    let refused = w.call("expired", "/reserve?version=v1&key=x").await;
    assert_eq!(refused.status, 401, "{}", refused.text());
    assert_eq!(w.lookup("nobody", &["k"]).await.status, 401);
    assert_eq!(w.lookup("", &["k"]).await.status, 401);
    assert_eq!(w.lookup("keysdown", &["k"]).await.status, 503);
    // A read-only token restores but cannot save.
    assert_eq!(w.found("readonly", &["k"]).await, "k");
    let denied = w.call("readonly", "/reserve?version=v1&key=x").await;
    assert_eq!(
        (denied.status, denied.text()),
        (403, "Denied { write: true }".to_owned())
    );
    // A write-only one saves but cannot restore.
    assert_eq!(
        w.lookup("writeonly", &["k"]).await.text(),
        "Denied { write: false }"
    );
    w.save("writeonly", "w", b"w").await;
    assert_eq!(w.found("main", &["w"]).await, "w");
    w.stop().await;
}

#[tokio::test]
async fn without_a_validator_every_token_is_refused() {
    let w = Write::with_validator(false).await;
    let reply = w.call("main", "/reserve?version=v1&key=k").await;
    assert_eq!(reply.status, 401);
    assert!(
        reply.text().contains("no job-token validator"),
        "{}",
        reply.text()
    );
    w.stop().await;
}
