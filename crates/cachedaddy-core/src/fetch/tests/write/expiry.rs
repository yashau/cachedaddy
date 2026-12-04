//! An upload in progress over time: eviction leaves it under its repository's limit, each of
//! its requests renews it, and once expired it is refused, logged and counted.

use std::time::{Duration, SystemTime};

use super::{Write, bytes, record, record_query};

#[tokio::test]
async fn a_slow_upload_survives_eviction_under_its_repositorys_limit() {
    // As under load: one save's blocks spaced out while the same repository's other jobs save
    // and the evictor keeps the repository under its limit, its least recently used first.
    let w = Write::new().await;
    let evictor = w.evictor(Some(300_000), None).await;
    let upload = w.reserve("main", "slow").await;
    let blocks = ["AA", "AQ", "Ag", "Aw"];
    let mut expected = Vec::new();
    for (i, block) in blocks.iter().enumerate() {
        let n = u8::try_from(i).unwrap();
        w.save("main", &format!("other-{i}"), &bytes(10 + n, 100_000))
            .await;
        let data = bytes(n, 50_000);
        let stored = w.upload(&upload, Some(block), &data).await;
        assert_eq!(stored.text(), "Stored", "block {i}");
        expected.extend_from_slice(&data);
        evictor.pass().await.unwrap();
    }
    let path = format!(
        "/assemble?{}&id={}&blocks={}",
        record_query(&upload.record),
        upload.id,
        blocks.join(",")
    );
    assert_eq!(w.send("PUT", &path, &[], Vec::new()).await.text(), "Stored");
    evictor.pass().await.unwrap();
    let committed = w.finalize("main", "slow", expected.len()).await;
    assert_eq!(committed.status, 200, "{}", committed.text());
    let got = w.download(&record("refs/heads/main", "slow"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), &expected[..]);
    assert_eq!(
        w.lookup("main", &["other-0"]).await.text(),
        "Miss",
        "the limit was kept: the repository's least recently used entry went"
    );
    w.stop().await;
}

#[tokio::test]
async fn each_request_of_an_upload_renews_it_and_eviction_leaves_it_until_it_expires() {
    let w = Write::new().await;
    // Entries unused for ten minutes go: far less than an upload's time to live.
    let evictor = w.evictor(None, Some(Duration::from_mins(10))).await;
    let upload = w.reserve("main", "slow").await;
    let reserved = "r/1/v1/refs%2Fheads%2Fmain/slow";
    let first = format!("p/1/{}/block/AA", upload.id);
    let second = format!("p/1/{}/block/Ag", upload.id);
    assert_eq!(
        w.upload(&upload, Some("AA"), b"first").await.text(),
        "Stored"
    );
    // Fifty minutes pass before the next block.
    w.age(reserved, Duration::from_mins(50)).await;
    w.age(&first, Duration::from_mins(50)).await;
    assert_eq!(
        evictor.pass().await.unwrap().evicted,
        0,
        "an upload within its time to live is never evicted"
    );
    assert_eq!(
        w.upload(&upload, Some("Ag"), b"second").await.text(),
        "Stored"
    );
    let renewed = w.entry(reserved).await;
    let a_minute_ago = SystemTime::now() - Duration::from_mins(1);
    assert!(
        renewed.last_used > a_minute_ago,
        "a block renews its upload's reservation"
    );
    assert_eq!(
        w.entry(&second).await.last_used,
        renewed.last_used,
        "and the part it stored, at the same time"
    );
    // Reserved two hours ago but used a moment ago: still the record's upload, and the first
    // block, older than the time to live, is held with the upload's newest part.
    let mut entry = renewed;
    entry.fetched_at = SystemTime::now() - Duration::from_hours(2);
    w.metadata
        .put_entry(Write::key(reserved), entry)
        .await
        .unwrap();
    w.age(&first, Duration::from_mins(70)).await;
    assert_eq!(
        w.call("main", "/reserve?version=v1&key=slow").await.text(),
        "Exists"
    );
    assert_eq!(evictor.pass().await.unwrap().evicted, 0);
    assert_eq!(w.assemble(&upload, "AA,Ag").await.text(), "Stored");
    assert_eq!(w.finalize("main", "slow", 11).await.status, 200);
    let got = w.download(&record("refs/heads/main", "slow"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), b"firstsecond");
    w.stop().await;
}

#[tokio::test]
async fn an_expired_upload_is_refused_with_its_reason_logged_at_warn_and_counted() {
    let captured = crate::tests::Captured::default();
    let writer = captured.clone();
    // As in the router's access-line test: a second dispatcher keeps callsite interest from
    // being decided by a parallel test with no subscriber.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let w = Write::new().await;
    let evictor = w.evictor(None, Some(Duration::from_mins(10))).await;
    let upload = w.reserve("main", "late").await;
    assert_eq!(
        w.upload(&upload, Some("AA"), b"first").await.text(),
        "Stored"
    );
    // The job went away for longer than the upload's time to live.
    w.age("r/1/v1/refs%2Fheads%2Fmain/late", Duration::from_mins(61))
        .await;
    w.age(
        &format!("p/1/{}/block/AA", upload.id),
        Duration::from_mins(61),
    )
    .await;
    // Expired, though its entries are still there: refused, so it never comes back.
    let late = w.upload(&upload, Some("Ag"), b"second").await;
    assert_eq!(
        (late.status, late.text()),
        (404, "Gone(Expired)".to_owned())
    );
    assert_eq!(
        evictor.pass().await.unwrap().evicted,
        2,
        "past its time to live, eviction takes the reservation and the block"
    );
    let finalize = w.finalize("main", "late", 11).await;
    assert_eq!(
        (finalize.status, finalize.text()),
        (404, "Gone(Expired)".to_owned())
    );
    assert_eq!(w.gone("expired"), 2);
    // A new save takes the record; the old upload is told it was replaced.
    let new = w.reserve("main", "late").await;
    assert_eq!(
        w.upload(&upload, Some("Ag"), b"x").await.text(),
        "Gone(Replaced)"
    );
    assert_eq!(w.upload(&new, None, b"new").await.text(), "Stored");
    assert_eq!(w.finalize("main", "late", 3).await.status, 200);
    assert_eq!(
        w.upload(&new, None, b"again").await.text(),
        "Gone(Committed)"
    );
    assert_eq!((w.gone("replaced"), w.gone("committed")), (1, 1));

    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let warnings: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("an Actions cache upload is gone"))
        .collect();
    assert_eq!(warnings.len(), 4, "one a refused request: {warnings:#?}");
    let id = format!("\"upload\":\"{}\"", upload.id);
    for field in [
        "\"level\":\"WARN\"",
        "\"cache\":\"actions\"",
        "\"repository\":\"1\"",
        "\"key\":\"late\"",
        "\"call\":\"block\"",
        "\"reason\":\"expired\"",
        "expired unused",
        id.as_str(),
    ] {
        assert!(warnings[0].contains(field), "{field} in {}", warnings[0]);
    }
    assert!(
        warnings[1].contains("\"call\":\"finalize\""),
        "{}",
        warnings[1]
    );
    w.stop().await;
}
