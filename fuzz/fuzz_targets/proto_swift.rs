//! A Swift package registry: paths taken apart into scopes, names and versions, release lists
//! and `Link` fields pointed at the cache, release metadata read for an archive's checksum.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_swift::Factory,
        "upstream = 'https://registry.example.org/api/registry/swift'",
        &["registry.example.org"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
