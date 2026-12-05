//! RPM (`rpm-md`) repositories: `repomd.xml`, its signature planned from it, metadata files by
//! checksum or by a plain name, packages and deltas, and a `repomd.xml` read for a metadata
//! file's checksum.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_rpm::Factory,
        r#"
[[repository]]
path = "/fedora"
upstream = ["https://mirror.example.org/fedora/linux", "http://mirror.example.net/fedora/linux/"]

[[repository]]
path = "/rocky"
upstream = "https://download.rockylinux.org/pub/rocky"
paths = ["/10/**/repodata/*", "/10/**/*.rpm"]
metadata_ttl = "1m"
"#,
        &[
            "mirror.example.org",
            "mirror.example.net",
            "download.rockylinux.org",
        ],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
