//! The request heads the plain HTTP/1 path parses itself, from any client, before hyper sees the
//! connection (design.md, *A request, end to end*).
//!
//! Invariants, for any bytes:
//! - it never panics;
//! - a head it takes is a `GET` or `HEAD` that can carry no body: no `Transfer-Encoding`,
//!   `Expect` or `Upgrade`, at most one `Content-Length` and that `0`; its length lies within the
//!   bytes, ending with a line feed;
//! - the head alone parses to the same request, and so does the head followed by anything (a
//!   pipelined request), so what comes after a head never changes it;
//! - a head that is not complete stays undecided (`Partial`) or is handed to hyper, never taken
//!   as a shorter request.

#![no_main]

use cachedaddy_core::fuzzing::{H1, h1};
use http::header;

libfuzzer_sys::fuzz_target!(|bytes: &[u8]| {
    let parsed = h1(bytes);
    let H1::Head {
        method,
        headers,
        len,
        ..
    } = &parsed
    else {
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            // A complete head it did not take: handed off, never partial.
            assert!(
                !matches!(h1(&bytes[..end + 4]), H1::Head { .. }),
                "the head alone is taken, with more after it it is not"
            );
        }
        return;
    };
    assert!(*method == http::Method::GET || *method == http::Method::HEAD);
    assert!(*len <= bytes.len());
    assert!(
        bytes[..*len].ends_with(b"\n"),
        "a head ends with its blank line"
    );
    for refused in [header::TRANSFER_ENCODING, header::EXPECT, header::UPGRADE] {
        assert!(!headers.contains_key(&refused), "{refused} taken");
    }
    let lengths: Vec<_> = headers.get_all(header::CONTENT_LENGTH).iter().collect();
    assert!(lengths.len() <= 1 && lengths.iter().all(|value| *value == "0"));

    assert_eq!(h1(&bytes[..*len]), parsed, "the head alone");
    let mut more = bytes[..*len].to_vec();
    more.extend_from_slice(b"POST / HTTP/1.1\r\ncontent-length: 5\r\n\r\nhello");
    assert_eq!(h1(&more), parsed, "the head before another request");
    for cut in [*len - 1, *len / 2] {
        assert!(
            !matches!(h1(&bytes[..cut]), H1::Head { .. }),
            "a head cut at {cut} of {len} taken"
        );
    }
});
