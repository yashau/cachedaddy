//! The settings of a `composer` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Packagist's metadata repository (`packages.json`, `/p2/`), the upstream when none is given.
pub const DEFAULT_UPSTREAM: &str = "https://repo.packagist.org";

/// Packagist's web API (search, the package list, providers, download notifications, security
/// advisories): the host the `packages.json` of `repo.packagist.org` names for them.
pub const DEFAULT_API: &str = "https://packagist.org";

/// Where GitHub's archives are fetched from: the host `api.github.com`'s `zipball` redirects to.
pub const DEFAULT_CODELOAD: &str = "https://codeload.github.com";

/// How long `packages.json` and a package's metadata are fresh: ten minutes (design.md's table).
/// Packagist's CDN serves them with `max-age=900`; Composer revalidates every metadata file it
/// reads on every run with `If-Modified-Since`, which the cache answers itself, so the TTL only
/// bounds how long a new release takes to show through the cache.
pub const DEFAULT_METADATA_TTL: Duration = Duration::from_mins(10);

/// How long an upstream 404 or 410 is remembered: the protocol trait's default.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// A base URL: `http` or `https`, a host, an optional path; no query, fragment or credentials.
/// Kept without a trailing `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base(String);

impl Base {
    /// Checks and normalises a base URL; `what` names the key in messages.
    ///
    /// # Errors
    ///
    /// A message saying what is wrong with it.
    pub fn new(what: &str, text: &str) -> Result<Self, String> {
        let fail = |why: &str| Err(format!("{what} {text:?}: {why}"));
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
        if text.contains('#') || uri.query().is_some() {
            return fail("must not have a query or a fragment");
        }
        Ok(Self(text.trim_end_matches('/').to_owned()))
    }

    /// The base URL, without a trailing `/`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What the repository's online endpoints do through the cache: search, the package list,
/// providers, download notifications and the security advisory API. Their answers depend on the
/// moment (or are writes, for notifications), so none is ever cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Online {
    /// Forwarded to the API and streamed back; `packages.json` names the cache for each.
    #[default]
    PassThrough,
    /// Left out of `packages.json`, and answered 404 without asking upstream.
    Refuse,
}

/// A host the cache fetches dist archives from, besides GitHub's (always served, from
/// `codeload.github.com`): a lowercase DNS name, with an optional port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistHost(String);

impl DistHost {
    /// Checks a host name.
    ///
    /// # Errors
    ///
    /// A message if it is not a host name.
    pub fn new(text: &str) -> Result<Self, String> {
        let host = text.to_ascii_lowercase();
        let (name, port) = match host.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host.as_str(), None),
        };
        let name_ok = !name.is_empty()
            && name.len() <= 253
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        let port_ok = port.is_none_or(|port| port.parse::<u16>().is_ok_and(|port| port > 0));
        if !name_ok || !port_ok {
            return Err(format!(
                "dist_hosts {text:?}: must be a host name, with an optional port"
            ));
        }
        Ok(Self(host))
    }

    /// The host, lowercase.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A `composer` cache's settings, every default filled in. This is what `check-config` prints,
/// and reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Given")]
pub struct ComposerConfig {
    /// The Composer repository: where `packages.json` and `/p2/` are (default
    /// `https://repo.packagist.org`).
    pub upstream: Base,
    /// The web API the online endpoints go to (default, for Packagist only,
    /// `https://packagist.org`; none for any other upstream unless given).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api: Option<Base>,
    /// How long `packages.json` and each metadata file are fresh (default `10m`).
    pub metadata_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
    /// What the online endpoints do (default `pass-through`).
    pub online: Online,
    /// Hosts besides GitHub whose dist archives are fetched through the cache (default none).
    /// A dist on any other host keeps its own URL, and Composer fetches it directly.
    pub dist_hosts: Vec<DistHost>,
    /// Where GitHub's archives by commit are fetched from (default
    /// `https://codeload.github.com`): `<codeload>/<owner>/<repo>/legacy.zip/<commit>`.
    pub codeload: Base,
}

/// The settings as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Given {
    upstream: Option<String>,
    api: Option<String>,
    #[serde(default = "default_metadata_ttl")]
    metadata_ttl: HumanDuration,
    #[serde(default = "default_negative_ttl")]
    negative_ttl: HumanDuration,
    #[serde(default)]
    online: Online,
    #[serde(default)]
    dist_hosts: Vec<String>,
    codeload: Option<String>,
}

impl TryFrom<Given> for ComposerConfig {
    type Error = String;

