//! The settings of a `rubygems` cache, and their resolution: defaults filled in, so
//! `check-config` prints exactly what runs.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

/// RubyGems.org, the upstream when none is given: it serves the compact index, the gems and the
/// Marshal indexes from one host.
pub const DEFAULT_UPSTREAM: &str = "https://rubygems.org";

/// How long a gem's `/info/<gem>` is fresh: RubyGems.org's own `max-age=60`. Bundler asks for a
/// gem's info file only when the MD5 `/versions` names for it differs from its own copy's, with
/// that copy's `ETag` (the cache answers 304), so the TTL bounds how late a new version shows to
/// a client that asks for it.
pub const DEFAULT_INDEX_TTL: Duration = Duration::from_mins(1);

/// How long the files that list every gem are fresh: `/versions` (24 MB on RubyGems.org,
/// appended to with each release), `/names` and the Marshal indexes. Each revalidation that
/// finds `/versions` changed fetches it whole, so this bounds that traffic: five minutes is at
/// most a dozen fetches an hour, however many clients ask. A version released since is seen by
/// Bundler at most this late, through `/versions`.
pub const DEFAULT_FULL_INDEX_TTL: Duration = Duration::from_mins(5);

/// How long an upstream 404 or 410 is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// The settings as written: everything optional.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: Option<String>,
    index_ttl: Option<HumanDuration>,
    full_index_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
}

/// A `rubygems` cache's settings, resolved. Reading the printed form back gives the same
/// settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct RubyGemsConfig {
    /// The gem server's URL, as a Gemfile's `source` names it, without a trailing `/` (default
    /// `https://rubygems.org`): its compact index is `<upstream>/versions`, its gems
    /// `<upstream>/gems/<file>`.
    pub upstream: String,
    /// How long a gem's `/info/<gem>` is fresh before it is revalidated (default `1m`).
    pub index_ttl: HumanDuration,
    /// How long `/versions`, `/names` and the Marshal indexes (`specs.4.8.gz` and the others)
    /// are fresh before they are revalidated (default `5m`).
    pub full_index_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
}

impl Default for RubyGemsConfig {
    fn default() -> Self {
        Self {
            upstream: DEFAULT_UPSTREAM.to_owned(),
            index_ttl: HumanDuration(DEFAULT_INDEX_TTL),
            full_index_ttl: HumanDuration(DEFAULT_FULL_INDEX_TTL),
            negative_ttl: HumanDuration(DEFAULT_NEGATIVE_TTL),
        }
    }
}

/// Checks a gem server's URL: `http` or `https`, a host, an optional path; no query, fragment
/// or credentials (those go in the cache's `fetch.headers`). Kept without a trailing `/`.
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

impl TryFrom<Written> for RubyGemsConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let defaults = Self::default();
        Ok(Self {
            upstream: match written.upstream {
                Some(text) => upstream(&text)?,
                None => defaults.upstream,
            },
            index_ttl: written.index_ttl.unwrap_or(defaults.index_ttl),
            full_index_ttl: written.full_index_ttl.unwrap_or(defaults.full_index_ttl),
            negative_ttl: written.negative_ttl.unwrap_or(defaults.negative_ttl),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::RubyGemsConfig;

    fn parse(text: &str) -> Result<RubyGemsConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn defaults_fill_in_and_the_printed_form_reads_back() {
        let config = parse("").unwrap();
        assert_eq!(config.upstream, "https://rubygems.org");
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.full_index_ttl, HumanDuration(Duration::from_mins(5)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let set = parse(
            "upstream = 'http://gems.example.org:9292/private/'\nindex_ttl = '30s'\nfull_index_ttl = '1h'\nnegative_ttl = '0s'",
        )
        .unwrap();
        assert_eq!(set.upstream, "http://gems.example.org:9292/private");
        assert_eq!(set.index_ttl, HumanDuration(Duration::from_secs(30)));
        assert_eq!(set.full_index_ttl, HumanDuration(Duration::from_hours(1)));
        assert_eq!(set.negative_ttl, HumanDuration(Duration::ZERO));
        for config in [config, set] {
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_values_and_unknown_keys_are_refused() {
        for text in [
            "upstream = 'rubygems.org'",
            "upstream = 'ftp://rubygems.org'",
            "upstream = 'https://user:key@gems.example.org'",
            "upstream = 'https://gems.example.org/?a=1'",
            "upstream = 'https://gems.example.org/#x'",
            "index_ttl = 'often'",
            "ttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
