//! A renewed entry keeps what the answer that renewed it says of the protocol's own fields: the
//! fake upstream's `refreshed` signs its `x-sum-sha1` again on every answer, its 304s too.

use super::Harness;

#[tokio::test]
async fn a_304_replaces_the_protocols_stored_fields() {
    let h = Harness::new().await;
    let first = h.get("/m/refreshed").await;
    assert_eq!(first.text(), "the same every time");
    assert_eq!(first.header("x-sum-sha1"), "signed 1");
    let renewed = h.get("/m/refreshed").await;
    assert_eq!(renewed.status, 200);
    assert_eq!(h.metric("cachedaddy_not_modified_total"), 1);
    assert_eq!(renewed.header("x-sum-sha1"), "signed 2", "{renewed:?}");
    let entry = h
        .metadata
        .get_entry(Harness::key("/m/refreshed"))
        .await
        .unwrap()
        .unwrap();
    let signed: Vec<_> = entry
        .headers
        .iter()
        .filter(|(name, _)| *name == "x-sum-sha1")
        .collect();
    assert_eq!(signed, [("x-sum-sha1", "signed 2")], "replaced, not added");
    // A client's own conditional request is answered with the renewed field.
    let conditional = h
        .get_with("/m/refreshed", &[("if-none-match", "\"r1\"")])
        .await;
    assert_eq!(conditional.status, 304);
    assert_eq!(conditional.header("x-sum-sha1"), "signed 3");
    h.stop().await;
}
