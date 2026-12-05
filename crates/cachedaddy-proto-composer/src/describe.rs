//! How clients use a Composer cache (the docs, *Composer*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    Description {
        title: "Composer repository".to_owned(),
        reference: "ecosystems/composer",
        clients: vec![ClientSetting::new(
            "Composer",
            format!("composer config -g repos.packagist composer {}", base.url()),
        )],
        credentials: vec![ClientSetting::in_file(
            "Composer",
            "auth.json (or COMPOSER_AUTH)",
            format!("{{\"bearer\": {{\"{}\": \"$TOKEN\"}}}}", base.authority()),
        )],
        paths: vec![
            ApiPath::read(
                "/packages.json",
                "The repository's root, naming the cache as dist mirror",
            ),
            ApiPath::read("/p2/{vendor}/{package}.json", "A package's metadata"),
            ApiPath::read(
                "/dists/{vendor}/{package}/{version}/{dist}",
                "A dist archive, `<reference>.<type>`, kept once fetched",
            ),
            ApiPath::read(
                "/dists/{vendor}/{package}/{dist}",
                "A dist archive by reference alone, as a lock written through a mirror without \
                 the version asks for it: the same archive",
            ),
        ],
    }
}
