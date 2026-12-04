//! A `RubyGems` gem server: the compact index, gems and gemspecs, the Marshal indexes; gem file
//! names split into a gem and a version, info files read for checksums and release times.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> =
    LazyLock::new(|| Target::new(&cachedaddy_proto_rubygems::Factory, "", &["rubygems.org"]));

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
