//! How clients use a crates cache (the docs, *crates*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase, auth_required: bool) -> Description {
    let index = format!("sparse+{}/index/", base.url());
    let mut credentials = vec![
        ClientSetting::in_file(
            "cargo",
            ".cargo/config.toml",
            format!(
                "[registries.cache]\nindex = \"{index}\"\n\n[registry]\n\
                 global-credential-providers = [\"cargo:token\"]"
            ),
        ),
        ClientSetting::new("cargo", "CARGO_REGISTRIES_CACHE_TOKEN=$TOKEN"),
    ];
    if !auth_required {
        // cargo sends its token only to a registry whose config.json says so.
        credentials.clear();
    }
    Description {
        title: "crates registry (sparse index)".to_owned(),
        reference: "ecosystems/crates",
        clients: vec![ClientSetting::in_file(
            "cargo",
            ".cargo/config.toml",
            format!(
                "[source.crates-io]\nreplace-with = \"cache\"\n\n[source.cache]\n\
                 registry = \"{index}\""
            ),
        )],
        credentials,
        paths: vec![
            ApiPath::read(
                "/index/config.json",
                "The registry's configuration, pointing cargo at the cache",
            ),
            ApiPath::read(
                "/index/{file}",
                "An index file: `1/a`, `2/ab`, `3/a/abc`, `se/rd/serde` (several segments)",
            ),
            ApiPath::read(
                "/crates/{name}/{version}/{sha256}/download",
                "A crate file, verified against its checksum",
            ),
            ApiPath::read("/crates/{name}/{version}/download", "A crate file"),
            ApiPath::read("/api/v1/crates", "`cargo search`, passed through uncached"),
        ],
    }
}
