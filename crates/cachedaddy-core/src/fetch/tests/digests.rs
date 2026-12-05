//! Verification: every expected digest checked whatever its algorithm, a mismatch commits
//! nothing, checksum documents fetched or waited for before the body they verify, and the
//! protocol's own fields (and digests) stored with an entry.

use std::sync::Arc;

use cachedaddy_api::{BlobStore, Digest, MetadataStore};
use sha2::{Digest as _, Sha256};
use tokio::sync::Semaphore;

use super::{Harness, Reply, Setup, SlowPut, data, data_digest, hex, send_to, slow_puts};

#[tokio::test]
async fn a_protocol_may_record_an_object_under_its_digest_too() {
    let h = Harness::new().await;
    assert_eq!(h.get("/t/hello").await.text(), "hello world");
    let digest = Digest::from_bytes(Sha256::digest(b"hello world").into());
    let by_digest = h.get(&format!("/d/{digest}/hello")).await;
    assert_eq!(by_digest.status, 200);
    assert_eq!(by_digest.text(), "hello world");
    assert_eq!(by_digest.header("content-type"), "text/plain");
    assert_eq!(h.upstream.count("/hello"), 1, "the digest's entry is a hit");
    assert!(
        h.metadata
            .get_entry(Harness::key(&format!("/d/{digest}/hello")))
            .await
            .unwrap()
            .is_some(),
        "recorded in the store, not only the index"
    );
    h.stop().await;
}

