//! Composer: p2 metadata JSON, its rewrite, and dist mirror requests resolved from it.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_composer::Factory,
        "",
        &[
            "repo.packagist.org",
            "packagist.org",
            "codeload.github.com",
            "api.github.com",
            "github.com",
        ],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
