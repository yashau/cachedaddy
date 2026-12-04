//! How clients use an OCI registry cache (design.md, *OCI registries*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

use crate::config::{DOCKER_HUB, DOCKER_HUB_UPSTREAM, OciConfig};

/// The container registry Homebrew's bottles are on.
const GHCR: &str = "ghcr.io";

pub(crate) fn describe(config: &OciConfig, base: &ClientBase) -> Description {
    let url = base.url();
    let reference = base.host_path();
    let mut clients = Vec::new();
    // dockerd mirrors Docker Hub alone, and asks the mirror's root.
    if config.default_registry == DOCKER_HUB && base.prefix().is_empty() {
        clients.push(ClientSetting::in_file(
            "dockerd (Docker Hub)",
            "/etc/docker/daemon.json",
            format!("\"registry-mirrors\": [\"{url}\"]"),
        ));
    }
    // One registry's mirror settings; the others' are alike.
    let first = config
        .registries
        .keys()
        .find(|name| **name == config.default_registry)
        .or_else(|| config.registries.keys().next());
    if let Some(name) = first {
        let server = if name == DOCKER_HUB {
            DOCKER_HUB_UPSTREAM.to_owned()
        } else {
            format!("https://{name}")
        };
        if base.prefix().is_empty() {
            clients.push(ClientSetting::in_file(
                "containerd, nerdctl (each registry alike)",
                format!("/etc/containerd/certs.d/{name}/hosts.toml"),
                format!(
                    "server = \"{server}\"\n\n[host.\"{url}\"]\n  \
                     capabilities = [\"pull\", \"resolve\"]"
                ),
            ));
        }
        clients.push(ClientSetting::in_file(
            "podman, buildah, CRI-O (each registry alike)",
            "/etc/containers/registries.conf",
            format!(
                "[[registry]]\nprefix = \"{name}\"\nlocation = \"{name}\"\n\n\
                 [[registry.mirror]]\nlocation = \"{reference}/{name}\""
            ),
        ));
    }
    let example = config
        .registries
        .keys()
        .find(|name| *name == GHCR)
        .or_else(|| config.registries.keys().find(|name| *name != DOCKER_HUB))
        .or_else(|| config.registries.keys().next());
    if let Some(name) = example {
        clients.push(ClientSetting::new(
            "docker, podman, crane (any image, by reference)",
            format!("docker pull {reference}/{name}/<repository>:<tag>"),
        ));
    }
    clients.extend(homebrew(config, base));
    let registries: Vec<String> = config
        .registries
        .keys()
        .map(|name| {
            if *name == config.default_registry {
                format!("`{name}` (the default)")
            } else {
                format!("`{name}`")
            }
        })
        .collect();
    let name = format!(
        "`{{name}}` is `<registry>/<repository>` (several segments), the registry one of {}{}",
        registries.join(", "),
        if config.default_registry.is_empty() {
            String::new()
        } else {
            ", or a repository of the default registry alone".to_owned()
        }
    );
    Description {
        title: "OCI registry mirror".to_owned(),
        reference: "oci-registries",
        clients,
        credentials: vec![ClientSetting::new(
            "podman, docker, crane, oras",
            format!("podman login {}", base.authority()),
        )],
        paths: vec![
            ApiPath::read("/v2/", "The API's root, for clients checking the version"),
            ApiPath::read(
                "/v2/{name}/manifests/{reference}",
                format!("A manifest by tag or digest; {name}"),
            ),
            ApiPath::read(
                "/v2/{name}/blobs/{digest}",
                "A blob by digest, kept once fetched and verified",
            ),
            ApiPath::read("/v2/{name}/tags/list", "A repository's tags"),
            ApiPath::read("/v2/{name}/referrers/{digest}", "What refers to a manifest"),
        ],
    }
}

/// Homebrew's setting for its bottles, when this cache can serve them. brew swaps
/// `https://ghcr.io` in a bottle's URL for `HOMEBREW_ARTIFACT_DOMAIN`, or only
/// `https://ghcr.io/v2` when that value's path starts with `/v2`, so a cache serves it when
/// ghcr.io is its default registry, or at the root of its name by ghcr.io's own name.
fn homebrew(config: &OciConfig, base: &ClientBase) -> Option<ClientSetting> {
    let url = base.url();
    let value = if config.default_registry == GHCR {
        url
    } else if base.prefix().is_empty() && config.registries.contains_key(GHCR) {
        format!("{url}/v2/{GHCR}")
    } else {
        return None;
    };
    Some(ClientSetting::new(
        "Homebrew (brew), bottles",
        format!("HOMEBREW_ARTIFACT_DOMAIN={value}"),
    ))
}
