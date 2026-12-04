//! The release times of a listing and a version document, and a listing without held versions.

use std::time::{Duration, SystemTime};

use cachedaddy_api::{Error, Released};
use serde_json::{Value, json};

use super::{listing_times, version_times, withhold_listing};

/// A listing as pub.dev writes one (its archive URLs already the cache's): a pre-release newer
/// than the newest release, a retracted release, one version without `published` and one whose
/// `published` is not a time.
fn listing() -> String {
    concat!(
        r#"{"name":"demo","isDiscontinued":false,"#,
        r#""latest":{"version":"2.1.0","pubspec":{"name":"demo","version":"2.1.0"},"archive_url":"https://cache.example.org/pub/packages/demo/versions/2.1.0.tar.gz","published":"2026-12-03T10:00:00.000Z"},"#,
        r#""versions":["#,
        r#"{"version":"1.0.0","pubspec":{"name":"demo"},"archive_url":"u1"},"#,
        r#"{"version":"1.9.0","pubspec":{"name":"demo"},"archive_url":"u2","published":"2026-01-02T03:04:05.123456Z"},"#,
        r#"{"version":"2.0.0","retracted":true,"pubspec":{"name":"demo"},"archive_url":"u3","published":"2026-06-01T00:00:00Z"},"#,
        r#"{"version":"2.1.0","pubspec":{"name":"demo","version":"2.1.0"},"archive_url":"https://cache.example.org/pub/packages/demo/versions/2.1.0.tar.gz","published":"2026-12-03T10:00:00.000Z"},"#,
        r#"{"version":"3.0.0-dev.1","pubspec":{"name":"demo"},"archive_url":"u5","published":"2026-12-04T01:00:00Z"},"#,
        r#"{"version":"1.9.1+2","pubspec":{"name":"demo"},"archive_url":"u6","published":"yesterday"}"#,
        r#"]}"#
    )
    .to_owned()
}

fn at(seconds: u64, nanos: u32) -> Released {
    Released::At(SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos))
}

fn held(versions: &[&str]) -> Vec<String> {
    versions.iter().map(|&version| version.to_owned()).collect()
}

fn versions(document: &[u8]) -> Vec<String> {
    let value: Value = serde_json::from_slice(document).unwrap();
    value["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|version| version["version"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn each_version_is_dated_by_published_and_one_without_is_let_through() {
    let times = listing_times(listing().as_bytes()).unwrap();
    assert_eq!(
        times,
        [
            // No `published`: released at the epoch, so never held.
            ("1.0.0".to_owned(), at(0, 0)),
            ("1.9.0".to_owned(), at(1_767_323_045, 123_456_000)),
            ("2.0.0".to_owned(), at(1_780_272_000, 0)),
            ("2.1.0".to_owned(), at(1_796_292_000, 0)),
            ("3.0.0-dev.1".to_owned(), at(1_796_346_000, 0)),
            // A `published` that is no time cannot be judged: held.
            ("1.9.1+2".to_owned(), Released::Unknown),
        ]
    );
    // `published: null` is no time either way: let through.
    assert_eq!(
        listing_times(br#"{"versions":[{"version":"1.0.0","published":null}]}"#).unwrap(),
        [("1.0.0".to_owned(), at(0, 0))]
    );
    // A listing without versions lists none; one that is not a listing is refused.
    assert_eq!(listing_times(br#"{"name":"demo"}"#).unwrap(), []);
    for bad in [
        &b""[..],
        b"[]",
        br#"{"versions":{}}"#,
        br#"{"versions":[1]}"#,
    ] {
        assert!(
            matches!(listing_times(bad), Err(Error::Invalid(_))),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn a_version_document_is_dated_alike() {
    let document =
        br#"{"version":"2.1.0","pubspec":{},"archive_url":"u","published":"2026-12-03T10:00:00Z"}"#;
    assert_eq!(
        version_times(document).unwrap(),
        [("2.1.0".to_owned(), at(1_796_292_000, 0))]
    );
    assert_eq!(
        version_times(br#"{"version":"2.1.0"}"#).unwrap(),
        [("2.1.0".to_owned(), at(0, 0))]
    );
    assert!(version_times(b"[1]").is_err());
}

#[test]
fn held_versions_leave_the_listing_and_latest_moves_to_the_newest_release_left() {
    let out = withhold_listing(listing().as_bytes(), &held(&["2.1.0", "3.0.0-dev.1"])).unwrap();
    assert_eq!(versions(&out), ["1.0.0", "1.9.0", "2.0.0", "1.9.1+2"]);
    let value: Value = serde_json::from_slice(&out).unwrap();
    // 2.0.0 is newer, but retracted: 1.9.1+2 is the newest release that is not.
    assert_eq!(value["latest"]["version"], json!("1.9.1+2"));
    assert_eq!(value["latest"]["archive_url"], json!("u6"));
    // Every other member as it was, in its order.
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.starts_with(r#"{"name":"demo","isDiscontinued":false,"latest":{"version":"1.9.1+2""#),
        "{text}"
    );
    assert!(text.contains(
        r#"{"version":"1.9.0","pubspec":{"name":"demo"},"archive_url":"u2","published":"2026-01-02T03:04:05.123456Z"}"#
    ));
}

#[test]
fn latest_stays_when_it_is_not_held() {
    let out = withhold_listing(listing().as_bytes(), &held(&["3.0.0-dev.1", "1.9.1+2"])).unwrap();
    assert_eq!(versions(&out), ["1.0.0", "1.9.0", "2.0.0", "2.1.0"]);
    let value: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(value["latest"]["version"], json!("2.1.0"));
}

#[test]
fn latest_prefers_a_version_not_retracted_then_a_release() {
    // A retracted release and a pre-release left: the pre-release, which is not retracted.
    let document = concat!(
        r#"{"latest":{"version":"2.0.0"},"versions":["#,
        r#"{"version":"1.0.0","retracted":true},{"version":"1.1.0-beta"},{"version":"2.0.0"}]}"#
    );
    let out = withhold_listing(document.as_bytes(), &held(&["2.0.0"])).unwrap();
    let value: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(value["latest"]["version"], json!("1.1.0-beta"));
    // A version semantic versioning cannot read ranks below every other.
    let document = r#"{"latest":{"version":"2.0.0"},"versions":[{"version":"1.0.0"},{"version":"odd"},{"version":"2.0.0"}]}"#;
    let out = withhold_listing(document.as_bytes(), &held(&["2.0.0"])).unwrap();
    let value: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(value["latest"]["version"], json!("1.0.0"));
}

#[test]
fn a_listing_with_every_version_held_is_refused() {
    let all = held(&["1.0.0", "1.9.0", "2.0.0", "2.1.0", "3.0.0-dev.1", "1.9.1+2"]);
    assert!(matches!(
        withhold_listing(listing().as_bytes(), &all),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        withhold_listing(b"[]", &all),
        Err(Error::Invalid(_))
    ));
}
