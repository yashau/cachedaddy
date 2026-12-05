//! How clients use a galaxy cache (the docs, *Ansible Galaxy*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

use crate::config::GalaxyConfig;

pub(crate) fn describe(config: &GalaxyConfig, base: &ClientBase) -> Description {
    let url = base.url();
    let mut clients = Vec::new();
    let mut paths = Vec::new();
    for repository in &config.repositories {
        let path = repository.path.as_str();
        let server = format!("{url}{path}/");
        clients.push(ClientSetting::new(
            "ansible-galaxy",
            format!("ansible-galaxy collection install --server {server} community.general"),
        ));
        clients.push(ClientSetting::new(
            "ansible-galaxy, for every run",
            format!("ANSIBLE_GALAXY_SERVER={server}"),
        ));
        clients.push(ClientSetting::in_file(
            "ansible-galaxy, ansible-playbook",
            "ansible.cfg",
            format!("[galaxy]\nserver = {server}"),
        ));
        paths.push(ApiPath::read(
            format!("{path}/api/"),
            "The API root, offering the v3 API alone",
        ));
        paths.push(ApiPath::read(
            format!("{path}/api/v3/collections/{{namespace}}/{{name}}/versions/"),
            "A page of a collection's versions (`limit`, `offset`), fresh for a few minutes; links point at the cache",
        ));
        paths.push(ApiPath::read(
            format!("{path}/api/v3/collections/{{namespace}}/{{name}}/versions/{{version}}/"),
            "One version: its dependencies, its artefact's sha256 and a `download_url` pointing at the cache; kept",
        ));
        paths.push(ApiPath::read(
            format!(
                "{path}/api/v3/plugin/ansible/content/{{distribution}}/collections/artifacts/{{file}}"
            ),
            "A collection's artefact, kept once fetched and verified against its version's sha256",
        ));
    }
    Description {
        title: "Ansible Galaxy".to_owned(),
        reference: "ecosystems/galaxy",
        clients,
        credentials: Vec::new(),
        paths,
    }
}
