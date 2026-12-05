//! How clients use a cran cache (the docs, *CRAN*).

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

use crate::config::CranConfig;

pub(crate) fn describe(config: &CranConfig, base: &ClientBase) -> Description {
    let url = base.url();
    let mut clients = Vec::new();
    let mut paths = Vec::new();
    for repository in &config.repositories {
        let path = repository.path.as_str();
        clients.push(ClientSetting::in_file(
            "R (install.packages, and every tool reading getOption(\"repos\"))",
            "~/.Rprofile or R_HOME/etc/Rprofile.site",
            format!("options(repos = c(CRAN = \"{url}{path}\"))"),
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{directory}}/PACKAGES.rds"),
            "A package directory's index (also `PACKAGES.gz` and `PACKAGES`); `{directory}` is \
             `src/contrib` or `bin/<os>/.../contrib/<R version>`",
        ));
        paths.push(ApiPath::read(
            format!("{path}/src/contrib/{{file}}"),
            "A source package, `<name>_<version>.tar.gz`, kept once fetched; asked of the \
             archive when it has moved there",
        ));
        paths.push(ApiPath::read(
            format!("{path}/src/contrib/Archive/{{name}}/{{file}}"),
            "A superseded source package, kept once fetched",
        ));
        paths.push(ApiPath::read(
            format!("{path}/{{binary}}"),
            "A binary package (`bin/.../contrib/<R version>/<name>_<version>.zip` or `.tgz`, \
             several segments)",
        ));
    }
    if base.prefix().is_empty() {
        clients.push(ClientSetting::new(
            "R, as a proxy (http:// repositories of the upstream hosts)",
            format!("http_proxy={url}/"),
        ));
    }
    Description {
        title: "CRAN repository mirror (R packages)".to_owned(),
        reference: "ecosystems/cran",
        clients,
        credentials: Vec::new(),
        paths,
    }
}
