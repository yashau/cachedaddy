//! A cache's denylist through the fetcher, with the test protocol's listings of the package
//! `pkg` (see `min_age`'s tests): denied versions are left out of listings, and their artefacts
//! refused with 403, alone or beside a minimum release age.

use std::sync::Arc;
use std::time::Duration;

use super::min_age::setup;
use super::{Harness, Setup};
use crate::deny::DenyList;
use crate::min_age::Mode;

const DAY: u64 = 86_400;

/// A denylist for the test protocol, which drops a leading `v` from versions as the default does.
fn deny(entries: &[&str]) -> Option<Arc<DenyList>> {
    DenyList::new(
        entries.iter().map(|e| (*e).to_owned()),
        str::to_owned,
        |v: &str| v.trim_start_matches('v').to_owned(),
    )
    .unwrap()
    .map(Arc::new)
}

fn versions(text: &str) -> Vec<&str> {
    text.lines()
        .map(|line| line.split(' ').next().unwrap())
        .collect()
}

#[tokio::test]
async fn denied_versions_leave_listings_and_their_artefacts_are_refused_with_403() {
    let h = Harness::with(Setup {
        deny: deny(&["pkg@1.1", "pkg@v1.2"]),
        ..Setup::default()
    })
    .await;
    let spec = format!("1.0:{},1.1:{},1.2:60", 30 * DAY, 20 * DAY);
    let listing = h.get(&format!("/ml/rel/{spec}")).await;
    assert_eq!(listing.status, 200);
    assert_eq!(versions(&listing.text()), ["1.0"]);
    // Every download of one is refused, whatever its age, without asking upstream.
    for version in ["1.1", "1.2"] {
        let refused = h.get(&format!("/mz/{version}/rel/{spec}")).await;
        assert_eq!(refused.status, 403, "{version}: {refused:?}");
        assert!(refused.text().contains("denylist"), "{}", refused.text());
    }
    assert_eq!(h.upstream.count("/blob/1.1"), 0);
    assert_eq!(
        h.get(&format!("/mz/1.0/rel/{spec}")).await.text(),
        "artefact 1.0"
    );
    // A listing that names a denied version is refused too.
    assert_eq!(h.get(&format!("/mo/1.1/rel/{spec}")).await.status, 403);
    assert_eq!(h.get(&format!("/mo/1.0/rel/{spec}")).await.status, 200);
    // Another package's listing is served as it is.
    let other = h.get(&format!("/mf/rel/{spec}")).await;
    assert_eq!(versions(&other.text()), ["1.0", "1.1", "1.2"]);
    let text = h.metrics.render().unwrap();
    let count = |what: &str| {
        text.lines()
            .find(|line| {
                line.starts_with("cachedaddy_denied_total")
                    && line.contains(&format!("what=\"{what}\""))
            })
            .map(|line| line.rsplit(' ').next().unwrap().to_owned())
    };
    // Two from the listing, two from the `/mo/1.0` one (a document of its own).
    assert_eq!(count("version").as_deref(), Some("4"));
    assert_eq!(count("artefact").as_deref(), Some("2"));
    assert_eq!(count("listing").as_deref(), Some("1"));
    h.stop().await;
}

#[tokio::test]
async fn every_version_of_a_package_can_be_denied() {
    let h = Harness::with(Setup {
        deny: deny(&["pkg@*"]),
        ..Setup::default()
    })
    .await;
    let spec = format!("1.0:{},1.1:{}", 30 * DAY, 20 * DAY);
    assert_eq!(h.get(&format!("/ml/rel/{spec}")).await.text(), "");
    assert_eq!(h.get(&format!("/mz/1.0/rel/{spec}")).await.status, 403);
    h.stop().await;
}

#[tokio::test]
async fn a_denylist_and_a_minimum_release_age_hold_back_together() {
    let mut both = setup(Duration::from_secs(3 * DAY), Mode::Enforce);
    both.deny = deny(&["pkg@1.0"]);
    let h = Harness::with(both).await;
    let spec = format!("1.0:{},0.9:{},1.1:60", 30 * DAY, 40 * DAY);
    // 1.0 denied, 1.1 too young.
    assert_eq!(
        versions(&h.get(&format!("/ml/rel/{spec}")).await.text()),
        ["0.9"]
    );
    // Denied: 403; held by age: the protocol's 404.
    assert_eq!(h.get(&format!("/mz/1.0/rel/{spec}")).await.status, 403);
    assert_eq!(h.get(&format!("/mz/1.1/rel/{spec}")).await.status, 404);
    assert_eq!(h.get(&format!("/mz/0.9/rel/{spec}")).await.status, 200);
    h.stop().await;

    // Report mode reports the age but still enforces the denylist.
    let mut report = setup(Duration::from_secs(3 * DAY), Mode::Report);
    report.deny = deny(&["pkg@1.0"]);
    let h = Harness::with(report).await;
    assert_eq!(
        versions(&h.get(&format!("/ml/rel/{spec}")).await.text()),
        ["0.9", "1.1"]
    );
    assert_eq!(h.get(&format!("/mz/1.0/rel/{spec}")).await.status, 403);
    assert_eq!(h.get(&format!("/mz/1.1/rel/{spec}")).await.status, 200);
    h.stop().await;
}

#[tokio::test]
async fn a_download_only_artefact_version_names_is_refused_too() {
    let h = Harness::with(Setup {
        deny: deny(&["tool@2.0"]),
        ..Setup::default()
    })
    .await;
    // A protocol with no listing to filter (apt, OCI, TUF, Maven) names its downloads alone.
    let refused = h.get("/i/v/tool/2.0/hello").await;
    assert_eq!(refused.status, 403, "{refused:?}");
    assert!(
        refused
            .text()
            .contains("tool 2.0 is on this cache's denylist"),
        "{}",
        refused.text()
    );
    assert_eq!(
        h.upstream.count("/v/tool/2.0/hello"),
        0,
        "never asked upstream"
    );
    // Another version, or another package, goes on as usual (here to the upstream's 404).
    assert_eq!(h.get("/i/v/tool/2.1/hello").await.status, 404);
    assert_eq!(h.get("/i/v/other/2.0/hello").await.status, 404);
    h.stop().await;
}

#[tokio::test]
async fn a_request_served_as_another_path_is_judged_as_that_path() {
    let h = Harness::with(Setup {
        deny: deny(&["tool@2.0"]),
        ..Setup::default()
    })
    .await;
    // `xp/...`: served as the path its document names, here a download of a denied version,
    // which the request's own path does not say.
    let refused = h.get("/xp/h/pointer/i/v/tool/2.0/hello").await;
    assert_eq!(refused.status, 403, "{refused:?}");
    assert!(refused.text().contains("denylist"), "{}", refused.text());
    assert_eq!(h.upstream.count("/v/tool/2.0/hello"), 0);
    h.stop().await;
}
