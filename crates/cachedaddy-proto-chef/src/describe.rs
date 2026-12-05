//! How clients use a chef cache (the docs, *Chef Supermarket*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = base.url();
    Description {
        title: "Chef Supermarket (cookbooks)".to_owned(),
        reference: "ecosystems/chef",
        clients: vec![
            ClientSetting::in_file("Berkshelf", "Berksfile", format!("source \"{url}\"")),
            ClientSetting::in_file(
                "Policyfile (chef install)",
                "Policyfile.rb",
                format!("default_source :supermarket, \"{url}\""),
            ),
            ClientSetting::new(
                "knife supermarket",
                format!("knife supermarket download <cookbook> --supermarket-site {url}"),
            ),
        ],
        credentials: Vec::new(),
        paths: vec![
            ApiPath::read(
                "/universe",
                "Every version of every cookbook with its dependencies, each version's links \
                 pointing at the cache",
            ),
            ApiPath::read(
                "/api/v1/cookbooks/{cookbook}",
                "A cookbook, its links to each version pointing at the cache",
            ),
            ApiPath::read(
                "/api/v1/cookbooks/{cookbook}/versions/{version}",
                "One version's document, its archive's link pointing at the cache; `{version}` \
                 is `1.2.3`, `1_2_3` or `latest`",
            ),
            ApiPath::read(
                "/api/v1/cookbooks/{cookbook}/versions/{version}/download",
                "One version's archive, kept once fetched",
            ),
        ],
    }
}
