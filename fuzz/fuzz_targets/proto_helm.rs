//! Helm chart repositories: `index.yaml` and its chart URL rewrite, charts by digest and origin.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_helm::Factory,
        "upstream = 'https://charts.example.org/stable'\nchart_hosts = ['github.com', '*.cdn.example.net']",
        &["charts.example.org", "github.com", "eu.cdn.example.net"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
