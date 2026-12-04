//! The settings of a `swift` cache, and their resolution: defaults filled in, so `check-config`
//! prints exactly what runs.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

/// How long a package's release list (`/{scope}/{name}`) and an `/identifiers` lookup are fresh:
/// how late a newly published release shows to `SwiftPM`, which reads the list on every resolve.
pub const DEFAULT_LIST_TTL: Duration = Duration::from_mins(10);

/// How long a release's metadata (`/{scope}/{name}/{version}`) is fresh. Its body (the source
/// archive's checksum, its signature) does not change once published, but the registry may
/// withdraw the release, and its `Link` field names the package's latest release.
pub const DEFAULT_RELEASE_TTL: Duration = Duration::from_hours(1);

/// How long an upstream 404 or 410 is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// The settings as written: everything optional but the upstream.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: String,
    list_ttl: Option<HumanDuration>,
    release_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
}

/// A `swift` cache's settings, resolved. Reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct SwiftConfig {
    /// The registry's URL, as `swift package-registry set` names it, without a trailing `/`:
    /// a package's releases are `<upstream>/{scope}/{name}`. Required: Swift has no registry
    /// every client uses by default.
    pub upstream: String,
    /// How long a release list and an `/identifiers` lookup are fresh before they are
    /// revalidated (default `10m`).
    pub list_ttl: HumanDuration,
    /// How long a release's metadata is fresh before it is revalidated (default `1h`).
    pub release_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
}

impl SwiftConfig {
    /// A cache of the registry at `upstream` (checked as configuration is), with the default
    /// TTLs.
    ///
    /// # Errors
    ///
    /// The reason `upstream` is refused.
    pub fn new(upstream: &str) -> Result<Self, String> {
        Ok(Self {
            upstream: checked_upstream(upstream)?,
            list_ttl: HumanDuration(DEFAULT_LIST_TTL),
            release_ttl: HumanDuration(DEFAULT_RELEASE_TTL),
            negative_ttl: HumanDuration(DEFAULT_NEGATIVE_TTL),
        })
    }
}

/// Checks a registry's URL: `http` or `https`, a host, an optional path; no query, fragment or
/// credentials (those go in the cache's `fetch.headers`). Kept without a trailing `/`.
fn checked_upstream(text: &str) -> Result<String, String> {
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

impl TryFrom<Written> for SwiftConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let defaults = Self::new(&written.upstream)?;
        Ok(Self {
            list_ttl: written.list_ttl.unwrap_or(defaults.list_ttl),
            release_ttl: written.release_ttl.unwrap_or(defaults.release_ttl),
            negative_ttl: written.negative_ttl.unwrap_or(defaults.negative_ttl),
            ..defaults
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::SwiftConfig;

    fn parse(text: &str) -> Result<SwiftConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn defaults_fill_in_and_the_printed_form_reads_back() {
        let config = parse("upstream = 'https://registry.example.org/swift/'").unwrap();
        assert_eq!(config.upstream, "https://registry.example.org/swift");
        assert_eq!(config.list_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.release_ttl, HumanDuration(Duration::from_hours(1)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let set = parse(
            "upstream = 'http://registry.example.org:8080'\nlist_ttl = '30s'\nrelease_ttl = '1d'\nnegative_ttl = '0s'",
        )
        .unwrap();
        assert_eq!(set.upstream, "http://registry.example.org:8080");
        assert_eq!(set.list_ttl, HumanDuration(Duration::from_secs(30)));
        assert_eq!(set.release_ttl, HumanDuration(Duration::from_hours(24)));
        assert_eq!(set.negative_ttl, HumanDuration(Duration::ZERO));
        for config in [config, set] {
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_values_missing_upstream_and_unknown_keys_are_refused() {
        for text in [
            "",
            "upstream = 'registry.example.org'",
            "upstream = 'ftp://registry.example.org'",
            "upstream = 'https://user:key@registry.example.org'",
            "upstream = 'https://registry.example.org/?a=1'",
            "upstream = 'https://registry.example.org/#x'",
            "upstream = 'https://registry.example.org'\nlist_ttl = 'often'",
            "upstream = 'https://registry.example.org'\nttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
