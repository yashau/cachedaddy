//! What the stats history and the metrics count of the Actions cache: committed saves and their
//! bytes, and every call in its repository's group, its committed entries' storage too.

use std::time::Duration;

use cachedaddy_api::{CacheName, StatsCounts};

use super::{Write, bytes, record};

impl Write {
    /// The repository group's counts once they reach `requests` (a response is counted as its
    /// body ends, which the client may see first), or after a few seconds.
    async fn repository(&self, group: &str, requests: u64) -> StatsCounts {
        for _ in 0..200 {
            let counts = self.metrics.stats.group_totals("actions", group);
            if counts.requests >= requests {
                return counts;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.metrics.stats.group_totals("actions", group)
    }

    /// `name`'s value in `/metrics`, summed over its series.
    fn metric(&self, name: &str) -> u64 {
        self.metrics
            .render()
            .unwrap()
            .lines()
            .filter(|line| line.starts_with(&format!("{name}{{")))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "a store in a scratch directory, and sockets")]
async fn committed_saves_count_in_the_repositorys_group() {
    let w = Write::new().await;
    let data = bytes(3, 70_000);
    // Reserve, upload and finalize: one save of repository 1.
    w.save("main", "deps-a", &data).await;
    let other = bytes(4, 10);
    w.save("main", "deps-b", &other).await;
    // A save already there is no new one.
    let again = w.call("main", "/reserve?version=v1&key=deps-a").await;
    assert_eq!(again.status, 409, "{}", again.text());
    // A restore: the lookup and the download, in the repository's group too.
    assert_eq!(w.found("main", &["deps-a"]).await, "deps-a");
    let download = w.download(&record("refs/heads/main", "deps-a"), None).await;
    assert_eq!(download.status, 200);

    let total = w.metrics.stats.totals("actions");
    assert_eq!((total.saves, total.saved_bytes), (2, 70_010));
    // Two saves of three calls, the refused reservation, a lookup and a download.
    let repository = w.repository("1", 9).await;
    assert_eq!(repository.requests, 9, "{repository:?}");
    assert_eq!((repository.saves, repository.saved_bytes), (2, 70_010));
    assert_eq!(repository.bytes_served, total.bytes_served);
    assert_eq!(w.metric("cachedaddy_actions_saves_total"), 2);
    assert_eq!(
        w.metric("cachedaddy_actions_saved_bytes_bytes_total"),
        70_010
    );

    // What the repository holds: its committed entries.
    let held = w
        .metadata
        .group_usage(vec![(CacheName::new("actions").unwrap(), "1".to_owned())])
        .await
        .unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!((held[0].bytes, held[0].objects), (70_010, 2));
    w.stop().await;
}
