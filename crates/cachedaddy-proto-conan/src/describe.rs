//! How clients use a conan cache (the docs, *Conan*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = base.url();
    Description {
        title: "Conan remote (C and C++ packages)".to_owned(),
        reference: "ecosystems/conan",
        clients: vec![
            ClientSetting::new(
                "Conan 2",
                format!("conan remote update conancenter --url {url}"),
            ),
            ClientSetting::new(
                "Conan 2, as a remote of its own",
                format!("conan remote add cache {url} --index 0"),
            ),
        ],
        credentials: vec![ClientSetting::new(
            "Conan 2",
            "conan remote login conancenter ci -p $TOKEN",
        )],
        paths: vec![
            ApiPath::read(
                "/v1/ping",
                "The capabilities the cache serves (`X-Conan-Server-Capabilities: revisions`)",
            ),
            ApiPath::read(
                "/v2/conans/search",
                "The recipes matching a pattern (`q`), which version ranges are resolved from",
            ),
            ApiPath::read(
                "/v2/conans/{name}/{version}/{user}/{channel}/latest",
                "A recipe's latest revision; `{user}` and `{channel}` are `_` for none",
            ),
            ApiPath::read(
                "/v2/conans/{name}/{version}/{user}/{channel}/revisions",
                "Every revision of a recipe",
            ),
            ApiPath::read(
                "/v2/conans/{name}/{version}/{user}/{channel}/revisions/{rrev}/search",
                "The binaries of a recipe revision, with their settings and options",
            ),
            ApiPath::read(
                "/v2/conans/{name}/{version}/{user}/{channel}/revisions/{rrev}/files/{file}",
                "A file of a recipe revision, kept once fetched (its `metadata/` files \
                 revalidated)",
            ),
            ApiPath::read(
                "/v2/conans/{name}/{version}/{user}/{channel}/revisions/{rrev}/packages/{package_id}/latest",
                "A binary's latest package revision",
            ),
            ApiPath::read(
                "/v2/conans/{name}/{version}/{user}/{channel}/revisions/{rrev}/packages/{package_id}/revisions/{prev}/files/{file}",
                "A file of a package revision, kept once fetched (its `metadata/` files \
                 revalidated)",
            ),
            ApiPath::read(
                "/v2/users/authenticate",
                "A login (`conan remote login`): the client's own token handed back",
            ),
        ],
    }
}
