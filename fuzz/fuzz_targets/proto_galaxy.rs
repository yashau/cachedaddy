//! An Ansible Galaxy server's v3 API: the API root, pages of collections and versions, a
//! version's document (its links pointed at the cache, its artefact's SHA-256 read) and
//! artefacts, below two repositories, one with an upstream mirror and one below a private
//! server's `api/galaxy/`.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_galaxy::Factory,
        r#"
        [[repository]]
        path = "/galaxy"
        upstream = ["https://galaxy.ansible.com", "https://galaxy-mirror.example.org/root"]

        [[repository]]
        path = "/hub"
        upstream = "https://hub.example.org"
        index_ttl = "1m"
        "#,
        &[
            "galaxy.ansible.com",
            "galaxy-mirror.example.org",
            "hub.example.org",
        ],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
