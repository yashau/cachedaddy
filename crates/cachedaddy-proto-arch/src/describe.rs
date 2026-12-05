//! How clients use an arch cache (the docs, *Arch Linux*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

use crate::config::ArchConfig;

pub(crate) fn describe(config: &ArchConfig, base: &ClientBase) -> Description {
    let url = base.url();
    let mut clients = Vec::new();
    let mut paths = Vec::new();
    for repository in &config.repositories {
        let path = repository.path.as_str();
        clients.push(ClientSetting::in_file(
            "pacman",
            "/etc/pacman.d/mirrorlist",
            format!("Server = {url}{path}/$repo/os/$arch"),
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{repository}}/{{repo}}.db"),
            "A repository's sync database (also `.files`, and either's `.sig`); `{repository}` \
             is `<repo>/os/<arch>` on an Arch Linux mirror",
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{repository}}/{{package}}"),
            "A package (`.pkg.tar.zst`) or its `.sig`, kept once fetched",
        ));
    }
    if base.prefix().is_empty() {
        clients.push(ClientSetting::new(
            "pacman, as a proxy (http:// servers of the upstream hosts)",
            format!("http_proxy={url}/"),
        ));
    }
    Description {
        title: "Arch Linux pacman repository mirror".to_owned(),
        reference: "ecosystems/arch",
        clients,
        credentials: Vec::new(),
        paths,
    }
}
