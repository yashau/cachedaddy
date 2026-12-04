//! How clients use a git cache (the docs, *git*). The setting rewrites the server's URLs to
//! the cache's, so it names the server: the one upstream a client already uses.

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description, Method};

pub(crate) fn describe(server: &str, base: &ClientBase) -> Description {
    let url = base.url();
    let server = server.trim_end_matches('/');
    Description {
        title: "git server mirror (read-only, with Git LFS)".to_owned(),
        reference: "ecosystems/git",
        clients: vec![
            ClientSetting::new(
                "git",
                format!("git config --global url.\"{url}/\".insteadOf \"{server}/\""),
            ),
            ClientSetting::new(
                "git, in CI without a config file",
                format!(
                    "export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.{url}/.insteadOf \\\n  \
                     GIT_CONFIG_VALUE_0={server}/"
                ),
            ),
        ],
        credentials: vec![ClientSetting::new(
            "git (the user and token in the URL)",
            format!(
                "{}://ci:$TOKEN@{}/<owner>/<repo>",
                base.scheme(),
                base.host_path()
            ),
        )],
        paths: vec![
            ApiPath::read(
                "/{repository}/info/refs",
                "The refs (`?service=git-upload-pack`); `{repository}` is the server's path, \
                 such as `<owner>/<repo>.git`",
            ),
            ApiPath::with(
                "/{repository}/git-upload-pack",
                &[Method::Post],
                "Fetch and clone (protocol v0, v1 and v2); push is refused",
            ),
            ApiPath::with(
                "/{repository}/info/lfs/objects/batch",
                &[Method::Post],
                "Git LFS batch API, downloads only",
            ),
            ApiPath::read(
                "/{repository}/info/lfs/objects/{object}",
                "A Git LFS object, as a batch answer links it, verified against its oid",
            ),
        ],
    }
}
