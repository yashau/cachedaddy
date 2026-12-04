//! How clients use a Helm chart repository cache (the docs, *Helm chart repositories*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = base.url();
    // The repository's name for `helm repo add`: the prefix's last segment, as the examples name
    // it (`/helm/jetstack`).
    let name = base
        .prefix()
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or("cache");
    Description {
        title: "Helm chart repository".to_owned(),
        reference: "ecosystems/helm",
        clients: vec![ClientSetting::new(
            "helm",
            format!("helm repo add {name} {url}"),
        )],
        credentials: Vec::new(),
        paths: vec![
            ApiPath::read(
                "/index.yaml",
                "The repository's index, its chart links pointing at the cache",
            ),
            ApiPath::read(
                "/charts/{chart}",
                "A chart or its `.prov` file as the index links it (several segments), verified \
                 against the index's digest",
            ),
        ],
    }
}
