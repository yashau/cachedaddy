//! How clients use a GitHub Actions cache (the docs, *GitHub Actions cache*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description, Method};

pub(crate) fn describe(base: &ClientBase) -> Description {
    Description {
        title: "GitHub Actions cache (cache service v2)".to_owned(),
        reference: "actions-cache/overview",
        clients: vec![ClientSetting::new(
            "a self-hosted runner, patched to take it",
            format!("ACTIONS_RESULTS_URL={}/", base.url()),
        )],
        credentials: Vec::new(),
        paths: vec![
            ApiPath::with(
                "/twirp/github.actions.results.api.v1.CacheService/{method}",
                &[Method::Post],
                "The cache service: `CreateCacheEntry`, `FinalizeCacheEntryUpload`, \
                 `GetCacheEntryDownloadURL`, with the job's token",
            ),
            ApiPath::with(
                "/upload/{payload}",
                &[Method::Put],
                "A signed upload URL the service gave",
            ),
            ApiPath::read(
                "/download/{payload}",
                "A signed download URL the service gave",
            ),
        ],
    }
}
