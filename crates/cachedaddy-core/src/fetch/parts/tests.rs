//! Unit tests of fetching in parts: which objects qualify, `Content-Range` parsing and the
//! contiguous prefix.

use cachedaddy_api::ByteSize;
use http::{HeaderMap, HeaderValue};

use super::{Progress, Shape, Validator, content_range, shape};
use crate::settings::Fetch;

fn headers(fields: &[(&'static str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in fields {
        map.append(*name, HeaderValue::from_str(value).unwrap());
    }
    map
}

fn fetch() -> Fetch {
    Fetch {
        parts: 4,
        part_size: ByteSize(1 << 20),
        parts_above: ByteSize(4 << 20),
        ..Fetch::default()
    }
}

#[test]
fn an_object_is_fetched_in_parts_only_when_large_ranged_and_validated() {
    let big = (8u64 << 20).to_string();
    let ranged = |extra: &[(&'static str, &str)]| {
        let mut fields = vec![("content-length", big.as_str()), ("accept-ranges", "bytes")];
        fields.extend_from_slice(extra);
        headers(&fields)
    };
    assert_eq!(
        shape(&fetch(), &ranged(&[("etag", "\"v1\"")])),
        Some(Shape {
            size: 8 << 20,
            validator: Validator::ETag("\"v1\"".to_owned()),
            part: 1 << 20,
        })
    );
    // A weak ETag cannot go in If-Range: Last-Modified instead, or nothing.
    let date = "Sun, 29 Nov 2026 10:00:00 GMT";
    assert_eq!(
        shape(
            &fetch(),
            &ranged(&[("etag", "W/\"v1\""), ("last-modified", date)])
        )
        .map(|s| s.validator),
        Some(Validator::LastModified(date.to_owned()))
    );
    assert_eq!(shape(&fetch(), &ranged(&[("etag", "W/\"v1\"")])), None);
    assert_eq!(shape(&fetch(), &ranged(&[])), None, "no validator");
    // No ranges offered, or another unit.
    let plain = headers(&[("content-length", &big), ("etag", "\"v1\"")]);
    assert_eq!(shape(&fetch(), &plain), None);
    let none = ranged(&[("etag", "\"v1\""), ("accept-ranges", "none")]);
    assert!(shape(&fetch(), &none).is_some(), "bytes is among them");
    let only_none = headers(&[
        ("content-length", &big),
        ("accept-ranges", "none"),
        ("etag", "\"v1\""),
    ]);
    assert_eq!(shape(&fetch(), &only_none), None);
    // Coded, or no length.
    assert_eq!(
        shape(
            &fetch(),
            &ranged(&[("etag", "\"v1\""), ("content-encoding", "gzip")])
        ),
        None
    );
    let unsized_ = headers(&[("accept-ranges", "bytes"), ("etag", "\"v1\"")]);
    assert_eq!(shape(&fetch(), &unsized_), None);
    // Too small, or parts turned off.
    let small = headers(&[
        ("content-length", "4194303"),
        ("accept-ranges", "bytes"),
        ("etag", "\"v1\""),
    ]);
    assert_eq!(shape(&fetch(), &small), None);
    let whole = Fetch {
        parts: 1,
        ..fetch()
    };
    assert_eq!(shape(&whole, &ranged(&[("etag", "\"v1\"")])), None);
}

#[test]
fn content_ranges_parse() {
    let parsed = |value| content_range(&headers(&[("content-range", value)]));
    assert_eq!(parsed("bytes 0-9/100"), Some((0, 9, 100)));
    assert_eq!(parsed("bytes 10-19/20"), Some((10, 19, 20)));
    assert_eq!(parsed("bytes 0-9/*"), None, "a length is needed");
    assert_eq!(parsed("bytes */100"), None);
    assert_eq!(parsed("items 0-9/100"), None);
}

#[test]
fn the_prefix_grows_only_as_parts_join_up() {
    let mut progress = Progress::new(25, 10);
    assert_eq!(progress.parts(), 3);
    assert_eq!(progress.span(2), (20, 25));
    progress.record(1, 10);
    progress.record(2, 3);
    assert_eq!(progress.prefix(), 0, "nothing from byte 0 yet");
    progress.record(0, 4);
    assert_eq!(progress.prefix(), 4);
    progress.record(0, 6);
    assert_eq!(progress.prefix(), 23, "parts 0 and 1, and part 2's start");
    progress.record(2, 2);
    assert_eq!(progress.prefix(), 25);
}
