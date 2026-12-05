//! Arch Linux pacman repositories: sync databases, their signatures planned from them, packages
//! and package signatures, and a sync database (a compressed tar archive) read for a package's
//! SHA-256.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_arch::Factory,
        r#"
[[repository]]
path = "/archlinux"
upstream = ["https://geo.mirror.pkgbuild.com", "http://mirror.example.org/archlinux/"]

[[repository]]
path = "/alarm"
upstream = "http://mirror.archlinuxarm.org"
paths = ["/**"]
"#,
        &[
            "geo.mirror.pkgbuild.com",
            "mirror.example.org",
            "mirror.archlinuxarm.org",
        ],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
