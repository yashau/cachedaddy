//! The settings of an `npm` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The public registry, the upstream when none is given.
pub const DEFAULT_UPSTREAM: &str = "https://registry.npmjs.org";

/// How long a packument is fresh: long enough that installs do not wait on upstream for every
/// package (a 2-minute freshness did, in production), short enough that a new release shows
/// within the half hour.
pub const DEFAULT_METADATA_TTL: Duration = Duration::from_mins(30);

/// How long an upstream 404 or 410 is remembered: the protocol trait's default.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// The registry the cache fetches from: `http` or `https`, a host, an optional path (a private
/// registry under `/api/npm/<repo>`, say); no query, fragment or credentials (those go in the
/// cache's `fetch.headers`). Kept without a trailing `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    base: String,
    /// The base without its scheme, host lowercased: what a tarball URL is matched against.
    bare: String,
}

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
        match uri.scheme_str() {
            Some("http" | "https") => {}
            _ => return fail("must be an http:// or https:// URL"),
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
        let given = text.trim_end_matches('/').to_owned();
        let path = uri.path().trim_end_matches('/');
        let scheme = uri.scheme_str().unwrap_or_default();
        let bare = format!("{}{path}", self::authority(scheme, authority.as_str()));
        Ok(Self { base: given, bare })
    }

    /// The base URL, without a trailing `/`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.base
    }

    /// The part of `url` below this registry, starting with `/`, if `url` is on it: the same
    /// host (without case), port and path prefix, over `http` or `https` (old packuments name
    /// their tarballs over `http`).
    #[must_use]
    pub fn below<'a>(&self, url: &'a str) -> Option<&'a str> {
        let (scheme, rest) = if let Some(rest) = strip_prefix_ignore_case(url, "https://") {
            ("https", rest)
        } else {
            ("http", strip_prefix_ignore_case(url, "http://")?)
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (theirs, path) = rest.split_at(end);
        let (mine, prefix) = self
            .bare
            .split_at(self.bare.find('/').unwrap_or(self.bare.len()));
        if authority(scheme, theirs) != mine {
            return None;
        }
        let below = path.strip_prefix(prefix)?;
        below.starts_with('/').then_some(below)
    }
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// An authority, lowercase, without its scheme's default port: registries name their tarballs
/// with `:443` or without it, whichever way the registry was configured (Verdaccio's issue 438
/// is this mismatch, which made it fetch such tarballs without the uplink's credentials).
fn authority(scheme: &str, authority: &str) -> String {
    let authority = authority.to_ascii_lowercase();
    let default = if scheme == "https" { ":443" } else { ":80" };
    match authority.strip_suffix(default) {
        Some(bare) => bare.to_owned(),
        None => authority,
    }
}

impl Serialize for Upstream {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.base)
    }
}

impl<'de> Deserialize<'de> for Upstream {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).map_err(de::Error::custom)
    }
}

/// What the registry's online endpoints do: `npm audit` (`POST
/// /-/npm/v1/security/advisories/bulk`, and the older `/-/npm/v1/security/audits/quick`),
/// `npm search` (`/-/v1/search`) and `npm ping` (`/-/ping`). Their answers depend on the moment
/// or on what the client sends, so they are never cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Online {
    /// Forwarded upstream and streamed back (R3: `npm audit` is forwarded).
    #[default]
    PassThrough,
    /// Answered 404 without asking upstream: nothing about a client's dependency tree leaves the
    /// network.
    Refuse,
}

/// An `npm` cache's settings, every default filled in. This is what `check-config` prints, and
/// reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NpmConfig {
    /// The registry (default `https://registry.npmjs.org`).
    #[serde(default = "default_upstream")]
    pub upstream: Upstream,
    /// How long a packument, a version document, the dist-tags, the registry's signing keys and
    /// a version's attestations are fresh before they are revalidated (default `30m`).
    #[serde(default = "default_metadata_ttl")]
    pub metadata_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    #[serde(default = "default_negative_ttl")]
    pub negative_ttl: HumanDuration,
    /// What the online endpoints do (default `pass-through`).
    #[serde(default)]
    pub online: Online,
}

fn default_upstream() -> Upstream {
    Upstream::new(DEFAULT_UPSTREAM).expect("the default upstream is valid")
}

const fn default_metadata_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_METADATA_TTL)
}

