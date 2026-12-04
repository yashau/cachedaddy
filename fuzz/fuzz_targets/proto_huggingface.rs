//! The Hugging Face Hub: files at a commit or a branch (planned from the revision's document),
//! API documents, and the file listing's rewrite.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_huggingface::Factory,
        "metadata_ttl = '5m'",
        &["huggingface.co"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
