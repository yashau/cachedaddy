//! How clients use a Terraform and `OpenTofu` registry cache (design.md, `Terraform and
//! OpenTofu`). The mirror's URL must be `https`: both CLIs refuse any other.

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

/// A CLI configuration's `host` block pointing `host`'s modules at the cache, its providers
/// staying at the registry for a client without the mirror.
fn host_block(url: &str, host: &str) -> String {
    format!(
        "host \"{host}\" {{\n  services = {{\n    \"modules.v1\"   = \"{url}/modules/{host}/\"\n    \
         \"providers.v1\" = \"https://{host}/v1/providers/\"\n  }}\n}}"
    )
}

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = base.url();
    let mirror = format!(
        "provider_installation {{\n  network_mirror {{\n    url = \"{url}/providers/\"\n  }}\n}}"
    );
    Description {
        title: "Terraform and OpenTofu provider mirror and module registry".to_owned(),
        reference: "terraform-and-opentofu",
        clients: vec![
            ClientSetting::in_file("terraform (providers)", "~/.terraformrc", mirror.clone()),
            ClientSetting::in_file("tofu (providers)", "~/.tofurc", mirror),
            ClientSetting::in_file(
                "terraform (modules)",
                "~/.terraformrc",
                host_block(&url, "registry.terraform.io"),
            ),
            ClientSetting::in_file(
                "tofu (modules)",
                "~/.tofurc",
                host_block(&url, "registry.opentofu.org"),
            ),
        ],
        credentials: Vec::new(),
        paths: vec![
            ApiPath::read(
                "/providers/{host}/{namespace}/{type}/index.json",
                "A provider's versions (provider network mirror protocol)",
            ),
            ApiPath::read(
                "/providers/{host}/{namespace}/{type}/{version}.json",
                "A provider version's packages, linked to the cache, with their `zh:` hashes",
            ),
            ApiPath::read(
                "/providers/{host}/{namespace}/{type}/{version}/{file}",
                "A provider package (`.zip`), verified against the registry's SHA-256",
            ),
            ApiPath::read(
                "/modules/{host}/{namespace}/{name}/{system}/versions",
                "A module's versions (module registry protocol)",
            ),
            ApiPath::read(
                "/modules/{host}/{namespace}/{name}/{system}/{version}/download",
                "A module version's location, pointed at the cache where it can serve it",
            ),
            ApiPath::read(
                "/modules/{host}/{namespace}/{name}/{system}/{version}/archive/{hash}/{file}",
                "A module archive the location names",
            ),
        ],
    }
}
