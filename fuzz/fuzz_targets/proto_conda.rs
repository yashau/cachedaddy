//! Conda channels: the channel layout, a package's shard found through the shard index, a
//! package's digest and release time read from its shard (zstd-compressed msgpack).
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_conda::Factory,
        "upstream = 'https://conda.anaconda.org'",
        &["conda.anaconda.org"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
