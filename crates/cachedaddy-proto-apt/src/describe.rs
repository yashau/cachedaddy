//! How clients use an apt cache (the docs, *apt*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

use crate::config::AptConfig;

pub(crate) fn describe(config: &AptConfig, base: &ClientBase) -> Description {
    let url = base.url();
    let mut clients = Vec::new();
    let mut paths = Vec::new();
    for repository in &config.repositories {
        let path = repository.path.as_str();
        clients.push(ClientSetting::in_file(
            "apt, deb822 (Suites, Components and Signed-By unchanged)",
            "/etc/apt/sources.list.d/*.sources",
            format!("URIs: {url}{path}"),
        ));
        paths.push(ApiPath::read(
            format!("{path}/dists/{{file}}"),
            "`InRelease`, `Release` and the indexes below a suite (several segments)",
        ));
        paths.push(ApiPath::read(
            format!("{path}/pool/{{file}}"),
            "A package file, kept once fetched (several segments)",
        ));
        if !repository.extra_files.is_empty() {
            paths.push(ApiPath::read(
                format!("{path}/{{file}}"),
                "A signing key beside the archive (`extra_files`), revalidated after `key_ttl`",
            ));
        }
    }
    if base.prefix().is_empty() {
        clients.push(ClientSetting::in_file(
            "apt, as a proxy (sources unchanged)",
            "/etc/apt/apt.conf.d/",
            format!("Acquire::http::Proxy \"{url}/\";"),
        ));
    }
    Description {
        title: "apt repository mirror".to_owned(),
        reference: "ecosystems/apt",
        clients,
        credentials: vec![ClientSetting::in_file(
            "apt (mode 0600)",
            "/etc/apt/auth.conf.d/cachedaddy.conf",
            format!("machine {} login ci password $TOKEN", base.host_path()),
        )],
        paths,
    }
}
