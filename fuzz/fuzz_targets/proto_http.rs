//! The generic HTTP cache: path patterns and query handling.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_http::Factory,
        r#"
upstream = "https://example.org/base/"
paths = ["/**"]
"#,
        &["example.org"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
