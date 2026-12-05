//! The settings of a `conan` cache, and their resolution: defaults filled in, so `check-config`
//! prints exactly what runs.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

/// `ConanCenter`, the upstream when none is given: the `conancenter` remote Conan 2 configures by
/// default.
pub const DEFAULT_UPSTREAM: &str = "https://center2.conan.io";

/// How long a revision list, a `latest` pointer and a search are fresh: a revision uploaded since
/// reaches clients at most this late. `ConanCenter` itself lets them be kept as long.
pub const DEFAULT_LIST_TTL: Duration = Duration::from_mins(5);

/// How long a revision's file list and its `metadata/` files are fresh: metadata files may be
/// added to a revision, or changed, without a new revision; every other file is fixed by it.
pub const DEFAULT_FILES_TTL: Duration = Duration::from_hours(24);

/// How long an upstream 404 or 410 is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// The settings as written: everything optional.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: Option<String>,
    list_ttl: Option<HumanDuration>,
    files_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
}

/// A `conan` cache's settings, resolved. Reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct ConanConfig {
    /// The remote's URL, as `conan remote add` names it, without a trailing `/` (default
    /// `https://center2.conan.io`): its API is `<upstream>/v2/...`.
    pub upstream: String,
    /// How long revision lists, `latest` pointers and searches are fresh (default `5m`).
    pub list_ttl: HumanDuration,
    /// How long a revision's file list and its `metadata/` files are fresh (default `24h`).
    pub files_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
}

impl Default for ConanConfig {
    fn default() -> Self {
        Self {
            upstream: DEFAULT_UPSTREAM.to_owned(),
            list_ttl: HumanDuration(DEFAULT_LIST_TTL),
            files_ttl: HumanDuration(DEFAULT_FILES_TTL),
            negative_ttl: HumanDuration(DEFAULT_NEGATIVE_TTL),
        }
    }
}

/// Checks a remote's URL: `http` or `https`, a host, an optional path; no user-info, query or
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

impl TryFrom<Written> for ConanConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let defaults = Self::default();
        Ok(Self {
            upstream: match written.upstream {
                Some(text) => upstream(&text)?,
                None => defaults.upstream,
            },
            list_ttl: written.list_ttl.unwrap_or(defaults.list_ttl),
            files_ttl: written.files_ttl.unwrap_or(defaults.files_ttl),
            negative_ttl: written.negative_ttl.unwrap_or(defaults.negative_ttl),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::ConanConfig;

    fn parse(text: &str) -> Result<ConanConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn defaults_fill_in_and_the_printed_form_reads_back() {
        let config = parse("").unwrap();
        assert_eq!(config.upstream, "https://center2.conan.io");
        assert_eq!(config.list_ttl, HumanDuration(Duration::from_mins(5)));
        assert_eq!(config.files_ttl, HumanDuration(Duration::from_hours(24)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let set = parse(
            "upstream = 'https://artifactory.example.org/artifactory/api/conan/conan-local/'\n\
             list_ttl = '30s'\nfiles_ttl = '1h'\nnegative_ttl = '0s'",
        )
        .unwrap();
        assert_eq!(
            set.upstream,
            "https://artifactory.example.org/artifactory/api/conan/conan-local"
        );
        assert_eq!(set.list_ttl, HumanDuration(Duration::from_secs(30)));
        assert_eq!(set.files_ttl, HumanDuration(Duration::from_hours(1)));
        assert_eq!(set.negative_ttl, HumanDuration(Duration::ZERO));
        for config in [config, set] {
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_values_and_unknown_keys_are_refused() {
        for text in [
            "upstream = 'center2.conan.io'",
            "upstream = 'ftp://center2.conan.io'",
            "upstream = 'https://user:key@conan.example.org'",
            "upstream = 'https://conan.example.org/?a=1'",
            "upstream = 'https://conan.example.org/#x'",
            "list_ttl = 'often'",
            "ttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
