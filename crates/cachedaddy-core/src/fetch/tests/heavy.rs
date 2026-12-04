//! Heavy work on big documents (see [`super`]): once per fetch, never on a hit, and never on a
//! runtime worker.

use std::sync::atomic::Ordering;
use std::time::Duration;

use std::collections::BTreeMap;
use std::sync::Arc;

use cachedaddy_api::HumanDuration;

use super::BIG;
use crate::fetch::coding::Coding;
use crate::fetch::tests::{Harness, Setup, decoded, document};
use crate::min_age::{Defaults, Mode, Policy, Settings};

/// How much heavy work the harness's fetcher has started.
fn runs(h: &Harness) -> u64 {
    h.fetcher.inner.heavy.runs.load(Ordering::Relaxed)
}

/// The longest a poll of a fetch or a request held its thread, in CPU time.
fn longest_poll(h: &Harness) -> Duration {
    Duration::from_nanos(h.fetcher.inner.heavy.longest_poll.load(Ordering::Relaxed))
}

#[tokio::test]
async fn a_hit_on_a_big_rewritten_document_does_no_work_on_it() {
    let h = Harness::new().await;
    let len = usize::try_from(2 * BIG).unwrap();
    let path = format!("/e/coded/gzip/{len}");
    let expected = String::from_utf8(document(len))
        .unwrap()
        .replace("{{BASE}}", "http://cache.test")
        .into_bytes();
    let cold = h.get_with(&path, &[("accept-encoding", "gzip")]).await;
    assert_eq!(cold.status, 200, "{cold:?}");
    let after_miss = runs(&h);
    // Read, rewritten and hashed as one piece of work, then each coding derived.
    assert!(after_miss >= 2, "{after_miss}");
    for _ in 0..3 {
        for (accept, served) in [("gzip", "gzip"), ("zstd", "zstd"), ("br", "br"), ("", "")] {
            let mut fields = vec![];
            if !accept.is_empty() {
                fields.push(("accept-encoding", accept));
            }
            let reply = h.get_with(&path, &fields).await;
            assert_eq!(reply.status, 200, "{accept:?}");
            assert_eq!(reply.header("content-encoding"), served, "{accept:?}");
            let coding = Coding::ALL.into_iter().find(|c| c.token() == served);
            assert!(
                decoded(coding, reply.body.clone().unwrap()).await == expected,
                "{accept:?}: the rewritten document"
            );
            let etag = reply.header("etag").to_owned();
            let again = h
                .get_with(
                    &path,
                    &[fields.as_slice(), &[("if-none-match", &etag)]].concat(),
                )
                .await;
            assert_eq!(again.status, 304, "{accept:?}");
        }
    }
    assert_eq!(
        runs(&h),
        after_miss,
        "a hit reads, rewrites, hashes or codes nothing"
    );
    assert_eq!(h.upstream.count(&path[2..]), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_hit_on_a_filtered_listing_does_no_work_on_it() {
    const DAY: u64 = 86_400;
    let settings = Settings {
        age: Some(HumanDuration(Duration::from_secs(3 * DAY))),
        mode: Some(Mode::Enforce),
        exempt: Vec::new(),
        packages: BTreeMap::new(),
    };
    let h = Harness::with(Setup {
        min_age: Policy::new(Some(&settings), &Defaults::default(), str::to_owned).map(Arc::new),
        ..Setup::default()
    })
    .await;
    let path = format!("/ml/rel/1.0:{},1.1:3600", 30 * DAY);
    let cold = h.get(&path).await;
    assert_eq!(cold.status, 200);
    // The times read, the document hashed, the listing filtered and hashed.
    assert!(runs(&h) >= 3, "{}", runs(&h));
    // A listing served as it streamed in is filtered before its own entry is committed, so the
    // next request reads it once more to learn which fetch the filtered entry is of (a
    // rewritten one, as npm's packuments are, is committed before it is served).
    assert_eq!(h.get(&path).await.text(), cold.text());
    let after_miss = runs(&h);
    for _ in 0..5 {
        let warm = h.get(&path).await;
        assert_eq!(warm.text(), cold.text());
    }
    assert_eq!(
        runs(&h),
        after_miss,
        "a hit reads, judges or filters nothing"
    );
    h.stop().await;
}

/// Before, a big document was hashed in one poll of its fetch (and again in one poll of the
/// store's write), holding a runtime worker for as long: some 25 ms each for 48 MiB with the
/// CPU's SHA instructions, 150 ms without. Now it is under 2 ms of an unoptimised build,
/// whatever the size: the work is on the blocking pool, the store is handed the document a chunk
/// per poll, and the document is freed off the runtime.
///
/// A thread's CPU time is not only the poll's own work: a kernel that does not account steal and
/// interrupt time apart charges a vCPU paused by its hypervisor, or an interrupt, to the thread
/// that was running, and a page fault that has to reclaim memory first is the thread's system
/// time. Beside a parallel build one such pause now and then lands in one poll (14 and 47 ms seen,
/// the next fetch back at 2 ms), while the regression exceeds the bound in every fetch (32 ms).
/// So a fetch over the bound is tried again with another document, up to three in all.
#[tokio::test]
async fn a_big_rewrite_never_holds_a_runtime_worker() {
    const TRIES: usize = 3;
    let h = Harness::with(Setup {
        memory: 512 << 20,
        ..Setup::default()
    })
    .await;
    let mut seen = Vec::new();
    for attempt in 0..TRIES {
        h.fetcher
            .inner
            .heavy
            .longest_poll
            .store(0, Ordering::Relaxed);
        let path = format!("/e/coded/gzip/{}", (48 << 20) + attempt);
        let reply = h.get_with(&path, &[("accept-encoding", "gzip")]).await;
        assert_eq!(reply.status, 200, "{reply:?}");
        assert_eq!(reply.header("content-encoding"), "gzip");
        let longest = longest_poll(&h);
        eprintln!("the longest poll: {longest:?} of CPU");
        if longest < Duration::from_millis(10) {
            h.stop().await;
            return;
        }
        seen.push(longest);
    }
    panic!("a poll held its thread for over 10 ms of CPU in each of {TRIES} fetches: {seen:?}");
}
