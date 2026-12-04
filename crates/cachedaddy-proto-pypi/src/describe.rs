//! How clients use a `PyPI` cache (the docs, *`PyPI`*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let index = format!("{}/simple", base.url());
    let mut clients = vec![ClientSetting::new("pip", format!("PIP_INDEX_URL={index}"))];
    if base.scheme() == "http" {
        clients.push(ClientSetting::new(
            "pip, over plain HTTP",
            format!("PIP_TRUSTED_HOST={}", base.host()),
        ));
    }
    clients.extend([
        ClientSetting::new("uv", format!("UV_DEFAULT_INDEX={index}")),
        ClientSetting::new(
            "Poetry",
            format!("poetry source add --priority=primary <name> {index}"),
        ),
        ClientSetting::new(
            "pipx",
            format!("pipx install --index-url {index} <package>"),
        ),
    ]);
    Description {
        title: "PyPI index".to_owned(),
        reference: "ecosystems/pypi",
        clients,
        credentials: vec![
            ClientSetting::new(
                "pip",
                format!(
                    "PIP_INDEX_URL={}://ci:$TOKEN@{}/simple/",
                    base.scheme(),
                    base.host_path()
                ),
            ),
            ClientSetting::in_file(
                "uv",
                "~/.netrc",
                format!("machine {} login ci password $TOKEN", base.host()),
            ),
        ],
        paths: vec![
            ApiPath::read("/simple/", "The project list"),
            ApiPath::read(
                "/simple/{project}/",
                "A project's page, HTML or JSON (PEP 503, 691), its links pointing at the cache",
            ),
            ApiPath::read(
                "/files/{file}",
                "A file a page links (several segments), and with `.metadata` its core metadata; \
                 kept once fetched, verified against the page's sha256",
            ),
        ],
    }
}
