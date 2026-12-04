//! The settings of a `hex` cache, and their resolution: defaults filled in, so `check-config`
//! prints exactly what runs.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

/// Hex.pm's repository, the upstream when none is given: the registry, the package tarballs and
/// the documentation tarballs.
pub const DEFAULT_UPSTREAM: &str = "https://repo.hex.pm";

/// Where `mix local.hex` and `mix local.rebar` (and Hex's own update check) find Hex and rebar3
/// builds, the `/installs/` paths: Hex.pm's builds host.
pub const DEFAULT_BUILDS_UPSTREAM: &str = "https://builds.hex.pm";

/// How long a package's `/packages/<name>` is fresh. Mix and rebar3 read it for every
/// dependency they resolve, and ask again with its `ETag` (the cache answers 304), so the TTL
/// bounds how late a new release shows. Hex.pm's own is `max-age=3600`.
pub const DEFAULT_PACKAGE_TTL: Duration = Duration::from_mins(1);

/// How long `/names`, `/versions`, the key lists, the public key, the documentation tarballs
/// and the `/installs/` lists are fresh.
pub const DEFAULT_INDEX_TTL: Duration = Duration::from_mins(5);

/// How long an upstream 404 or 410 is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// The settings as written: everything optional.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: Option<String>,
    builds_upstream: Option<String>,
    package_ttl: Option<HumanDuration>,
    index_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
}

/// A `hex` cache's settings, resolved. Reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct HexConfig {
    /// The repository's URL, without a trailing `/` (default `https://repo.hex.pm`): its
    /// registry is `<upstream>/packages/<name>`, its tarballs `<upstream>/tarballs/<file>`.
    pub upstream: String,
    /// The URL `/installs/` paths are fetched from, without a trailing `/` (default
    /// `https://builds.hex.pm`).
    pub builds_upstream: String,
    /// How long a package's `/packages/<name>` is fresh before it is revalidated (default
    /// `1m`). Keep it well below a day: Hex.pm states for about a day at a time, in each
    /// answer's signed `x-hex-freshness`, that a registry file is current.
    pub package_ttl: HumanDuration,
    /// How long `/names`, `/versions`, `/keys/*`, `/public_key`, documentation tarballs and
    /// `/installs/` lists are fresh before they are revalidated (default `5m`).
    pub index_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
}

impl Default for HexConfig {
    fn default() -> Self {
        Self {
            upstream: DEFAULT_UPSTREAM.to_owned(),
            builds_upstream: DEFAULT_BUILDS_UPSTREAM.to_owned(),
            package_ttl: HumanDuration(DEFAULT_PACKAGE_TTL),
            index_ttl: HumanDuration(DEFAULT_INDEX_TTL),
            negative_ttl: HumanDuration(DEFAULT_NEGATIVE_TTL),
        }
    }
}

/// Checks an upstream URL: `http` or `https`, a host, an optional path; no query, fragment or
/// credentials (those go in the cache's `fetch.headers`). Kept without a trailing `/`.
fn url(key: &str, text: &str) -> Result<String, String> {
    let fail = |why: &str| Err(format!("{key} {text:?}: {why}"));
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

impl TryFrom<Written> for HexConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let defaults = Self::default();
        Ok(Self {
            upstream: match written.upstream {
                Some(text) => url("upstream", &text)?,
                None => defaults.upstream,
            },
            builds_upstream: match written.builds_upstream {
                Some(text) => url("builds_upstream", &text)?,
                None => defaults.builds_upstream,
            },
            package_ttl: written.package_ttl.unwrap_or(defaults.package_ttl),
            index_ttl: written.index_ttl.unwrap_or(defaults.index_ttl),
            negative_ttl: written.negative_ttl.unwrap_or(defaults.negative_ttl),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::HexConfig;

    fn parse(text: &str) -> Result<HexConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn defaults_fill_in_and_the_printed_form_reads_back() {
        let config = parse("").unwrap();
        assert_eq!(config.upstream, "https://repo.hex.pm");
        assert_eq!(config.builds_upstream, "https://builds.hex.pm");
        assert_eq!(config.package_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(5)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let set = parse(
            "upstream = 'http://hex.example.org:4000/repo/'\nbuilds_upstream = 'https://builds.example.org'\npackage_ttl = '30s'\nindex_ttl = '1h'\nnegative_ttl = '0s'",
        )
        .unwrap();
        assert_eq!(set.upstream, "http://hex.example.org:4000/repo");
        assert_eq!(set.builds_upstream, "https://builds.example.org");
        assert_eq!(set.package_ttl, HumanDuration(Duration::from_secs(30)));
        assert_eq!(set.index_ttl, HumanDuration(Duration::from_hours(1)));
        assert_eq!(set.negative_ttl, HumanDuration(Duration::ZERO));
        for config in [config, set] {
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_values_and_unknown_keys_are_refused() {
        for text in [
            "upstream = 'repo.hex.pm'",
            "upstream = 'ftp://repo.hex.pm'",
            "upstream = 'https://user:key@hex.example.org'",
            "upstream = 'https://hex.example.org/?a=1'",
            "builds_upstream = 'https://hex.example.org/#x'",
            "package_ttl = 'often'",
            "ttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
