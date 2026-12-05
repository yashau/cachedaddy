//! How clients use a generic HTTP cache (the docs, *Generic HTTP*). A client asks the cache
//! for what it would ask the upstream, so the settings name the first upstream: the URL a
//! client replaces, which it already uses.

use cachedaddy_api::{ApiPath, ClientBase, ClientSetting, Description};

use crate::config::HttpConfig;
use crate::preset::Preset;

pub(crate) fn describe(config: &HttpConfig, base: &ClientBase) -> Description {
    let url = base.url();
    let upstream = config
        .upstream
        .first()
        .map_or_else(String::new, |upstream| {
            upstream.as_str().trim_end_matches('/').to_owned()
        });
    let mut clients = Vec::new();
    match config.preset {
        Some(Preset::GithubReleases) => clients.push(ClientSetting::new(
            "mise",
            format!(
                "MISE_URL_REPLACEMENTS='{{\"regex:^https://github\\\\.com/([^/]+/[^/]+/releases/\
                 download/)\":\"{url}/$1\"}}'"
            ),
        )),
        Some(Preset::GithubApi) => clients.extend([
            ClientSetting::new(
                "mise",
                format!("MISE_URL_REPLACEMENTS='{{\"https://api.github.com/\":\"{url}/\"}}'"),
            ),
            ClientSetting::new("ubi", format!("UBI_API_BASE_URL={url}")),
        ]),
        Some(Preset::HomebrewApi) => clients.push(ClientSetting::new(
            "Homebrew (brew)",
            format!("HOMEBREW_API_DOMAIN={url}"),
        )),
        Some(Preset::GoVulndb) => clients.extend([
            ClientSetting::new("govulncheck", format!("govulncheck -db {url} ./...")),
            ClientSetting::new("gopls (editors), its vulncheck", format!("GOVULNDB={url}")),
        ]),
        Some(Preset::Julia) => clients.push(ClientSetting::new(
            "Julia (Pkg)",
            format!("JULIA_PKG_SERVER={url}"),
        )),
        Some(Preset::Playwright) => clients.push(ClientSetting::new(
            "Playwright (playwright install)",
            format!("PLAYWRIGHT_DOWNLOAD_HOST={url}"),
        )),
        _ => {}
    }
    clients.push(ClientSetting::new(
        format!("any HTTP client, in place of {upstream}/<path>"),
        format!("{url}/<path>"),
    ));
    let paths = config
        .paths
        .iter()
        .map(|pattern| {
            ApiPath::read(
                template(pattern.as_str()),
                format!("Served as `{}` below the upstream", pattern.as_str()),
            )
        })
        .collect();
    Description {
        title: match config.preset {
            Some(Preset::Codeload) => "GitHub source archives (codeload)",
            Some(Preset::MiseVersions) => "mise's version lists",
            Some(Preset::GithubReleases) => "GitHub release downloads",
            Some(Preset::GithubApi) => "GitHub API release listings",
            Some(Preset::HomebrewApi) => "Homebrew's JSON API",
            Some(Preset::GoVulndb) => "Go vulnerability database",
            Some(Preset::Julia) => "Julia package server",
            Some(Preset::Playwright) => "Playwright browser builds",
            None => "HTTP download cache",
        }
        .to_owned(),
        reference: match config.preset {
            Some(Preset::GoVulndb) => "ecosystems/govulndb",
            Some(Preset::Julia) => "ecosystems/julia",
            _ => "ecosystems/http",
        },
        clients,
        credentials: vec![ClientSetting::new(
            "curl",
            format!("curl -u ci:$TOKEN {url}/<path>"),
        )],
        paths,
    }
}

/// A path pattern as an `OpenAPI` path template: `**` is `{path}` (any number of segments), and
/// each `*`, `?` or `{sha}` a parameter of its own, numbered so that no name repeats.
fn template(pattern: &str) -> String {
    let mut out = String::new();
    let mut count = 0;
    let mut name = |kind: &str| {
        count += 1;
        if count == 1 {
            format!("{{{kind}}}")
        } else {
            format!("{{{kind}{count}}}")
        }
    };
    for (index, segment) in pattern.split('/').enumerate() {
        if index > 0 {
            out.push('/');
        }
        if segment == "**" {
            out.push_str(&name("path"));
            continue;
        }
        let mut rest = segment;
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix("{sha}") {
                out.push_str(&name("sha"));
                rest = after;
            } else if let Some(after) = rest.strip_prefix(['*', '?']) {
                out.push_str(&name("part"));
                rest = after;
            } else {
                let next = rest.find(['*', '?', '{']).unwrap_or(rest.len()).max(1);
                out.push_str(&rest[..next]);
                rest = &rest[next..];
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::template;

    #[test]
    fn patterns_become_path_templates() {
        assert_eq!(template("/**"), "/{path}");
        assert_eq!(
            template("/*/*/releases/download/**"),
            "/{part}/{part2}/releases/download/{path3}"
        );
        assert_eq!(template("/data/*.toml"), "/data/{part}.toml");
        assert_eq!(template("/x/{sha}/a?"), "/x/{sha}/a{part2}");
        assert_eq!(template("/plain/file.txt"), "/plain/file.txt");
    }
}
