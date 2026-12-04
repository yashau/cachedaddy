//! Uploads: an exclusive reservation and an immutable entry, an abandoned reservation taken
//! over, blocks joined in order (across replicas, or a single one), the size checked, and
//! concurrent saves of one key.

use std::time::{Duration, SystemTime};

use cachedaddy_api::Upload;

use super::Reply;
use super::{LIMIT, Write, bytes, parse_upload, record, record_query};

#[tokio::test]
async fn a_reservation_is_exclusive_and_an_entry_immutable() {
    let w = Write::new().await;
    let first = w.reserve("main", "k").await;
    let second = w.call("main", "/reserve?version=v1&key=k").await;
    assert_eq!((second.status, second.text()), (409, "Exists".to_owned()));
    // Another version is another record.
    assert_eq!(
        w.call("main", "/reserve?version=v2&key=k").await.status,
        200
    );

    assert_eq!(w.upload(&first, None, b"one").await.text(), "Stored");
    assert_eq!(w.finalize("main", "k", 3).await.status, 200);
    let again = w.call("main", "/reserve?version=v1&key=k").await;
    assert_eq!(again.status, 409, "a committed entry is never replaced");
    assert_eq!(
        w.finalize("main", "k", 3).await.text(),
        "Gone(Committed)",
        "the reservation went with the commit"
    );
    assert_eq!(
        w.upload(&first, None, b"two").await.text(),
        "Gone(Committed)",
        "an upload URL dies with its reservation"
    );
    let found = w.download(&record("refs/heads/main", "k"), None).await;
    assert_eq!(found.body.as_deref().unwrap(), b"one");
    w.stop().await;
}

#[tokio::test]
async fn an_abandoned_reservation_is_taken_over_once_expired() {
    let w = Write::new().await;
    let old = w.reserve("main", "k").await;
    // Age it past its time, as an upload abandoned by a cancelled job would be.
    let reserved = Write::key("r/1/v1/refs%2Fheads%2Fmain/k");
    let mut entry = w
        .metadata
        .get_entry(reserved.clone())
        .await
        .unwrap()
        .unwrap();
    entry.fetched_at = SystemTime::now() - Duration::from_hours(2);
    entry.last_used = entry.fetched_at;
    w.metadata.put_entry(reserved, entry).await.unwrap();

    let new = w.reserve("main", "k").await;
    assert_ne!(new.id, old.id);
    assert_eq!(w.upload(&old, None, b"old").await.text(), "Gone(Replaced)");
    assert_eq!(w.upload(&new, None, b"new").await.text(), "Stored");
    assert_eq!(w.finalize("main", "k", 3).await.status, 200);
    w.stop().await;
}

#[tokio::test]
async fn blocks_are_joined_in_the_order_listed() {
    let w = Write::new().await;
    let upload = w.reserve("main", "blocks").await;
    let (a, b, c) = (bytes(1, 200_000), bytes(2, 70_000), bytes(3, 5));
    // Uploaded at once and out of order, as clients do.
    let (ra, rb, rc) = tokio::join!(
        w.upload(&upload, Some("QQ"), &a),
        w.upload(&upload, Some("Qg"), &b),
        w.upload(&upload, Some("Qw"), &c),
    );
    for reply in [ra, rb, rc] {
        assert_eq!(reply.text(), "Stored");
    }
    let assemble = |blocks: &str| {
        format!(
            "/assemble?{}&id={}&blocks={blocks}",
            record_query(&upload.record),
            upload.id
        )
    };
    let missing = w.send("PUT", &assemble("Qg,QQ,eA"), &[], Vec::new()).await;
    assert_eq!(missing.text(), "MissingBlock(\"eA\")");
    let joined = w
        .send("PUT", &assemble("Qw,QQ,Qg,Qw"), &[], Vec::new())
        .await;
    assert_eq!(joined.text(), "Stored");
    let total = c.len() * 2 + a.len() + b.len();
    assert_eq!(w.finalize("main", "blocks", total).await.status, 200);

    let mut expected = c.clone();
    expected.extend_from_slice(&a);
    expected.extend_from_slice(&b);
    expected.extend_from_slice(&c);
    let got = w.download(&record("refs/heads/main", "blocks"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), &expected[..]);
    // The blocks went with the join; only the committed entry remains of the upload.
    for block in ["QQ", "Qg", "Qw"] {
        let key = Write::key(&format!("p/1/{}/block/{block}", upload.id));
        assert_eq!(w.metadata.get_entry(key).await.unwrap(), None);
    }
    w.stop().await;
}