    fn try_from(given: Given) -> Result<Self, String> {
        let upstream = Base::new(
            "upstream",
            given.upstream.as_deref().unwrap_or(DEFAULT_UPSTREAM),
        )?;
        let api = match (&given.api, upstream.as_str() == DEFAULT_UPSTREAM) {
            (Some(text), _) => Some(Base::new("api", text)?),
            (None, true) => Some(Base::new("api", DEFAULT_API)?),
            (None, false) => None,
        };
        let mut dist_hosts = given
            .dist_hosts
            .iter()
            .map(|host| DistHost::new(host))
            .collect::<Result<Vec<_>, _>>()?;
        dist_hosts.sort_by(|a, b| a.0.cmp(&b.0));
        dist_hosts.dedup();
        Ok(Self {
            upstream,
            api,
            metadata_ttl: given.metadata_ttl,
            negative_ttl: given.negative_ttl,
            online: given.online,
            dist_hosts,
            codeload: Base::new(
                "codeload",
                given.codeload.as_deref().unwrap_or(DEFAULT_CODELOAD),
            )?,
        })
    }
}

impl Default for ComposerConfig {
    fn default() -> Self {
        Self::try_from(Given {
            upstream: None,
            api: None,
            metadata_ttl: default_metadata_ttl(),
            negative_ttl: default_negative_ttl(),
            online: Online::default(),
            dist_hosts: Vec::new(),
            codeload: None,
        })
        .expect("the defaults are valid")
    }
}

const fn default_metadata_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_METADATA_TTL)
}

const fn default_negative_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_NEGATIVE_TTL)
}

impl Serialize for Base {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Base {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new("url", &text).map_err(de::Error::custom)
    }
}

impl Serialize for DistHost {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for DistHost {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::{ComposerConfig, Online};

    fn parse(text: &str) -> Result<ComposerConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn an_empty_section_is_packagist_with_every_default() {
        let config = parse("").unwrap();
        assert_eq!(config, ComposerConfig::default());
        assert_eq!(config.upstream.as_str(), "https://repo.packagist.org");
        assert_eq!(config.api.unwrap().as_str(), "https://packagist.org");
        assert_eq!(config.metadata_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.online, Online::PassThrough);
        assert_eq!(config.dist_hosts, []);
        assert_eq!(config.codeload.as_str(), "https://codeload.github.com");
        assert_eq!(
            parse("upstream = 'https://repo.packagist.org/'").unwrap(),
            ComposerConfig::default()
        );
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            r#"
            upstream = "https://composer.example.org/repo/"
            api = "https://composer.example.org/"
            metadata_ttl = "5m"
            negative_ttl = "30s"
            online = "refuse"
            dist_hosts = ["GitLab.com", "bitbucket.org", "gitlab.com", "dl.example.org:8443"]
            codeload = "https://codeload.example.org/"
            "#,
        )
        .unwrap();
        assert_eq!(
            config.upstream.as_str(),
            "https://composer.example.org/repo"
        );
        assert_eq!(
            config
                .dist_hosts
                .iter()
                .map(super::DistHost::as_str)
                .collect::<Vec<_>>(),
            ["bitbucket.org", "dl.example.org:8443", "gitlab.com"]
        );
        assert_eq!(config.online, Online::Refuse);
        assert_eq!(config.codeload.as_str(), "https://codeload.example.org");
        let printed = toml::to_string(&config).unwrap();
        assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        let printed = toml::to_string(&ComposerConfig::default()).unwrap();
        assert_eq!(parse(&printed).unwrap(), ComposerConfig::default());
    }

    #[test]
    fn another_upstream_has_no_api_unless_given() {
        let config = parse("upstream = 'https://composer.example.org'").unwrap();
        assert_eq!(config.api, None);
        let printed = toml::to_string(&config).unwrap();
        assert!(!printed.contains("api"), "{printed}");
    }

    #[test]
    fn bad_values_and_unknown_keys_are_refused() {
        for text in [
            "upstream = 'repo.packagist.org'",
            "upstream = 'ftp://repo.packagist.org'",
            "upstream = 'https://u:p@repo.packagist.org'",
            "upstream = 'https://repo.packagist.org/?a=1'",
            "api = 'https://packagist.org/#x'",
            "metadata_ttl = '60'",
            "online = 'sometimes'",
            "dist_hosts = ['https://gitlab.com']",
            "dist_hosts = ['gitlab.com/x']",
            "dist_hosts = ['gitlab.com:0']",
            "dist_hosts = ['']",
            "ttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
