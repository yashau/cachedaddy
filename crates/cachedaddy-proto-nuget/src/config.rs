//! The settings of a `nuget` cache, and their resolution: defaults filled in, so `check-config`
//! prints exactly what runs.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

use crate::url::Url;

/// nuget.org's service index: the default upstream.
pub const NUGET_ORG: &str = "https://api.nuget.org/v3/index.json";

/// The host of nuget.org's service index, whose search runs on other hosts below `nuget.org`
/// (`azuresearch-usnc.nuget.org` and `azuresearch-ussc.nuget.org` on 2026-12-04).
const NUGET_ORG_HOST: &str = "api.nuget.org";

/// The resource hosts nuget.org's service index needs besides its own.
const NUGET_ORG_HOSTS: &str = "*.nuget.org";

/// How long the service index is fresh: it names the feed's resources, which seldom move.
pub const DEFAULT_INDEX_TTL: Duration = Duration::from_hours(1);

/// How long a version list, a registration document or the vulnerability data is fresh: a
/// version published upstream is seen at most this late.
pub const DEFAULT_METADATA_TTL: Duration = Duration::from_mins(10);

/// How long an upstream 404 or 410 is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// The settings as written: everything optional.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: Option<String>,
    resource_hosts: Option<Vec<String>>,
    index_ttl: Option<HumanDuration>,
    metadata_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
    verify_blob_sha512: Option<bool>,
}

/// A `nuget` cache's settings, resolved. Reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct NugetConfig {
    /// The feed's service index URL, as a `nuget.config` source names it (default nuget.org's,
    /// `https://api.nuget.org/v3/index.json`).
    pub upstream: String,
    /// Hosts, besides the service index's own, whose resources the cache serves when the feed's
    /// documents name them: exact names, or `*.<domain>` for any name below it; lowercase, no
    /// port. Default: `*.nuget.org` for nuget.org (its search hosts), none for any other feed.
    /// A resource anywhere else is left pointing there.
    pub resource_hosts: Vec<String>,
    /// How long the service index is fresh before it is revalidated (default `1h`).
    pub index_ttl: HumanDuration,
    /// How long version lists, registration documents and vulnerability data are fresh
    /// (default `10m`).
    pub metadata_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
    /// Whether a `.nupkg` is verified against the SHA-512 its answer names in an
    /// `x-ms-meta-sha512` field, as nuget.org's package storage sends it (default `true`). An
    /// answer without the field is stored unverified.
    pub verify_blob_sha512: bool,
}

impl NugetConfig {
    /// The service index's URL, parsed. Checked when the settings were read.
    pub(crate) fn index(&self) -> Url {
        Url::parse(&self.upstream).expect("the upstream was checked")
    }
}

/// Checks a service index URL: `http` or `https`, a host, a path; no query, fragment or
/// credentials.
fn upstream(text: &str) -> Result<String, String> {
    let fail = |why: &str| Err(format!("upstream {text:?}: {why}"));
    if text.contains(['?', '#']) {
        return fail("must not have a query or fragment");
    }
    if text.contains('@') {
        return fail("must not hold credentials; put them in fetch.headers");
    }
    match Url::parse(text) {
        Some(url) if url.path != "/" => Ok(url.as_string()),
        Some(_) => fail("must name the service index, such as https://api.nuget.org/v3/index.json"),
        None => fail("must be an http:// or https:// URL with a host"),
    }
}

/// Checks a host pattern: a lowercase DNS name, or `*.` and one; no port, scheme or path.
fn resource_host(text: &str) -> Result<String, String> {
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
            "resource_hosts: {text:?} is not a host name or `*.<domain>` (lowercase, no port, \
             scheme or path)"
        ))
    }
}

impl TryFrom<Written> for NugetConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let upstream = upstream(written.upstream.as_deref().unwrap_or(NUGET_ORG))?;
        let resource_hosts = match written.resource_hosts {
            Some(hosts) => hosts
                .iter()
                .map(|host| resource_host(host))
                .collect::<Result<_, _>>()?,
            None if Url::parse(&upstream).is_some_and(|url| url.host() == NUGET_ORG_HOST) => {
                vec![NUGET_ORG_HOSTS.to_owned()]
            }
            None => Vec::new(),
        };
        Ok(Self {
            upstream,
            resource_hosts,
            index_ttl: written
                .index_ttl
                .unwrap_or(HumanDuration(DEFAULT_INDEX_TTL)),
            metadata_ttl: written
                .metadata_ttl
                .unwrap_or(HumanDuration(DEFAULT_METADATA_TTL)),
            negative_ttl: written
                .negative_ttl
                .unwrap_or(HumanDuration(DEFAULT_NEGATIVE_TTL)),
            verify_blob_sha512: written.verify_blob_sha512.unwrap_or(true),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::NugetConfig;

    fn parse(text: &str) -> Result<NugetConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn defaults_fill_in_and_the_printed_form_reads_back() {
        let config = parse("").unwrap();
        assert_eq!(config.upstream, "https://api.nuget.org/v3/index.json");
        assert_eq!(config.resource_hosts, ["*.nuget.org"]);
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_hours(1)));
        assert_eq!(config.metadata_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        assert!(config.verify_blob_sha512);
        let other = parse(
            "upstream = 'https://pkgs.example.org/feed/v3/index.json'\nresource_hosts = ['dl.example.org', '*.cdn.example.net']\nindex_ttl = '5m'\nmetadata_ttl = '1m'\nnegative_ttl = '0s'\nverify_blob_sha512 = false",
        )
        .unwrap();
        assert_eq!(
            other.upstream,
            "https://pkgs.example.org/feed/v3/index.json"
        );
        assert_eq!(
            other.resource_hosts,
            ["dl.example.org", "*.cdn.example.net"]
        );
        assert_eq!(other.index_ttl, HumanDuration(Duration::from_mins(5)));
        assert_eq!(other.metadata_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(other.negative_ttl, HumanDuration(Duration::ZERO));
        assert!(!other.verify_blob_sha512);
        let private = parse("upstream = 'http://feed.example.org:5555/v3/index.json'").unwrap();
        assert_eq!(private.resource_hosts, Vec::<String>::new());
        let none = parse("resource_hosts = []").unwrap();
        assert_eq!(none.resource_hosts, Vec::<String>::new());
        for config in [config, other, private, none] {
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_values_and_unknown_keys_are_refused() {
        for text in [
            "upstream = 'api.nuget.org/v3/index.json'",
            "upstream = 'ftp://api.nuget.org/v3/index.json'",
            "upstream = 'https://user:pw@feed.example.org/v3/index.json'",
            "upstream = 'https://feed.example.org/v3/index.json?a=1'",
            "upstream = 'https://feed.example.org/v3/index.json#x'",
            "upstream = 'https://feed.example.org'",
            "upstream = 'https://feed.example.org/'",
            "resource_hosts = ['https://nuget.org']",
            "resource_hosts = ['nuget.org:443']",
            "resource_hosts = ['NuGet.org']",
            "metadata_ttl = 'often'",
            "verify_blob_sha512 = 'yes'",
            "ttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
