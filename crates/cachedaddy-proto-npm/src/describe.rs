//! How clients use an npm cache (the docs, *npm*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description, Method};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = base.url();
    Description {
        title: "npm registry".to_owned(),
        reference: "ecosystems/npm",
        clients: vec![
            ClientSetting::new("npm", format!("npm config set registry {url}/")),
            ClientSetting::in_file("pnpm", ".npmrc", format!("registry={url}/")),
            ClientSetting::new("Yarn 1", format!("yarn config set registry {url}/")),
            ClientSetting::in_file(
                "Yarn 2+",
                ".yarnrc.yml",
                format!("npmRegistryServer: \"{url}\""),
            ),
            ClientSetting::in_file(
                "bun",
                "bunfig.toml",
                format!("[install] registry = \"{url}/\""),
            ),
        ],
        credentials: vec![ClientSetting::in_file(
            "npm, pnpm",
            ".npmrc",
            format!("//{}/:_authToken=$TOKEN", base.host_path()),
        )],
        paths: vec![
            ApiPath::read(
                "/{package}",
                "A packument: every version of a package (a scoped name as `@scope%2fname`)",
            ),
            ApiPath::read(
                "/{package}/{version}",
                "One version's document, by version or dist-tag",
            ),
            ApiPath::read("/{package}/-/{file}", "A tarball, kept once fetched"),
            ApiPath::read("/-/package/{package}/dist-tags", "A package's dist-tags"),
            ApiPath::read("/-/npm/v1/keys", "The registry's signing keys"),
            ApiPath::read(
                "/-/npm/v1/attestations/{spec}",
                "A version's attestations, `<name>@<version>`",
            ),
            ApiPath::with(
                "/-/npm/v1/security/advisories/bulk",
                &[Method::Post],
                "`npm audit`, passed through uncached",
            ),
            ApiPath::read("/-/v1/search", "`npm search`, passed through uncached"),
        ],
    }
}
