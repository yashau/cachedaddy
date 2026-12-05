//! A Conan 2 remote: ping and login (synthesised), searches keyed by their own parameters,
//! revision lists, and a revision's files, its manifest checked against the revision it is
//! served under, on a private remote below a path.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_conan::Factory,
        r#"
        upstream = "https://artifactory.example.org/artifactory/api/conan/conan-remote/"
        list_ttl = "1m"
        "#,
        &["artifactory.example.org"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
