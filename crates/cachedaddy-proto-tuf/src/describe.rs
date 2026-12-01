//! How clients use a TUF repository cache (design.md, *TUF repositories*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = base.url();
    Description {
        title: "TUF repository (Sigstore)".to_owned(),
        reference: "tuf-repositories",
        clients: vec![
            ClientSetting::new("cosign 3", format!("cosign initialize --mirror {url}")),
            ClientSetting::new(
                "sigstore-go",
                format!("tuf.DefaultOptions().WithRepositoryBaseURL(\"{url}\")"),
            ),
            ClientSetting::new("sigstore-js", format!("tufMirrorURL: \"{url}\"")),
        ],
        credentials: vec![ClientSetting::new(
            "cosign",
            format!(
                "cosign initialize --mirror {}://ci:$TOKEN@{}",
                base.scheme(),
                base.host_path()
            ),
        )],
        paths: vec![
            ApiPath::read(
                "/{metadata}.json",
                "Metadata: `<N>.root.json`, `timestamp.json`, a consistent snapshot's \
                 `<N>.<role>.json`",
            ),
            ApiPath::read(
                "/targets/{target}",
                "A target file (several segments); `<hex>.<name>` verified against its digest",
            ),
        ],
    }
}
