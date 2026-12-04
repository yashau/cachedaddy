//! Terraform and `OpenTofu` registries: the provider mirror's documents written from the registry
//! protocol's, packages and module archives planned from their download documents, module
//! locations pointed at the cache.
//!
//! Input: a request and a document, framed as `cachedaddy_fuzz::protocol` describes.

#![no_main]

use std::sync::LazyLock;

use cachedaddy_fuzz::protocol::Target;

static TARGET: LazyLock<Target> = LazyLock::new(|| {
    Target::new(
        &cachedaddy_proto_terraform::Factory,
        "git = { 'github.com' = '/github' }\n\
         [[registry]]\nhost = 'registry.example.com'\n\
         modules = 'https://registry.example.com/api/modules'\n\
         download_hosts = ['dl.example.com']\ncredentials = true",
        &[
            "registry.terraform.io",
            "registry.opentofu.org",
            "registry.example.com",
            "releases.hashicorp.com",
            "github.com",
            "dl.example.com",
        ],
    )
});

libfuzzer_sys::fuzz_target!(|data: &[u8]| TARGET.run(data));
