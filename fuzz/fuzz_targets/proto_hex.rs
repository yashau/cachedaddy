//! A Hex repository: the registry, tarballs, documentation and the builds host's installs; a
//! tarball's checksum and release time read from its package's registry file (gzipped, signed
//! protobuf), a build's SHA-512 from its list.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_hex::Factory,
        "",
        &["repo.hex.pm", "builds.hex.pm"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
