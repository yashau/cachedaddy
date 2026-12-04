//! How clients use a pub cache (the docs, *pub*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

pub(crate) fn describe(base: &ClientBase) -> Description {
    let url = base.url();
    Description {
        title: "Dart and Flutter package repository (pub)".to_owned(),
        reference: "ecosystems/pub",
        clients: vec![ClientSetting::new(
            "dart pub, flutter pub",
            format!("export PUB_HOSTED_URL={url}"),
        )],
        credentials: vec![ClientSetting::new(
            "dart pub, flutter pub",
            format!("dart pub token add {url} --env-var PUB_TOKEN"),
        )],
        paths: vec![
            ApiPath::read(
                "/api/packages/{package}",
                "Every version of a package, each archive's URL pointing at the cache",
            ),
            ApiPath::read(
                "/api/packages/{package}/advisories",
                "The security advisories affecting a package",
            ),
            ApiPath::read(
                "/api/packages/{package}/versions/{version}",
                "One version's document, for clients older than Dart 2.8",
            ),
            ApiPath::read(
                "/packages/{package}/versions/{file}",
                "A version's archive, `<version>.tar.gz`, verified against its SHA-256",
            ),
        ],
    }
}
