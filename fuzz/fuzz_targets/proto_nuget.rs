//! `NuGet` v3 feeds: the service index, registration and vulnerability index rewrites, the flat
//! container's packages by link, search passed through.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_nuget::Factory,
        "upstream = 'https://api.example.org/v3/index.json'\nresource_hosts = ['search.example.org', 'cdn.example.net']",
        &["api.example.org", "search.example.org", "cdn.example.net"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
