//! Shutdown: a fetch whose clients left and a commit whose last byte went out still finish
//! within the grace period; past it, fetches stop and store nothing.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{BlobStore, MetadataStore};
use cachedaddy_blob_fs::FsBlobStore;
use tokio::sync::Semaphore;

use crate::Drained;

use super::{Harness, Reply, data, data_digest, read_some, reopen_metadata, slow_puts};

/// Every file under `dir`, recursively, but lock files.
fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else if path.extension().is_none_or(|e| e != "lock") {
            found.push(path);
        }
    }
    found
}

#[tokio::test]
async fn a_shutdown_finishes_a_fetch_whose_clients_have_left() {
    let h = Harness::new().await;
    let len: u64 = 1 << 20;
    let path = format!("/i/gated/{len}/left");
    let mut body = h.send("GET", &path, &[]).await.into_body();
    read_some(&mut body, 1).await;
    drop(body);
    let upstream = Arc::clone(&h.upstream);
    let shutdown = tokio::spawn(h.shut_down(Duration::from_secs(10)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !shutdown.is_finished(),
        "the drain waits for the fetch, though no client is left"
    );
    upstream.gate.add_permits(1);
    let (drained, dir) = shutdown.await.unwrap();
    assert_eq!(drained, Drained { cut: 0, stopped: 0 });
    let entry = reopen_metadata(dir.path())
        .await
        .get_entry(Harness::key(&path))
        .await
        .unwrap()
        .expect("committed before the process ended");
    assert_eq!(entry.size, len);
    let blob = FsBlobStore::open(dir.path().join("blobs")).await.unwrap();
    assert_eq!(blob.head(entry.digest).await.unwrap(), Some(len));
}

#[tokio::test]
async fn a_shutdown_finishes_a_commit_after_the_last_byte_went_out() {
    let gate = Arc::new(Semaphore::new(0));
    let h = Harness::with(slow_puts(&gate)).await;
    let len: u64 = 1 << 20;
    let path = format!("/i/data/{len}");
    // The client has every byte; the blob put is still running.
    let reply = Reply::read(h.send("GET", &path, &[]).await).await;
    assert_eq!(reply.body.unwrap(), data(len));
    let shutdown = tokio::spawn(h.shut_down(Duration::from_secs(10)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!shutdown.is_finished(), "the drain waits for the commit");
    gate.add_permits(1);
    let (drained, dir) = shutdown.await.unwrap();
    assert_eq!(drained, Drained { cut: 0, stopped: 0 });
    let entry = reopen_metadata(dir.path())
        .await
        .get_entry(Harness::key(&path))
        .await
        .unwrap()
        .expect("committed before the process ended");
    assert_eq!(entry.digest, data_digest(len));
    let blob = FsBlobStore::open(dir.path().join("blobs")).await.unwrap();
    assert_eq!(blob.head(entry.digest).await.unwrap(), Some(len));
}

#[tokio::test]
async fn past_the_grace_period_fetches_stop_and_store_nothing() {
    let gate = Arc::new(Semaphore::new(0));
    let h = Harness::with(slow_puts(&gate)).await;
    let len: u64 = 1 << 20;
    // One fetch waits on upstream with no client left; one is half way through its blob put.
    let waiting = format!("/i/gated/{len}/forever");
    let mut body = h.send("GET", &waiting, &[]).await.into_body();
    read_some(&mut body, 1).await;
    drop(body);
    let committing = format!("/i/data/{len}");
    let reply = Reply::read(h.send("GET", &committing, &[]).await).await;
    assert_eq!(reply.body.unwrap(), data(len));
    let started = tokio::time::Instant::now();
    let (drained, dir) = h.shut_down(Duration::from_millis(300)).await;
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "stopped at once"
    );
    assert_eq!(drained, Drained { cut: 0, stopped: 2 });
    // Nothing half done is left: no partial blob, no spool file, no entry.
    assert_eq!(
        files_under(&dir.path().join("blobs")),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        files_under(&dir.path().join("spool")),
        Vec::<PathBuf>::new()
    );
    let metadata = reopen_metadata(dir.path()).await;
    for path in [&waiting, &committing] {
        let entry = metadata.get_entry(Harness::key(path)).await.unwrap();
        assert!(entry.is_none(), "{path}");
    }
}
