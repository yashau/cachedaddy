//! How clients use a Hex cache (the docs, *Hex*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = base.url();
    Description {
        title: "Hex repository (Elixir and Erlang packages)".to_owned(),
        reference: "ecosystems/hex",
        clients: vec![
            ClientSetting::new("Mix", format!("export HEX_MIRROR={url}")),
            ClientSetting::new("Mix", format!("mix hex.config mirror_url {url}")),
            ClientSetting::new("rebar3", format!("export HEX_CDN={url}")),
            ClientSetting::in_file(
                "rebar3",
                "~/.config/rebar3/rebar.config",
                format!("{{rebar_packages_cdn, \"{url}\"}}."),
            ),
            ClientSetting::new(
                "mix local.hex, mix local.rebar",
                format!("export HEX_BUILDS_URL={url}"),
            ),
        ],
        credentials: vec![ClientSetting::in_file(
            "Mix",
            "~/.netrc",
            format!("machine {} login ci password $TOKEN", base.host()),
        )],
        paths: vec![
            ApiPath::read(
                "/packages/{name}",
                "A package's releases, dependencies and checksums; signed, gzipped protobuf",
            ),
            ApiPath::read(
                "/tarballs/{file}",
                "A release's tarball, `<name>-<version>.tar`, verified against its checksum",
            ),
            ApiPath::read("/names", "Every package's name; signed"),
            ApiPath::read("/versions", "Every package's versions; signed"),
            ApiPath::read(
                "/keys/{list}",
                "The signed key lists, `intermediate` and `signing`",
            ),
            ApiPath::read("/public_key", "The repository's public key"),
            ApiPath::read(
                "/docs/{file}",
                "A release's documentation, `<name>-<version>.tar.gz`",
            ),
            ApiPath::read(
                "/installs/{file}",
                "Builds of Hex and rebar3 and their lists, for `mix local.hex` and `mix local.rebar`",
            ),
        ],
    }
}
