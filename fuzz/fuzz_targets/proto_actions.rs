//! The GitHub Actions cache: twirp JSON calls, Azure Blob uploads and block lists, signed URLs.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_actions::Factory,
        r#"
signing_key = "0123456789abcdef0123456789abcdef"
"#,
        &["results-receiver.actions.githubusercontent.com"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
