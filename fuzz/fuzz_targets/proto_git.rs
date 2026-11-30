//! git smart HTTP: info/refs, upload-pack negotiation in pkt-lines, gzip request bodies.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> =
    LazyLock::new(|| Target::new(&cachedaddy_proto_git::Factory, "", &["github.com"]));

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
