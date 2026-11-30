//! Maven: repository layout paths, maven-metadata.xml, checksums, snapshots.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_maven::Factory,
        "",
        &["repo.maven.apache.org"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
