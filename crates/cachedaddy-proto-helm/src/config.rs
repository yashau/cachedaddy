//! The settings of a `helm` cache, and their resolution: defaults filled in, so `check-config`
//! prints exactly what runs.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

use crate::url::Url;

/// How long `index.yaml` is fresh: a chart released upstream is seen at most this late.
pub const DEFAULT_INDEX_TTL: Duration = Duration::from_mins(10);

/// How long an upstream 404 or 410 is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// Where repositories published on GitHub Pages keep their charts: chart-releaser, the usual
/// tool for them, uploads each chart as a release asset and links
/// `https://github.com/<owner>/<repo>/releases/download/<tag>/<chart>.tgz`.
pub const GITHUB: &str = "github.com";

/// The settings as written: everything optional but the upstream.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: String,
    chart_hosts: Option<Vec<String>>,
    index_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
}

/// A `helm` cache's settings, resolved. Reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct HelmConfig {
    /// The chart repository's URL, as `helm repo add` takes it, without a trailing `/`: its
    /// index is `<upstream>/index.yaml`. Required.
    pub upstream: String,
    /// Hosts, besides the repository's own, whose charts the cache fetches when the index links
    /// them: exact names, or `*.<domain>` for any name below it; lowercase, no port. Default:
    /// `github.com` for a repository on GitHub Pages (`*.github.io`), none for any other. A
    /// chart linked anywhere else is left pointing there.
    pub chart_hosts: Vec<String>,
    /// How long `index.yaml` is fresh before it is revalidated (default `10m`).
    pub index_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
}

impl HelmConfig {
    /// The repository's URL, parsed. Checked when the settings were read.
    pub(crate) fn repository(&self) -> Url {
        Url::parse(&self.upstream).expect("the upstream was checked")
    }
}

/// Checks a repository URL: `http` or `https`, a host, a path; no query, fragment or
/// credentials. Kept without a trailing `/`.
fn upstream(text: &str) -> Result<String, String> {
    let fail = |why: &str| Err(format!("upstream {text:?}: {why}"));
    if text.contains(['?', '#']) {
        return fail("must not have a query or fragment");
    }
    if text.contains('@') {
        return fail("must not hold credentials; put them in fetch.headers");
    }
    match Url::parse(text) {
        Some(url) if url.query.is_none() => Ok(url.as_string().trim_end_matches('/').to_owned()),
        _ => fail("must be an http:// or https:// URL with a host"),
    }
}

/// Checks a host pattern: a lowercase DNS name, or `*.` and one; no port, scheme or path.
fn chart_host(text: &str) -> Result<String, String> {
    let name = text.strip_prefix("*.").unwrap_or(text);
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if name.len() <= 253 && name.split('.').all(label_ok) {
        Ok(text.to_owned())
    } else {
        Err(format!(
            "chart_hosts: {text:?} is not a host name or `*.<domain>` (lowercase, no port, scheme \
             or path)"
        ))
    }
}

impl TryFrom<Written> for HelmConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let upstream = upstream(&written.upstream)?;
        let chart_hosts = match written.chart_hosts {
            Some(hosts) => hosts
                .iter()
                .map(|host| chart_host(host))
                .collect::<Result<_, _>>()?,
            None if Url::parse(&upstream).is_some_and(|url| url.host().ends_with(".github.io")) => {
                vec![GITHUB.to_owned()]
            }
            None => Vec::new(),
        };
        Ok(Self {
            upstream,
            chart_hosts,
            index_ttl: written
                .index_ttl
                .unwrap_or(HumanDuration(DEFAULT_INDEX_TTL)),
            negative_ttl: written
                .negative_ttl
                .unwrap_or(HumanDuration(DEFAULT_NEGATIVE_TTL)),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::HelmConfig;

    fn parse(text: &str) -> Result<HelmConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn defaults_fill_in_and_the_printed_form_reads_back() {
        let config = parse("upstream = 'https://charts.jetstack.io/'").unwrap();
        assert_eq!(config.upstream, "https://charts.jetstack.io");
        assert_eq!(config.chart_hosts, Vec::<String>::new());
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let pages =
            parse("upstream = 'https://prometheus-community.github.io/helm-charts'").unwrap();
        assert_eq!(
            pages.upstream,
            "https://prometheus-community.github.io/helm-charts"
        );
        assert_eq!(pages.chart_hosts, ["github.com"]);
        let set = parse(
            "upstream = 'http://charts.example.org:8080/stable'\nchart_hosts = ['dl.example.org', '*.cdn.example.net']\nindex_ttl = '1h'\nnegative_ttl = '0s'",
        )
        .unwrap();
        assert_eq!(set.upstream, "http://charts.example.org:8080/stable");
        assert_eq!(set.chart_hosts, ["dl.example.org", "*.cdn.example.net"]);
        assert_eq!(set.index_ttl, HumanDuration(Duration::from_hours(1)));
        assert_eq!(set.negative_ttl, HumanDuration(Duration::ZERO));
        let none =
            parse("upstream = 'https://grafana.github.io/helm-charts'\nchart_hosts = []").unwrap();
        assert_eq!(none.chart_hosts, Vec::<String>::new());
        for config in [config, pages, set, none] {
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_values_and_unknown_keys_are_refused() {
        for text in [
            "",
            "upstream = 'charts.example.org'",
            "upstream = 'ftp://charts.example.org'",
            "upstream = 'https://user:pw@charts.example.org'",
            "upstream = 'https://charts.example.org/?a=1'",
            "upstream = 'https://charts.example.org/#x'",
            "upstream = 'https://c.example.org'\nchart_hosts = ['https://github.com']",
            "upstream = 'https://c.example.org'\nchart_hosts = ['github.com:443']",
            "upstream = 'https://c.example.org'\nchart_hosts = ['GitHub.com']",
            "upstream = 'https://c.example.org'\nindex_ttl = 'often'",
            "upstream = 'https://c.example.org'\nttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
