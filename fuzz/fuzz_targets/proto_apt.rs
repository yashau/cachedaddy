//! apt: suite and pool paths, `by-hash`, `Release`, `InRelease` and `Packages`.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_apt::Factory,
        r#"
[[repository]]
path = "/ubuntu"
upstream = ["http://archive.ubuntu.com/ubuntu", "http://mirror.example.org/ubuntu/"]

[[repository]]
path = "/flat"
upstream = "https://deb.example.org/repo"
paths = ["/**"]
"#,
        &[
            "archive.ubuntu.com",
            "mirror.example.org",
            "deb.example.org",
        ],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
