//! How clients use a `RubyGems` cache (the docs, *`RubyGems`*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = format!("{}/", base.url());
    Description {
        title: "RubyGems gem server (compact index)".to_owned(),
        reference: "ecosystems/rubygems",
        clients: vec![
            ClientSetting::new(
                "Bundler",
                format!("bundle config set --global mirror.https://rubygems.org {url}"),
            ),
            ClientSetting::in_file("Bundler", "Gemfile", format!("source \"{url}\"")),
            ClientSetting::new(
                "RubyGems",
                format!("gem sources --add {url} --remove https://rubygems.org/"),
            ),
        ],
        credentials: vec![
            ClientSetting::new(
                "Bundler",
                format!("bundle config set --global {} ci:$TOKEN", base.host()),
            ),
            ClientSetting::new(
                "RubyGems",
                format!(
                    "gem sources --add {}://ci:$TOKEN@{}/",
                    base.scheme(),
                    base.host_path()
                ),
            ),
        ],
        paths: vec![
            ApiPath::read(
                "/versions",
                "Every gem's versions, appended to; read by range",
            ),
            ApiPath::read(
                "/info/{gem}",
                "A gem's versions, dependencies and checksums; read by range",
            ),
            ApiPath::read("/names", "Every gem's name"),
            ApiPath::read(
                "/gems/{file}",
                "A gem, `<name>-<version>[-<platform>].gem`, verified against its checksum",
            ),
            ApiPath::read(
                "/quick/Marshal.4.8/{file}",
                "A gem's specification, `<name>-<version>[-<platform>].gemspec.rz`",
            ),
            ApiPath::read("/specs.4.8.gz", "Every gem's versions, gzipped Marshal"),
            ApiPath::read(
                "/latest_specs.4.8.gz",
                "Every gem's latest versions, gzipped Marshal",
            ),
            ApiPath::read(
                "/prerelease_specs.4.8.gz",
                "Every gem's pre-release versions, gzipped Marshal",
            ),
        ],
    }
}