const fn default_negative_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_NEGATIVE_TTL)
}

impl Default for NpmConfig {
    fn default() -> Self {
        Self {
            upstream: default_upstream(),
            metadata_ttl: default_metadata_ttl(),
            negative_ttl: default_negative_ttl(),
            online: Online::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::{NpmConfig, Online, Upstream};

    fn parse(text: &str) -> Result<NpmConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn an_empty_section_is_the_public_registry_with_every_default() {
        let config = parse("").unwrap();
        assert_eq!(config, NpmConfig::default());
        assert_eq!(config.upstream.as_str(), "https://registry.npmjs.org");
        assert_eq!(config.metadata_ttl, HumanDuration(Duration::from_mins(30)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.online, Online::PassThrough);
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            r#"
            upstream = "https://npm.example.org/api/npm/main/"
            metadata_ttl = "10m"
            negative_ttl = "30s"
            online = "refuse"
            "#,
        )
        .unwrap();
        assert_eq!(
            config.upstream.as_str(),
            "https://npm.example.org/api/npm/main"
        );
        assert_eq!(config.metadata_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.online, Online::Refuse);
        let printed = toml::to_string(&config).unwrap();
        assert_eq!(parse(&printed).unwrap(), config, "{printed}");
    }

    #[test]
    fn bad_upstreams_unknown_keys_and_values_are_refused() {
        for text in [
            "upstream = 'registry.npmjs.org'",
            "upstream = 'ftp://registry.npmjs.org'",
            "upstream = 'https://user:pw@registry.npmjs.org'",
            "upstream = 'https://registry.npmjs.org/?a=1'",
            "upstream = 'https://registry.npmjs.org/#x'",
            "upstream = ['https://registry.npmjs.org']",
            "metadata_ttl = '30'",
            "online = 'sometimes'",
            "ttl = '1m'",
            "token = 'npm_x'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }

    #[test]
    fn a_url_is_below_the_upstream_on_its_host_and_path_over_either_scheme() {
        let public = Upstream::new("https://registry.npmjs.org/").unwrap();
        for (url, below) in [
            (
                "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
                Some("/a/-/a-1.0.0.tgz"),
            ),
            (
                "http://registry.npmjs.org/a/-/a-1.0.0.tgz",
                Some("/a/-/a-1.0.0.tgz"),
            ),
            (
                "HTTPS://Registry.NPMJS.org/a/-/a-1.0.0.tgz",
                Some("/a/-/a-1.0.0.tgz"),
            ),
            ("https://registry.npmjs.org.evil.test/a/-/a-1.0.0.tgz", None),
            ("https://registry.npmjs.org:8443/a/-/a-1.0.0.tgz", None),
            ("https://registry.yarnpkg.com/a/-/a-1.0.0.tgz", None),
            ("https://registry.npmjs.org", None),
            ("ftp://registry.npmjs.org/a", None),
            ("", None),
        ] {
            assert_eq!(public.below(url), below, "{url}");
        }
        let private = Upstream::new("https://npm.example.org:8443/api/npm/main").unwrap();
        assert_eq!(
            private.below("https://npm.example.org:8443/api/npm/main/a/-/a-1.tgz"),
            Some("/a/-/a-1.tgz")
        );
        assert_eq!(
            private.below("https://npm.example.org:8443/api/npm/mainx/a/-/a-1.tgz"),
            None
        );
        assert_eq!(
            private.below("https://npm.example.org/api/npm/main/a"),
            None
        );
        // The scheme's default port is the same host, written or not, either way round.
        let with_port = Upstream::new("https://npm.example.org:443/npm").unwrap();
        let without = Upstream::new("https://npm.example.org/npm").unwrap();
        for upstream in [&with_port, &without] {
            for url in [
                "https://npm.example.org/npm/a/-/a-1.tgz",
                "https://NPM.example.org:443/npm/a/-/a-1.tgz",
                "http://npm.example.org:80/npm/a/-/a-1.tgz",
            ] {
                assert_eq!(upstream.below(url), Some("/a/-/a-1.tgz"), "{url}");
            }
            assert_eq!(upstream.below("http://npm.example.org:443/npm/a"), None);
        }
        assert_eq!(with_port.as_str(), "https://npm.example.org:443/npm");
    }
}
