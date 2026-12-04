//! How clients use a Go modules cache (the docs, *Go modules*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    Description {
        title: "Go module proxy".to_owned(),
        reference: "ecosystems/go",
        clients: vec![ClientSetting::new("go", format!("GOPROXY={}", base.url()))],
        credentials: vec![ClientSetting::in_file(
            "go",
            "~/.netrc",
            format!("machine {} login ci password $TOKEN", base.authority()),
        )],
        paths: vec![
            ApiPath::read(
                "/{module}/@v/list",
                "A module's versions; `{module}` is the case-encoded module path (several \
                 segments)",
            ),
            ApiPath::read("/{module}/@v/{version}.info", "A version's metadata"),
            ApiPath::read("/{module}/@v/{version}.mod", "A version's go.mod"),
            ApiPath::read("/{module}/@v/{version}.zip", "A version's source"),
            ApiPath::read("/{module}/@latest", "The latest version"),
            ApiPath::read(
                "/sumdb/{database}/supported",
                "Says the checksum database is proxied",
            ),
            ApiPath::read(
                "/sumdb/{database}/lookup/{module_version}",
                "The checksum database's record of `<module>@<version>`",
            ),
            ApiPath::read(
                "/sumdb/{database}/tile/{tile}",
                "A tile of the checksum database's log (several segments)",
            ),
            ApiPath::read(
                "/sumdb/{database}/latest",
                "The log's latest signed tree head",
            ),
        ],
    }
}
