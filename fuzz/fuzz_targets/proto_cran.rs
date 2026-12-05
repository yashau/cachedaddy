//! A CRAN-style repository: indexes, source packages (current or archived, one entry), binary
//! packages, at any depth below two repositories, one with an upstream mirror.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_cran::Factory,
        r#"
        [[repository]]
        path = "/cran"
        upstream = ["https://cloud.r-project.org", "https://cran.example.org/cran"]

        [[repository]]
        path = "/bioc"
        upstream = "https://bioconductor.org/packages"
        package_ttl = "10m"
        "#,
        &[
            "cloud.r-project.org",
            "cran.example.org",
            "bioconductor.org",
        ],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
