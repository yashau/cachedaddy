//! The settings of a `git` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// The default upstream: GitHub, whose smart-HTTP URLs are `https://github.com/<owner>/<repo>`.
pub const DEFAULT_UPSTREAM: &str = "https://github.com";

/// How long a ref advertisement (`info/refs`) and a protocol v2 `ls-refs` answer are fresh: a
/// client sees a pushed commit at most this late.
pub const DEFAULT_REFS_TTL: Duration = Duration::from_mins(1);

/// How long an `upload-pack` answer to a clone-shaped request (wants and no haves) is fresh.
/// The objects a commit names never change, but upstreams answer an error in a `200` too
/// (`ERR upload-pack: not our ref`, for a commit not pushed yet), and the cache cannot tell one
/// from a pack, so no answer is kept for ever.
pub const DEFAULT_PACK_TTL: Duration = Duration::from_hours(1);

/// How long an upstream 404 (or refusal, see [`crate::Git`]) is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// The base URL of a git server: `http` or `https`, a host, an optional path; no query,
/// fragment or credentials (those go in the cache's `fetch.headers`). Kept without a trailing
/// `/`. A client's repository path is appended to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream(String);

impl Upstream {
    /// Checks and normalises a base URL.
    ///
    /// # Errors
    ///
    /// A message saying what is wrong with it.
    pub fn new(text: &str) -> Result<Self, String> {
        let fail = |why: &str| Err(format!("upstream {text:?}: {why}"));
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
        if uri.query().is_some() || text.contains('#') {
            return fail("must not have a query or fragment");
        }
        Ok(Self(text.trim_end_matches('/').to_owned()))
    }

    /// The base URL, without a trailing `/`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Serialize for Upstream {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Upstream {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).map_err(de::Error::custom)
    }
}

/// A `git` cache's settings, every default filled in. This is what `check-config` prints, and
/// reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitConfig {
    /// The git server (default `https://github.com`). One server per cache: two servers'
    /// repositories are not mirrors of each other, so a second server is a second cache.
    #[serde(default = "default_upstream")]
    pub upstream: Upstream,
    /// How long `info/refs` and a protocol v2 `ls-refs` answer are fresh (default `1m`).
    #[serde(default = "default_refs_ttl")]
    pub refs_ttl: HumanDuration,
    /// How long the answer to a clone-shaped `upload-pack` request is fresh (default `1h`).
    #[serde(default = "default_pack_ttl")]
    pub pack_ttl: HumanDuration,
    /// How long an upstream 404 or refusal is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    #[serde(default = "default_negative_ttl")]
    pub negative_ttl: HumanDuration,
}

fn default_upstream() -> Upstream {
    Upstream::new(DEFAULT_UPSTREAM).expect("the built-in upstream is valid")
}

const fn default_refs_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_REFS_TTL)
}

const fn default_pack_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_PACK_TTL)
}

const fn default_negative_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_NEGATIVE_TTL)
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            upstream: default_upstream(),
            refs_ttl: default_refs_ttl(),
            pack_ttl: default_pack_ttl(),
            negative_ttl: default_negative_ttl(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::GitConfig;

    fn parse(text: &str) -> Result<GitConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn an_empty_section_is_github_with_the_default_ttls() {
        let config = parse("").unwrap();
        assert_eq!(config, GitConfig::default());
        assert_eq!(config.upstream.as_str(), "https://github.com");
        assert_eq!(config.refs_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.pack_ttl, HumanDuration(Duration::from_hours(1)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let printed = toml::to_string(&config).unwrap();
        assert!(
            printed.contains("upstream = \"https://github.com\""),
            "{printed}"
        );
        assert_eq!(parse(&printed).unwrap(), config);
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            "upstream = 'https://git.example.org/scm/'\nrefs_ttl = '30s'\npack_ttl = '1d'\nnegative_ttl = '0s'",
        )
        .unwrap();
        assert_eq!(config.upstream.as_str(), "https://git.example.org/scm");
        assert_eq!(config.refs_ttl, HumanDuration(Duration::from_secs(30)));
        assert_eq!(config.pack_ttl, HumanDuration(Duration::from_hours(24)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::ZERO));
        let printed = toml::to_string(&config).unwrap();
        assert_eq!(parse(&printed).unwrap(), config, "{printed}");
    }

    #[test]
    fn bad_upstreams_unknown_keys_and_values_are_refused() {
        for text in [
            "upstream = 'github.com'",
            "upstream = 'ssh://git@github.com'",
            "upstream = 'https://user:token@github.com'",
            "upstream = 'https://github.com/?a=1'",
            "upstream = ['https://github.com']",
            "refs_ttl = '1'",
            "pack_ttl = 'forever'",
            "ttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
