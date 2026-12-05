//! How clients use a cpan cache (the docs, *CPAN*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

use crate::config::CpanConfig;

pub(crate) fn describe(config: &CpanConfig, base: &ClientBase) -> Description {
    let url = base.url();
    let mut clients = Vec::new();
    let mut paths = Vec::new();
    for repository in &config.repositories {
        let path = repository.path.as_str();
        let mirror = format!("{url}{path}");
        clients.push(ClientSetting::new(
            "cpanm",
            format!("cpanm --from {mirror}"),
        ));
        clients.push(ClientSetting::new(
            "cpanm, for every run",
            format!("PERL_CPANM_OPT=\"--from {mirror}\""),
        ));
        clients.push(ClientSetting::new(
            "cpm",
            format!("cpm install --resolver 02packages,{mirror}"),
        ));
        paths.push(ApiPath::read(
            format!("{path}/modules/{{index}}"),
            "An index such as `02packages.details.txt.gz`, fresh for a few minutes",
        ));
        paths.push(ApiPath::read(
            format!("{path}/authors/id/{{author}}/CHECKSUMS"),
            "An author directory's checksums; `{author}` is `M/MI/MIYAGAWA`",
        ));
        paths.push(ApiPath::read(
            format!("{path}/authors/id/{{author}}/{{file}}"),
            "A distribution, kept once fetched and verified against its `CHECKSUMS`",
        ));
    }
    Description {
        title: "CPAN mirror".to_owned(),
        reference: "ecosystems/cpan",
        clients,
        credentials: Vec::new(),
        paths,
    }
}
