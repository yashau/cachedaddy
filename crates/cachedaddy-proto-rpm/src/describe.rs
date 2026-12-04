//! How clients use an RPM cache (the docs, *RPM*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

use crate::config::RpmConfig;

pub(crate) fn describe(config: &RpmConfig, base: &ClientBase) -> Description {
    let url = base.url();
    let mut clients = Vec::new();
    let mut paths = Vec::new();
    for repository in &config.repositories {
        let path = repository.path.as_str();
        clients.push(ClientSetting::in_file(
            "dnf, yum (in place of metalink= or mirrorlist=; gpgcheck unchanged)",
            "/etc/yum.repos.d/*.repo",
            format!("baseurl={url}{path}/<the path below the tree>"),
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{repository}}/repodata/repomd.xml"),
            "A repository's metadata index; `{repository}` is its path below the tree",
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{repository}}/repodata/{{file}}"),
            "A metadata file, verified against `repomd.xml`, or its signature",
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{package}}"),
            "A package (`.rpm`, several segments), kept once fetched",
        ));
    }
    if base.prefix().is_empty() {
        clients.push(ClientSetting::in_file(
            "dnf, yum, as a proxy (http:// baseurls of the upstream hosts)",
            "/etc/dnf/dnf.conf",
            format!("proxy={url}/"),
        ));
    }
    Description {
        title: "RPM repository mirror".to_owned(),
        reference: "ecosystems/rpm",
        clients,
        credentials: Vec::new(),
        paths,
    }
}
