//! A hosted pub repository: package listings rewritten to point archives at the cache and
//! written again without the versions a minimum release age holds (dated by `published`),
//! advisories, archives by version and digest, listings read for an archive's SHA-256.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> =
    LazyLock::new(|| Target::new(&cachedaddy_proto_pub::Factory, "", &["pub.dev"]));

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
