//! How clients use a conda channel cache (the docs, *Conda*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

/// Where Anaconda's `defaults` channels (`pkgs/main`, `pkgs/r`, ...) are, which conda names with
/// `default_channels` rather than `channel_alias`.
pub(crate) const DEFAULTS: &str = "https://repo.anaconda.com";

pub(crate) fn describe(base: &ClientBase, upstream: &str) -> Description {
    let url = base.url();
    let condarc = if upstream == DEFAULTS {
        format!("default_channels:\n  - {url}/pkgs/main\n  - {url}/pkgs/r")
    } else {
        format!("channel_alias: {url}")
    };
    Description {
        title: "conda channels".to_owned(),
        reference: "ecosystems/conda",
        clients: vec![
            ClientSetting::in_file("conda, mamba, micromamba", ".condarc", condarc),
            ClientSetting::in_file(
                "pixi",
                "~/.pixi/config.toml",
                format!("[mirrors]\n\"{upstream}\" = [\"{url}\"]"),
            ),
        ],
        credentials: Vec::new(),
        paths: vec![
            ApiPath::read(
                "/{channel}/{subdir}/repodata.json",
                "A subdir's repodata (also `.zst`, `.bz2`, `current_repodata.json`, \
                 `run_exports.json`); the channel may be several segments (`pkgs/main`)",
            ),
            ApiPath::read(
                "/{channel}/{subdir}/repodata_shards.msgpack.zst",
                "The subdir's shard index (CEP 16); each shard is at `<sha256>.msgpack.zst` \
                 beside it",
            ),
            ApiPath::read(
                "/{channel}/{subdir}/{file}",
                "A package (`.conda` or `.tar.bz2`), verified against the `sha256` its shard \
                 names",
            ),
            ApiPath::read(
                "/{channel}/channeldata.json",
                "The channel's summary of its packages",
            ),
        ],
    }
}
