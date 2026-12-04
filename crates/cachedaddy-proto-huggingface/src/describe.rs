//! How clients use a Hugging Face Hub cache (the docs, *Hugging Face Hub*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = base.url();
    Description {
        title: "Hugging Face Hub".to_owned(),
        reference: "ecosystems/huggingface",
        clients: vec![ClientSetting::new(
            "huggingface_hub, the hf CLI, transformers, sentence-transformers",
            format!("HF_ENDPOINT={url}"),
        )],
        credentials: vec![ClientSetting::new(
            "huggingface_hub (sent as a bearer token)",
            "HF_TOKEN=$TOKEN",
        )],
        paths: vec![
            ApiPath::read(
                "/{repo}/resolve/{revision}/{file}",
                "A model's file at a commit, branch or tag (the repository and the file have \
                 slashes; datasets, spaces and kernels below `/datasets/`, `/spaces/` and \
                 `/kernels/`), kept by commit once fetched, verified by its LFS SHA-256",
            ),
            ApiPath::read(
                "/api/{kind}/{repo}",
                "A repository's information (`models`, `datasets`, `spaces`, `kernels`); \
                 `/revision/{revision}` at a revision, `/refs` its branches and tags",
            ),
            ApiPath::read(
                "/api/{kind}/{repo}/tree/{revision}",
                "A page of a repository's file listing, the next page's link naming the cache",
            ),
        ],
    }
}