#[tokio::test]
async fn every_expected_digest_is_verified_whatever_its_algorithm() {
    use sha1::Digest as _;
    let h = Harness::new().await;
    let good = h.get("/i/multisummed/right/right").await;
    assert_eq!(good.text(), "multisummed body");
    let stored = h
        .metadata
        .get_entry(Harness::key("/i/multisummed/right/right"))
        .await
        .unwrap()
        .expect("stored");
    // The content address is still the body's SHA-256.
    assert_eq!(
        stored.digest,
        Digest::from_bytes(Sha256::digest(b"multisummed body").into())
    );
    for path in ["/i/multisummed/wrong/right", "/i/multisummed/right/wrong"] {
        // The head goes out whenever the body fails: an aborted body after a 200.
        let bad = h.get(path).await;
        assert_eq!(bad.status, 200, "{path}");
        assert!(bad.body.is_err(), "{path}: an aborted body");
        let entry = h.metadata.get_entry(Harness::key(path)).await.unwrap();
        assert!(entry.is_none(), "{path}: stored");
    }
    // A digest the request names, in SHA-512 (pacote's `pacote-integrity`).
    let sha512 = |body: &[u8]| {
        sha2::Sha512::digest(body)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .concat()
    };
    let right = h
        .get_with("/i/n/5", &[("x-integrity", &sha512(b"5"))])
        .await;
    assert_eq!(right.text(), "5");
    let wrong = h
        .get_with("/i/n/6", &[("x-integrity", &sha512(b"5"))])
        .await;
    assert_eq!(wrong.status, 200);
    assert!(wrong.body.is_err(), "an aborted body");
    assert!(
        h.metadata
            .get_entry(Harness::key("/i/n/6"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 3);
    h.stop().await;
}

#[tokio::test]
async fn a_digest_mismatch_commits_nothing_and_aborts_every_waiter() {
    let h = Harness::new().await;
    let len = 1 << 20;
    let wrong = Digest::from_bytes([7; 32]);
    let path = format!("/d/{wrong}/delayed/{len}");
    let h = Arc::new(h);
    let mut clients = Vec::new();
    for _ in 0..3 {
        let h = Arc::clone(&h);
        let path = path.clone();
        clients.push(tokio::spawn(async move {
            Reply::read(h.send("GET", &path, &[]).await).await
        }));
    }
    for client in clients {
        let reply = client.await.unwrap();
        assert_eq!(reply.status, 200);
        assert!(reply.body.is_err(), "an aborted stream, not a complete one");
    }
    // Once the fetch has left: a commit after the clients' answers would land before then.
    h.fetcher.idle().await;
    let key = Harness::key(&path);
    assert!(h.metadata.get_entry(key).await.unwrap().is_none());
    assert_eq!(h.blob.head(data_digest(len)).await.unwrap(), None);
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    // Nothing was stored, so the next request fetches again.
    let again = h.get(&path).await;
    assert!(again.body.is_err());
    assert_eq!(h.upstream.count(&format!("/delayed/{len}")), 2);

    // The right digest is stored.
    let right = format!("/d/{}/data/{len}", data_digest(len));
    assert_eq!(h.get(&right).await.body.unwrap(), data(len));
    assert_eq!(h.blob.head(data_digest(len)).await.unwrap(), Some(len));
    Arc::into_inner(h).unwrap().stop().await;
}

#[tokio::test]
async fn a_protocols_own_fields_are_stored_and_replayed() {
    let h = Harness::new().await;
    for result in ["miss", "hit"] {
        let reply = h.get("/i/summed").await;
        assert_eq!(reply.text(), "summed body", "{result}");
        assert_eq!(reply.header("x-sum-sha1"), "not checked", "{result}");
        // Only the fields the protocol names.
        assert_eq!(reply.header("x-sum-sha256"), "", "{result}");
    }
    assert_eq!(h.upstream.count("/summed"), 1);
    let entry = h
        .metadata
        .get_entry(Harness::key("/i/summed"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry.headers.get("x-sum-sha1"), Some("not checked"));
    h.stop().await;
}

#[tokio::test]
async fn a_body_is_verified_against_the_digest_its_answer_names() {
    let h = Harness::new().await;
    assert_eq!(h.get("/i/summed").await.text(), "summed body");
    let wrong = h.get("/i/missummed").await;
    assert_eq!(wrong.status, 200);
    assert!(wrong.body.is_err(), "an aborted stream, not a complete one");
    assert!(
        h.metadata
            .get_entry(Harness::key("/i/missummed"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_published_checksum_file_is_fetched_first_and_verifies_the_body() {
    let h = Harness::new().await;
    for _ in 0..2 {
        assert_eq!(h.get("/c/checked").await.text(), "checked body");
    }
    // Asked once, beside the body; a hit asks for neither.
    let mut order: Vec<String> = h
        .upstream
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|seen| seen.path.clone())
        .collect();
    order.sort();
    assert_eq!(order, ["/checked", "/checked.sha256"]);

    let wrong = h.get("/c/wrongsum").await;
    assert!(wrong.body.is_err(), "a mismatch is an aborted stream");
    assert!(
        h.metadata
            .get_entry(Harness::key("/c/wrongsum"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);

    // No checksum file published: stored unverified.
    assert_eq!(h.get("/c/nosum").await.text(), "unsummed body");
    assert_eq!(h.upstream.count("/nosum.sha256"), 1);
    assert!(
        h.metadata
            .get_entry(Harness::key("/c/nosum"))
            .await
            .unwrap()
            .is_some()
    );
    // Objects of other plans never ask for one.
    assert_eq!(h.get("/i/checked").await.text(), "checked body");
    assert_eq!(h.upstream.count("/checked.sha256"), 1);

    // Fetched through the cache: the checksum file is the entry its clients get, and its 404 is
    // remembered, so neither goes upstream again.
    let file = h.get("/i/checked.sha256").await;
    assert_eq!(file.text(), format!("{}  checked\n", hex(b"checked body")));
    assert_eq!(h.get("/i/nosum.sha256").await.status, 404);
    assert_eq!(h.upstream.count("/checked.sha256"), 1);
    assert_eq!(h.upstream.count("/nosum.sha256"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_checksum_document_planned_from_another_document_verifies_the_body() {
    let h = Harness::new().await;
    for _ in 0..2 {
        assert_eq!(h.get("/o/checked").await.text(), "checked body");
    }
    // The document naming it and the checksum file, each asked once; a hit asks for neither.
    assert_eq!(h.upstream.count("/checked"), 1);
    assert_eq!(h.upstream.count("/pointer/i/checked.sha256"), 1);
    assert_eq!(h.upstream.count("/checked.sha256"), 1);
    // Both are the entries clients asking for them get.
    assert_eq!(
        h.get("/i/checked.sha256").await.text(),
        format!("{}  checked\n", hex(b"checked body"))
    );
    assert_eq!(h.upstream.count("/checked.sha256"), 1);

    let wrong = h.get("/o/wrongsum").await;
    assert!(wrong.body.is_err(), "a mismatch is an aborted stream");
    assert!(
        h.metadata
            .get_entry(Harness::key("/o/wrongsum"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);

    // The document it names is not found: stored unverified.
    assert_eq!(h.get("/o/nosum").await.text(), "unsummed body");
    assert_eq!(h.upstream.count("/nosum.sha256"), 1);
    assert!(
        h.metadata
            .get_entry(Harness::key("/o/nosum"))
            .await
            .unwrap()
            .is_some()
    );
    h.stop().await;
}

#[tokio::test]
async fn a_checksum_document_only_read_when_stored_is_waited_for_while_a_client_fetches_it() {
    let gate = Arc::new(Semaphore::new(0));
    let h = Harness::with(slow_puts(&gate)).await;
    // The document's client has every byte; its commit is held, so it is still being fetched.
    // (Not `get`, which waits for the fetch to end.)
    let document = Reply::read(h.send("GET", "/h/storedwrong.sum", &[]).await).await;
    assert_eq!(document.status, 200);
    let wrong = Reply::read(h.send("GET", "/n/storedwrong", &[]).await).await;
    assert!(
        wrong.body.is_err(),
        "verified against the document in flight"
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    assert_eq!(h.upstream.count("/storedwrong.sum"), 1);
    gate.add_permits(16);
    h.stop().await;
}

/// A checksum document only read when stored, missed in the store while its fetch was
/// committing and found no longer in flight after, is looked up again: the object is still
/// verified against it.
#[tokio::test]
async fn a_checksum_document_committed_during_its_lookup_still_verifies_the_object() {
    let put = Arc::new(Semaphore::new(0));
    let gate = Arc::new(crate::evict::tests::Gate::new());
    let h = Harness::with(Setup {
        wrap: Some(Box::new({
            let put = Arc::clone(&put);
            let gate = Arc::clone(&gate);
            move |blob, metadata| {
                let blob: Arc<dyn BlobStore> = Arc::new(SlowPut {
                    inner: blob,
                    gate: put,
                });
                let metadata: Arc<dyn MetadataStore> = Arc::new(crate::evict::tests::Gated {
                    inner: metadata,
                    gate,
                });
                (blob, metadata)
            }
        })),
        ..Setup::default()
    })
    .await;
    // The document's client has every byte; its commit is held.
    let document = Reply::read(h.send("GET", "/h/storedwrong.sum", &[]).await).await;
    assert_eq!(document.status, 200);
    // The object's fetch looks the document up in the store, reads nothing, and stops there.
    let key = Harness::key("/h/storedwrong.sum");
    *gate.at_get_of.lock().unwrap() = Some(key.clone());
    let arrived = gate.arrived.notified();
    let wrong = tokio::spawn({
        let address = h.address;
        async move { Reply::read(send_to(address, "/n/storedwrong").await).await }
    });
    arrived.await;
    // Meanwhile the document commits and its fetch leaves.
    put.add_permits(16);
    while h.fetcher.fetching(&key) {
        tokio::task::yield_now().await;
    }
    gate.release.add_permits(1);
    let wrong = wrong.await.unwrap();
    assert!(
        wrong.body.is_err(),
        "verified against the document committed meanwhile"
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    assert_eq!(h.upstream.count("/storedwrong.sum"), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_checksum_document_only_read_when_stored_never_goes_upstream() {
    let h = Harness::new().await;
    // Not cached: the object is stored unverified, and the document is never fetched for it.
    assert_eq!(h.get("/n/unstored").await.text(), "unstored body");
    assert_eq!(h.upstream.count("/unstored.sum"), 0);
    assert!(
        h.metadata
            .get_entry(Harness::key("/n/unstored"))
            .await
            .unwrap()
            .is_some()
    );

    // Cached (by a client's request for it): the object is verified against it.
    assert_eq!(h.get("/h/stored.sum").await.status, 200);
    assert_eq!(h.get("/n/stored").await.text(), "stored body");
    assert_eq!(h.upstream.count("/stored.sum"), 1);

    assert_eq!(h.get("/h/storedwrong.sum").await.status, 200);
    let wrong = h.get("/n/storedwrong").await;
    assert!(wrong.body.is_err(), "a mismatch is an aborted stream");
    assert!(
        h.metadata
            .get_entry(Harness::key("/n/storedwrong"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);

    // A digest the client names comes first: the document is not read.
    let named = h
        .send(
            "GET",
            "/n/storedwrong",
            &[("x-integrity", &hex(b"stored body"))],
        )
        .await;
    assert_eq!(Reply::read(named).await.text(), "stored body");
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    h.stop().await;
}

#[tokio::test]
async fn an_md5_is_checked_only_where_the_protocol_asks_for_it() {
    let h = Harness::new().await;
    // `m5` lists MD5: the MD5 its checksum document names verifies the body, with no digest in
    // the answer's fields.
    for _ in 0..2 {
        assert_eq!(h.get("/m5/checked").await.text(), "checked body");
    }
    assert_eq!(
        h.upstream.count("/checked"),
        1,
        "stored: the second is a hit"
    );
    assert_eq!(h.upstream.count("/checked.md5"), 1);
    let wrong = h.get("/m5/wrongsum").await;
    assert_eq!(wrong.status, 200);
    assert!(wrong.body.is_err(), "a mismatch is an aborted stream");
    assert!(
        h.metadata
            .get_entry(Harness::key("/m5/wrongsum"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    // `c` does not: a (wrong) MD5 its checksum document names is not checked.
    assert_eq!(h.get("/c/md5only").await.text(), "md5 only body");
    assert_eq!(h.upstream.count("/md5only.sha256"), 1);
    assert!(
        h.metadata
            .get_entry(Harness::key("/c/md5only"))
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(h.metric("cachedaddy_verification_failures_total"), 1);
    h.stop().await;
}

/// While admission is closed, misses are served uncached, checked the same way.
#[tokio::test]
async fn served_uncached_an_md5_is_checked_only_where_the_protocol_asks_for_it() {
    let h = Harness::new().await;
    h.fetcher.eviction_parts().pins.reserved.close();
    assert_eq!(h.get("/m5/checked").await.text(), "checked body");
    let wrong = h.get("/m5/wrongsum").await;
    assert_eq!(wrong.status, 200);
    assert!(wrong.body.is_err(), "a mismatch is an aborted stream");
    assert_eq!(h.get("/c/md5only").await.text(), "md5 only body");
    // Each, and its checksum document beside it.
    assert_eq!(h.metric("cachedaddy_passed_uncached_total"), 6);
    h.stop().await;
}
