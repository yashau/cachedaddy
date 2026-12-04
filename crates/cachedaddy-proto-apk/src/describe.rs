//! How clients use an apk cache (the docs, *apk*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

use crate::config::ApkConfig;

pub(crate) fn describe(config: &ApkConfig, base: &ClientBase) -> Description {
    let url = base.url();
    let mut clients = Vec::new();
    let mut paths = Vec::new();
    for repository in &config.repositories {
        let path = repository.path.as_str();
        clients.push(ClientSetting::in_file(
            "apk",
            "/etc/apk/repositories",
            format!("{url}{path}/<branch>/main"),
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{repository}}/APKINDEX.tar.gz"),
            "A repository's index; `{repository}` is `<branch>/<repository>/<arch>`",
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{package}}"),
            "A package (`.apk`, several segments), kept once fetched",
        ));
    }
    if base.prefix().is_empty() {
        clients.push(ClientSetting::new(
            "apk, as a proxy (http:// repositories of the upstream hosts)",
            format!("http_proxy={url}/"),
        ));
    }
    Description {
        title: "Alpine apk repository mirror".to_owned(),
        reference: "ecosystems/apk",
        clients,
        credentials: Vec::new(),
        paths,
    }
}
