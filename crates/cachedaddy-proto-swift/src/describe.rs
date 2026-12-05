//! How clients use a Swift package registry cache (the docs, *Swift package registry*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description, Method};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = base.url();
    Description {
        title: "Swift package registry".to_owned(),
        reference: "ecosystems/swift",
        clients: vec![
            ClientSetting::new(
                "SwiftPM",
                format!("swift package-registry set --global {url}"),
            ),
            ClientSetting::in_file(
                "SwiftPM",
                "~/.swiftpm/configuration/registries.json",
                format!(
                    "{{\"version\": 1, \"registries\": {{\"[default]\": {{\"url\": \"{url}\"}}}}}}"
                ),
            ),
            ClientSetting::new(
                "SwiftPM, packages named by their source URL",
                "swift package resolve --replace-scm-with-registry",
            ),
        ],
        credentials: vec![
            ClientSetting::new(
                "SwiftPM",
                format!("swift package-registry login {url} --token $TOKEN --no-confirm"),
            ),
            ClientSetting::in_file(
                "SwiftPM",
                "~/.netrc",
                format!("machine {} login ci password $TOKEN", base.host()),
            ),
        ],
        paths: vec![
            ApiPath::read(
                "/{scope}/{name}",
                "A package's releases; `.json` may be appended, and a registry's page links are \
                 followed",
            ),
            ApiPath::read(
                "/{scope}/{name}/{version}",
                "A release's metadata, with its source archive's checksum and signature",
            ),
            ApiPath::read(
                "/{scope}/{name}/{version}/Package.swift",
                "A release's manifest; `?swift-version=` names a version-specific one",
            ),
            ApiPath::read(
                "/{scope}/{name}/{version}.zip",
                "A release's source archive, verified against its metadata's checksum",
            ),
            ApiPath::read(
                "/identifiers",
                "The packages registered for `?url=`, a source repository's URL",
            ),
            ApiPath::read("/availability", "Says the registry is available"),
            ApiPath::with(
                "/login",
                &[Method::Post],
                "Answers 200 to a client whose credentials the cache's auth schemes allow (`swift \
                 package-registry login`)",
            ),
        ],
    }
}
