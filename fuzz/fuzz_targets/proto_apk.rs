//! Alpine apk repositories: indexes (`APKINDEX.tar.gz`, `Packages.adb`), packages split into a
//! name for their group, and the paths a repository's allowlist admits or refuses.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_apk::Factory,
        r#"
[[repository]]
path = "/alpine"
upstream = ["https://dl-cdn.alpinelinux.org/alpine", "http://mirror.example.org/alpine/"]

[[repository]]
path = "/edge"
upstream = "https://apk.example.org/edge"
paths = ["/main/**", "/community/*/APKINDEX.tar.gz"]
index_ttl = "1m"
"#,
        &[
            "dl-cdn.alpinelinux.org",
            "mirror.example.org",
            "apk.example.org",
        ],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
