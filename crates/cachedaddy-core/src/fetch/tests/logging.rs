//! What the fetcher logs: the access line's fields (the entry, when it and the one it replaced
//! were fetched, the cache result, the upstream time) and warnings given at most once a minute.

use std::time::{Duration, SystemTime};

use super::Harness;

/// The access lines' fields, as JSON, waiting for `count` of them.
pub(super) async fn access_fields(
    captured: &crate::tests::Captured,
    count: usize,
) -> Vec<serde_json::Value> {
    crate::tests::access::access_lines(captured, count)
        .await
        .iter()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["fields"].clone())
        .collect()
}

/// When an entry was fetched, in milliseconds since the epoch, as access lines write it.
fn epoch_ms(at: SystemTime) -> u64 {
    u64::try_from(
        at.duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

#[tokio::test]
async fn the_access_line_names_the_entry_and_when_it_and_the_one_it_replaced_were_fetched() {
    let (captured, _logging) = crate::tests::access::capture();
    let h = Harness::new().await;
    // A first fetch, then a hit; `m/` is fresh for no time, so its second request refetches.
    for path in ["/i/checked", "/i/checked", "/m/checked", "/m/checked"] {
        assert_eq!(h.get(path).await.status, 200, "{path}");
    }
    let fields = access_fields(&captured, 4).await;
    assert_eq!(fields.len(), 4, "{fields:#?}");
    let immutable = h
        .metadata
        .get_entry(Harness::key("/i/checked"))
        .await
        .unwrap()
        .unwrap();
    let results: Vec<&str> = fields
        .iter()
        .map(|f| f["result"].as_str().unwrap())
        .collect();
    assert_eq!(results, ["miss", "hit", "miss", "miss"], "{fields:#?}");
    let keys: Vec<&str> = fields.iter().map(|f| f["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["i/checked", "i/checked", "m/checked", "m/checked"]);
    // A first fetch names no entry fetched before; a hit names the one it served.
    assert_eq!(fields[0].get("fetched_at_ms"), None, "{fields:#?}");
    assert_eq!(fields[0].get("stale_fetched_at_ms"), None, "{fields:#?}");
    assert_eq!(fields[1]["fetched_at_ms"], epoch_ms(immutable.fetched_at));
    assert_eq!(fields[2].get("stale_fetched_at_ms"), None, "{fields:#?}");
    // A refetch names when the entry it replaced was fetched.
    let first = fields[3]["stale_fetched_at_ms"]
        .as_u64()
        .expect("the stale entry's time");
    let replaced = h
        .metadata
        .get_entry(Harness::key("/m/checked"))
        .await
        .unwrap()
        .unwrap();
    assert!(first <= epoch_ms(replaced.fetched_at), "{fields:#?}");
    h.stop().await;
}

#[tokio::test]
async fn an_unreachable_upstream_with_nothing_cached_is_warned_of_once_a_minute() {
    let captured = crate::tests::Captured::default();
    let writer = captured.clone();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let h = Harness::new().await;
    for n in 0..3 {
        assert_eq!(h.get(&format!("/z/{n}")).await.status, 502);
    }
    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let warnings: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("nothing is cached to serve instead"))
        .collect();
    assert_eq!(warnings.len(), 1, "one per host a minute: {warnings:#?}");
    for field in [
        "\"level\":\"WARN\"",
        "\"cache\":\"test\"",
        "\"host\":\"127.0.0.1\"",
        "\"status\":502",
        "Connection refused",
    ] {
        assert!(
            warnings[0].contains(field),
            "{field} missing from {}",
            warnings[0]
        );
    }
    h.stop().await;
}

#[tokio::test]
async fn a_redirect_refused_for_its_host_is_counted_and_warned_of_once_a_minute() {
    let captured = crate::tests::Captured::default();
    let writer = captured.clone();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let h = Harness::new().await;
    for _ in 0..3 {
        assert_eq!(h.get("/i/away").await.status, 502);
    }
    assert_eq!(h.metric("cachedaddy_upstream_redirects_refused_total"), 3);
    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let warnings: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("a redirect to a host this cache may not reach was refused"))
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "one per cache and host a minute: {warnings:#?}"
    );
    for field in [
        "\"level\":\"WARN\"",
        "\"cache\":\"test\"",
        "\"host\":\"elsewhere.invalid\"",
        "fetch.redirect_hosts",
    ] {
        assert!(
            warnings[0].contains(field),
            "{field} missing from {}",
            warnings[0]
        );
    }
    // A redirect the cache follows is neither.
    assert_eq!(h.get("/i/away-allowed").await.status, 200);
    assert_eq!(h.metric("cachedaddy_upstream_redirects_refused_total"), 3);
    h.stop().await;
}

#[tokio::test]
async fn the_access_line_names_the_cache_result_and_the_upstream_time() {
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
    let h = Harness::new().await;
    h.get("/i/hello").await;
    h.get("/i/hello").await;
    h.get("/i/missing").await;
    h.get("/i/missing").await;
    let mut lines = Vec::new();
    for _ in 0..50 {
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        lines = text
            .lines()
            .filter(|l| l.contains("\"target\":\"cachedaddy::access\""))
            .map(str::to_owned)
            .collect();
        if lines.len() == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(lines.len(), 4, "{lines:#?}");
    let results: Vec<bool> = [
        "\"result\":\"miss\"",
        "\"result\":\"hit\"",
        "\"result\":\"miss\"",
        "\"result\":\"negative\"",
    ]
    .iter()
    .zip(&lines)
    .map(|(want, line)| line.contains(want))
    .collect();
    assert_eq!(results, [true; 4], "{lines:#?}");
    assert!(lines[0].contains("\"upstream_ms\":"), "{}", lines[0]);
    assert!(
        !lines[1].contains("upstream_ms"),
        "a hit asks nobody: {}",
        lines[1]
    );
    h.stop().await;
}

#[tokio::test]
async fn the_access_line_names_upstreams_status_and_the_cause_of_every_5xx() {
    let (captured, _logging) = crate::tests::access::capture();
    let h = Harness::new().await;
    // The path, the status served, upstream's status, and the start of the cause logged.
    let cases: [(&str, u16, Option<u64>, Option<&str>); 6] = [
        ("/i/hello", 200, Some(200), None),
        // Upstream rejected the request: passed on, and nothing failed.
        ("/i/rejected/400", 400, Some(400), None),
        // A redirect the cache does not follow.
        (
            "/i/moved/300",
            502,
            Some(300),
            Some("bad gateway: upstream answered 300 multiple choices"),
        ),
        // Upstream refused the cache's credentials.
        (
            "/i/denied/403/i",
            502,
            Some(403),
            Some("bad gateway: upstream answered 403 Forbidden"),
        ),
        // Upstream's own 5xx, passed through.
        (
            "/p/rejected-bare/503",
            503,
            Some(503),
            Some("upstream answered 503 Service Unavailable"),
        ),
        // Upstream never answered.
        ("/z/nobody", 502, None, Some("bad gateway: ")),
    ];
    for (path, status, _, _) in &cases {
        assert_eq!(h.get(path).await.status, *status, "{path}");
    }
    let fields = access_fields(&captured, cases.len()).await;
    assert_eq!(fields.len(), cases.len(), "{fields:#?}");
    for ((path, _, upstream, error), line) in cases.iter().zip(&fields) {
        assert_eq!(line["path"], *path, "{fields:#?}");
        assert_eq!(
            line.get("upstream_status")
                .and_then(serde_json::Value::as_u64),
            *upstream,
            "{path}: {line:#}"
        );
        match error {
            Some(error) => {
                let logged = line["error"].as_str().unwrap_or_default();
                assert!(logged.starts_with(error), "{path}: {line:#}");
            }
            None => assert_eq!(line.get("error"), None, "{path}: {line:#}"),
        }
    }
    h.stop().await;
}
