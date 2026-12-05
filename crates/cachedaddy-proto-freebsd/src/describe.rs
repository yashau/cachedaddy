//! How clients use a freebsd cache (the docs, *FreeBSD pkg*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

use crate::config::FreebsdConfig;

pub(crate) fn describe(config: &FreebsdConfig, base: &ClientBase) -> Description {
    let url = base.url();
    let mut clients = Vec::new();
    let mut paths = Vec::new();
    for repository in &config.repositories {
        let path = repository.path.as_str();
        clients.push(ClientSetting::in_file(
            "pkg",
            "/usr/local/etc/pkg/repos/FreeBSD.conf",
            format!(
                "FreeBSD: {{ url: \"{url}{path}/${{ABI}}/latest\", mirror_type: \"none\" }}"
            ),
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{repository}}/meta.conf"),
            "A repository's `meta.conf`; `{repository}` is `<ABI>/<branch>`, as \
             `FreeBSD:14:amd64/latest`",
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{repository}}/{{catalogue}}"),
            "A signed catalogue archive (`data.pkg`, `packagesite.pkg`, `files.pkg`)",
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{repository}}/{{package}}"),
            "A package (`All/Hashed/<name>-<version>~<hash>.pkg`, kept once fetched)",
        ));
    }
    if base.prefix().is_empty() {
        clients.push(ClientSetting::new(
            "pkg, as a proxy (http:// repository URLs of the upstream hosts)",
            format!("HTTP_PROXY={url}/"),
        ));
    }
    Description {
        title: "FreeBSD pkg repository mirror".to_owned(),
        reference: "ecosystems/freebsd",
        clients,
        credentials: Vec::new(),
        paths,
    }
}
