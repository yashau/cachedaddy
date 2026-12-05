//! A Chef Supermarket: the universe, cookbook and version documents rewritten to point their API
//! links at the cache (in either spelling of the upstream's URL), versions by dots or
//! underscores, archives.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_chef::Factory,
        "",
        &["supermarket.chef.io"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