#[tokio::test]
async fn an_upload_spread_over_replicas_is_joined_and_committed_on_any_of_them() {
    // Replicas behind a load balancer that sends each request anywhere: every step of one
    // upload on a different replica than the step before.
    let a = Write::new().await;
    let b = a.replica().await;
    let upload = a.reserve("main", "spread").await;
    let (one, two, three) = (bytes(4, 300_000), bytes(5, 120_000), bytes(6, 70_000));
    let (r1, r2, r3) = tokio::join!(
        a.upload(&upload, Some("AQ"), &one),
        b.upload(&upload, Some("Ag"), &two),
        a.upload(&upload, Some("Aw"), &three),
    );
    for reply in [r1, r2, r3] {
        assert_eq!(reply.text(), "Stored");
    }
    // The block list on B names blocks A stored, and the upload is committed on A.
    let path = format!(
        "/assemble?{}&id={}&blocks=Aw,AQ,Ag",
        record_query(&upload.record),
        upload.id
    );
    assert_eq!(b.send("PUT", &path, &[], Vec::new()).await.text(), "Stored");
    let total = one.len() + two.len() + three.len();
    let committed = a.finalize("main", "spread", total).await;
    assert_eq!(committed.status, 200, "{}", committed.text());
    // Found and read whole on B, and a second save of it refused on B.
    assert_eq!(b.found("main", &["spread"]).await, "spread");
    let mut expected = three.clone();
    expected.extend_from_slice(&one);
    expected.extend_from_slice(&two);
    let got = b.download(&record("refs/heads/main", "spread"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), &expected[..]);
    let again = b
        .call("main", "/reserve?version=v1&key=spread")
        .await
        .text();
    assert_eq!(again, "Exists");
    // A whole upload stored on B is committed on A too.
    let whole = b.reserve("main", "whole").await;
    assert_eq!(b.upload(&whole, None, &one).await.text(), "Stored");
    assert_eq!(a.finalize("main", "whole", one.len()).await.status, 200);
    assert_eq!(a.found("main", &["whole"]).await, "whole");
    b.stop().await;
    a.stop().await;
}

#[tokio::test]
async fn a_single_block_is_the_whole_upload() {
    let w = Write::new().await;
    let upload = w.reserve("main", "one").await;
    let data = bytes(9, 1000);
    assert_eq!(w.upload(&upload, Some("AA"), &data).await.text(), "Stored");
    let path = format!(
        "/assemble?{}&id={}&blocks=AA",
        record_query(&upload.record),
        upload.id
    );
    assert_eq!(w.send("PUT", &path, &[], Vec::new()).await.text(), "Stored");
    assert_eq!(w.finalize("main", "one", 1000).await.status, 200);
    let got = w.download(&record("refs/heads/main", "one"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), &data[..]);
    w.stop().await;
}

#[tokio::test]
async fn an_upload_is_checked_for_size_and_its_upload() {
    let w = Write::new().await;
    let upload = w.reserve("main", "k").await;
    let too_large = w
        .upload(
            &upload,
            None,
            &bytes(0, usize::try_from(LIMIT).unwrap() + 1),
        )
        .await;
    assert_eq!(too_large.status, 413);
    let forged = Upload {
        id: "0".repeat(32),
        ..upload.clone()
    };
    assert_eq!(w.upload(&forged, None, b"x").await.text(), "Gone(Replaced)");
    assert_eq!(
        w.finalize("main", "k", 3).await.text(),
        "Gone(Incomplete)",
        "nothing uploaded yet"
    );
    assert_eq!(w.upload(&upload, None, b"abc").await.text(), "Stored");
    assert_eq!(
        w.finalize("main", "k", 4).await.text(),
        "SizeMismatch { claimed: 4, stored: 3 }"
    );
    assert_eq!(w.finalize("main", "k", 3).await.status, 200);
    w.stop().await;
}

/// A finalize that read the reservation before a racing one committed the upload, and its
/// parts after, is told the record was committed, not that the upload is incomplete.
#[tokio::test]
async fn a_finalize_overtaken_by_a_commit_is_told_it_was_committed() {
    let w = Write::new().await;
    let upload = w.reserve("main", "k").await;
    assert_eq!(w.upload(&upload, None, b"abc").await.text(), "Stored");
    let reserved = "r/1/v1/refs%2Fheads%2Fmain/k";
    let read_before = w.entry(reserved).await;
    assert_eq!(w.finalize("main", "k", 3).await.status, 200);
    // The reservation as the overtaken finalize saw it; the parts are gone, as it then finds.
    w.metadata
        .put_entry(Write::key(reserved), read_before)
        .await
        .unwrap();
    assert_eq!(w.finalize("main", "k", 3).await.text(), "Gone(Committed)");
    w.stop().await;
}

#[tokio::test]
async fn concurrent_saves_of_one_key_reserve_and_finalize_it_once() {
    let w = Write::new().await;
    let reserve = || w.call("main", "/reserve?version=v1&key=race");
    let all = tokio::join!(
        reserve(),
        reserve(),
        reserve(),
        reserve(),
        reserve(),
        reserve()
    );
    let replies = [all.0, all.1, all.2, all.3, all.4, all.5];
    let texts: Vec<String> = replies.iter().map(Reply::text).collect();
    let won: Vec<&Reply> = replies.iter().filter(|r| r.status == 200).collect();
    assert_eq!(won.len(), 1, "one reservation: {texts:?}");
    for lost in replies.iter().filter(|r| r.status != 200) {
        assert_eq!((lost.status, lost.text()), (409, "Exists".to_owned()));
    }
    let upload = parse_upload(&won[0].text());
    assert_eq!(w.upload(&upload, None, b"bytes").await.text(), "Stored");
    // Finalizes racing each other: one commits, the others are told it was committed.
    let finalize = || w.finalize("main", "race", 5);
    let all = tokio::join!(finalize(), finalize(), finalize());
    let answers: Vec<String> = [all.0, all.1, all.2].iter().map(Reply::text).collect();
    assert_eq!(
        answers
            .iter()
            .filter(|t| t.starts_with("Committed"))
            .count(),
        1,
        "{answers:?}"
    );
    for answer in answers.iter().filter(|t| !t.starts_with("Committed")) {
        assert!(
            ["Exists", "Gone(Committed)"].contains(&answer.as_str()),
            "{answers:?}"
        );
    }
    let got = w.download(&record("refs/heads/main", "race"), None).await;
    assert_eq!(got.body.as_deref().unwrap(), b"bytes");
    w.stop().await;
}
