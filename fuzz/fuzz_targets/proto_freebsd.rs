//! FreeBSD pkg: `meta.conf`, catalogue archives, packages by hash or by version, `Latest/`.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_freebsd::Factory,
        r#"
[[repository]]
path = "/freebsd"
upstream = ["https://pkg.FreeBSD.org", "http://mirror.example.org/freebsd/"]

[[repository]]
path = "/"
upstream = "https://packages.example.org/poudriere/14amd64-default"
paths = ["/**"]
"#,
        &[
            "pkg.freebsd.org",
            "mirror.example.org",
            "packages.example.org",
        ],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
