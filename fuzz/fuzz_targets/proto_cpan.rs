//! A CPAN tree: indexes, an author directory's `CHECKSUMS`, distributions (verified against the
//! SHA-256 the `CHECKSUMS` beside them names, read from a Perl hash literal) and documentation,
//! at any depth below two repositories, one with an upstream mirror.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_cpan::Factory,
        r#"
        [[repository]]
        path = "/cpan"
        upstream = ["https://www.cpan.org", "https://cpan.example.org/CPAN"]

        [[repository]]
        path = "/darkpan"
        upstream = "https://darkpan.example.org/pan"
        index_ttl = "1m"
        "#,
        &["www.cpan.org", "cpan.example.org", "darkpan.example.org"],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
