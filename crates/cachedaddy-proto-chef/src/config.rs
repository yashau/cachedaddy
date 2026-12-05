//! The settings of a `chef` cache, and their resolution: defaults filled in, so `check-config`
//! prints exactly what runs.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

/// The public Chef Supermarket, the upstream when none is given: Berkshelf's and the Policyfile's
/// default source, and knife's default `supermarket_site`.
pub const DEFAULT_UPSTREAM: &str = "https://supermarket.chef.io";

/// How long `/universe`, a cookbook's document and a `latest` version are fresh. A version
/// published since reaches clients at most this late: the universe is what Berkshelf and the
/// Policyfile resolve dependencies from.
pub const DEFAULT_METADATA_TTL: Duration = Duration::from_mins(10);

/// How long one version's document is fresh. What it says is fixed when the version is
/// published (its archive's URL, size and licence, its platforms); only a version deleted since
/// changes it, and its archive is gone with it.
pub const DEFAULT_VERSION_TTL: Duration = Duration::from_hours(24);

/// How long an upstream 404 or 410 is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// The settings as written: everything optional.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: Option<String>,
    metadata_ttl: Option<HumanDuration>,
    version_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
}

/// A `chef` cache's settings, resolved. Reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct ChefConfig {
    /// The Supermarket's URL, as a Berksfile's `source` names it, without a trailing `/`
    /// (default `https://supermarket.chef.io`): its universe is `<upstream>/universe` and its
    /// API `<upstream>/api/v1`.
    pub upstream: String,
    /// How long `/universe`, a cookbook's document and a `latest` version are fresh before they
    /// are revalidated (default `10m`).
    pub metadata_ttl: HumanDuration,
    /// How long one version's document is fresh (default `24h`).
    pub version_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
}

impl Default for ChefConfig {
    fn default() -> Self {
        Self {
            upstream: DEFAULT_UPSTREAM.to_owned(),
            metadata_ttl: HumanDuration(DEFAULT_METADATA_TTL),
            version_ttl: HumanDuration(DEFAULT_VERSION_TTL),
            negative_ttl: HumanDuration(DEFAULT_NEGATIVE_TTL),
        }
    }
}

/// Checks a Supermarket URL: `http` or `https`, a host, an optional path; no user-info, query or
/// fragment (credentials go in the cache's `fetch.headers`). Kept without a trailing `/`.
fn upstream(text: &str) -> Result<String, String> {
    let fail = |why: &str| Err(format!("upstream {text:?}: {why}"));
    if text.contains(['?', '#']) {
        return fail("must not have a query or fragment");
    }
    let Ok(uri) = text.parse::<http::Uri>() else {
        return fail("not a URL");
    };
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return fail("must be an http:// or https:// URL");
    }
    let Some(authority) = uri.authority() else {
        return fail("has no host");
    };
    if authority.as_str().contains('@') {
        return fail("must not hold credentials; put them in fetch.headers");
    }
    if authority.host().is_empty() {
        return fail("has no host");
    }
    Ok(text.trim_end_matches('/').to_owned())
}

impl TryFrom<Written> for ChefConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let defaults = Self::default();
        Ok(Self {
            upstream: match written.upstream {
                Some(text) => upstream(&text)?,
                None => defaults.upstream,
            },
            metadata_ttl: written.metadata_ttl.unwrap_or(defaults.metadata_ttl),
            version_ttl: written.version_ttl.unwrap_or(defaults.version_ttl),
            negative_ttl: written.negative_ttl.unwrap_or(defaults.negative_ttl),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::ChefConfig;

    fn parse(text: &str) -> Result<ChefConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn defaults_fill_in_and_the_printed_form_reads_back() {
        let config = parse("").unwrap();
        assert_eq!(config.upstream, "https://supermarket.chef.io");
        assert_eq!(config.metadata_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.version_ttl, HumanDuration(Duration::from_hours(24)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let set = parse(
            "upstream = 'http://supermarket.example.org:8080/market/'\nmetadata_ttl = '30s'\n\
             version_ttl = '1h'\nnegative_ttl = '0s'",
        )
        .unwrap();
        assert_eq!(set.upstream, "http://supermarket.example.org:8080/market");
        assert_eq!(set.metadata_ttl, HumanDuration(Duration::from_secs(30)));
        assert_eq!(set.version_ttl, HumanDuration(Duration::from_hours(1)));
        assert_eq!(set.negative_ttl, HumanDuration(Duration::ZERO));
        for config in [config, set] {
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_values_and_unknown_keys_are_refused() {
        for text in [
            "upstream = 'supermarket.chef.io'",
            "upstream = 'ftp://supermarket.chef.io'",
            "upstream = 'https://user:key@supermarket.example.org'",
            "upstream = 'https://supermarket.example.org/?a=1'",
            "upstream = 'https://supermarket.example.org/#x'",
            "metadata_ttl = 'often'",
            "ttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
