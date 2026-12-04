//! How clients use a `NuGet` v3 feed cache (the docs, *`NuGet`*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let source = format!("{}/v3/index.json", base.url());
    Description {
        title: "NuGet v3 feed".to_owned(),
        reference: "ecosystems/nuget",
        clients: vec![
            ClientSetting::in_file(
                "dotnet, nuget.exe, Visual Studio",
                "nuget.config",
                format!(
                    "<packageSources>\n  <clear />\n  <add key=\"cache\" value=\"{source}\" />\n</packageSources>"
                ),
            ),
            ClientSetting::new(
                "dotnet",
                format!("dotnet nuget add source {source} --name cache"),
            ),
        ],
        credentials: vec![ClientSetting::new(
            "dotnet",
            "dotnet nuget update source cache --username ci --password $TOKEN \
             --store-password-in-clear-text",
        )],
        paths: vec![
            ApiPath::read(
                "/v3/index.json",
                "The feed's service index, its resources pointing at the cache",
            ),
            ApiPath::read(
                "/flat/{feed}",
                "The flat container as the service index links it (several segments): version \
                 lists, and packages kept once fetched",
            ),
            ApiPath::read(
                "/registration/{feed}",
                "Registration indexes, pages and leaves (several segments), their links pointing \
                 at the cache",
            ),
            ApiPath::read(
                "/search/{feed}",
                "Search and autocomplete (several segments), passed through to the feed",
            ),
            ApiPath::read(
                "/vulnerabilities/{feed}",
                "The vulnerability index (several segments), its files pointing at the cache",
            ),
            ApiPath::read(
                "/data/{feed}",
                "A vulnerability file or the repository signatures (several segments)",
            ),
        ],
    }
}
