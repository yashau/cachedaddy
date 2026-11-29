//! The settings of an `apt` cache.

use std::collections::BTreeSet;
use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::pattern::Pattern;

/// How long a suite's `InRelease` (and `Release`, `Release.gpg`, and its index files by name) is
/// fresh before it is revalidated. apt-cacher-ng holds index files 27 seconds
/// (`FreshIndexMaxAge`), approx 60 minutes (`$interval`); two minutes keeps a security update a
/// couple of minutes behind the archive while a burst of `apt-get update`s asks upstream once.
pub const DEFAULT_RELEASE_TTL: Duration = Duration::from_mins(2);

/// How long an upstream 404 or 410 is remembered: the protocol trait's default.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// What a repository serves when it names no `paths`: the archive layout.
pub const DEFAULT_PATHS: [&str; 2] = ["/dists/**", "/pool/**"];

/// An `apt` cache's settings, every default filled in. This is what `check-config` prints, and
/// reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Raw")]
pub struct AptConfig {
    /// How long `InRelease`, `Release`, `Release.gpg` and the index files fetched by name are
    /// fresh (default `2m`); a repository's own `release_ttl` overrides it.
    pub release_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
    /// The repositories, each under its own path (at least one).
    #[serde(rename = "repository")]
    pub repositories: Vec<Repository>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default = "default_release_ttl")]
    release_ttl: HumanDuration,
    #[serde(default = "default_negative_ttl")]
    negative_ttl: HumanDuration,
    #[serde(default, rename = "repository")]
    repositories: Vec<Repository>,
}

impl TryFrom<Raw> for AptConfig {
    type Error = String;

    fn try_from(raw: Raw) -> Result<Self, String> {
        if raw.repositories.is_empty() {
            return Err(
                "an apt cache needs at least one [[cache.repository]] (path and upstream)"
                    .to_owned(),
            );
        }
        let mut seen = BTreeSet::new();
        for repository in &raw.repositories {
            if !seen.insert(repository.path.as_str()) {
                return Err(format!(
                    "repository path {:?} is configured twice",
                    repository.path.as_str()
                ));
            }
        }
        Ok(Self {
            release_ttl: raw.release_ttl,
            negative_ttl: raw.negative_ttl,
            repositories: raw.repositories,
        })
    }
}

/// One upstream repository, served under its own path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    /// Where it is served below the cache: `/ubuntu`, `/docker/ubuntu`, or `/` for a cache that
    /// is one repository.
    pub path: RepoPath,
    /// The repository's root (the directory holding `dists/` and `pool/`), or a list of mirrors
    /// of it tried in order on a connect error, a timeout or a 5xx (R2).
    pub upstream: Upstreams,
    /// The paths below the repository it serves; anything else is 404 without asking upstream
    /// (default `["/dists/**", "/pool/**"]`; a flat repository wants `["/**"]`).
    #[serde(default = "default_paths")]
    pub paths: Vec<Pattern>,
    /// This repository's `release_ttl`, if not the cache's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_ttl: Option<HumanDuration>,
}

impl Repository {
    /// Whether `rest` (the segments below the repository) is in its allowlist.
    #[must_use]
    pub fn allows(&self, rest: &[String]) -> bool {
        self.paths.iter().any(|pattern| pattern.matches(rest))
    }
}

/// A repository's path below the cache: `/`, or segments of letters, digits and `-._~+`.
/// Kept without a trailing `/`, `/` as the empty path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoPath {
    text: String,
    segments: Vec<String>,
}

impl RepoPath {
    /// Checks a repository path.
    ///
    /// # Errors
    ///
    /// A message saying what is wrong with it.
    pub fn new(text: &str) -> Result<Self, String> {
        let rest = text
            .strip_prefix('/')
            .ok_or_else(|| format!("repository path {text:?} must start with /"))?;
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.is_empty() {
            return Ok(Self {
                text: String::new(),
                segments: Vec::new(),
            });
        }
        let segments: Vec<String> = rest.split('/').map(str::to_owned).collect();
        let valid = |s: &String| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~+".contains(&b))
        };
        if !segments.iter().all(valid) {
            return Err(format!(
                "repository path {text:?}: segments of letters, digits and -._~+ only"
            ));
        }
        Ok(Self {
            text: format!("/{rest}"),
            segments,
        })
    }

    /// The path, `""` for the cache's root.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Its segments.
    #[must_use]
    pub fn segments(&self) -> &[String] {
        &self.segments
    }
}

impl Serialize for RepoPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(if self.text.is_empty() {
            "/"
        } else {
            &self.text
        })
    }
}

impl<'de> Deserialize<'de> for RepoPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).map_err(de::Error::custom)
    }
}

/// A repository's upstream root: `http` or `https`, a host, an optional path; no query, fragment
/// or credentials (those go in the cache's `fetch.headers`). Kept without a trailing `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    base: String,
    host: String,
    port: Option<u16>,
    segments: Vec<String>,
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
        let default = match uri.scheme_str() {
            Some("http") => 80,
            Some("https") => 443,
            _ => return fail("must be an http:// or https:// URL"),
        };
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
        let segments = uri
            .path()
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        Ok(Self {
            base: text.trim_end_matches('/').to_owned(),
            host: authority.host().to_ascii_lowercase(),
            port: authority.port_u16().filter(|&port| port != default),
            segments,
        })
    }

    /// The base URL, without a trailing `/`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.base
    }

    /// Whether a request's authority (`host[:port]`, from its base URL with `scheme`) names this
    /// upstream's host and port, either scheme's default port written or not.
    #[must_use]
    pub fn is_host(&self, authority: &str, scheme_default: u16) -> bool {
        let Ok(authority) = authority.parse::<http::uri::Authority>() else {
            return false;
        };
        let port = authority.port_u16().filter(|&port| port != scheme_default);
        authority.host().eq_ignore_ascii_case(&self.host) && port == self.port
    }

    /// The segments of its path.
    #[must_use]
    pub fn segments(&self) -> &[String] {
        &self.segments
    }
}

/// One upstream or an ordered list of mirrors; written as a string or a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstreams(pub Vec<Upstream>);

impl Serialize for Upstreams {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => serializer.serialize_str(one.as_str()),
            all => serializer.collect_seq(all.iter().map(Upstream::as_str)),
        }
    }
}

impl<'de> Deserialize<'de> for Upstreams {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Given {
            One(String),
            Many(Vec<String>),
        }
        let texts = match Given::deserialize(deserializer)? {
            Given::One(text) => vec![text],
            Given::Many(texts) => texts,
        };
        if texts.is_empty() {
            return Err(de::Error::custom("upstream: give at least one URL"));
        }
        texts
            .iter()
            .map(|text| Upstream::new(text))
            .collect::<Result<_, _>>()
            .map(Self)
            .map_err(de::Error::custom)
    }
}

fn default_paths() -> Vec<Pattern> {
    DEFAULT_PATHS
        .iter()
        .map(|text| Pattern::new(text).expect("the default paths are valid"))
        .collect()
}

const fn default_release_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_RELEASE_TTL)
}

const fn default_negative_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_NEGATIVE_TTL)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::{AptConfig, Upstream};

    fn parse(text: &str) -> Result<AptConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    const ONE: &str = r#"
        [[repository]]
        path = "/ubuntu"
        upstream = "http://archive.ubuntu.com/ubuntu/"
    "#;

    #[test]
    fn one_repository_with_every_default() {
        let config = parse(ONE).unwrap();
        assert_eq!(config.release_ttl, HumanDuration(Duration::from_mins(2)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let repository = &config.repositories[0];
        assert_eq!(repository.path.as_str(), "/ubuntu");
        assert_eq!(
            repository.upstream.0[0].as_str(),
            "http://archive.ubuntu.com/ubuntu"
        );
        let paths: Vec<String> = repository.paths.iter().map(ToString::to_string).collect();
        assert_eq!(paths, ["/dists/**", "/pool/**"]);
        assert_eq!(repository.release_ttl, None);
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            r#"
            release_ttl = "5m"
            negative_ttl = "30s"

            [[repository]]
            path = "/ubuntu/"
            upstream = ["http://archive.ubuntu.com/ubuntu", "https://mirror.example.org/ubuntu"]
            paths = ["/dists/noble*/**", "/pool/**"]
            release_ttl = "1m"

            [[repository]]
            path = "/"
            upstream = "https://download.docker.com/linux/ubuntu"
            "#,
        )
        .unwrap();
        assert_eq!(config.release_ttl, HumanDuration(Duration::from_mins(5)));
        assert_eq!(config.repositories[0].upstream.0.len(), 2);
        assert_eq!(config.repositories[1].path.as_str(), "");
        let printed = toml::to_string(&config).unwrap();
        assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        let printed = toml::to_string(&parse(ONE).unwrap()).unwrap();
        assert_eq!(parse(&printed).unwrap(), parse(ONE).unwrap(), "{printed}");
    }

    #[test]
    fn bad_settings_are_refused() {
        for text in [
            "",
            "release_ttl = '2m'",
            &format!("{ONE}\n[[repository]]\npath = '/ubuntu'\nupstream = 'http://x.test'"),
            "[[repository]]\npath = 'ubuntu'\nupstream = 'http://x.test'",
            "[[repository]]\npath = '/ub untu'\nupstream = 'http://x.test'",
            "[[repository]]\npath = '/a/../b'\nupstream = 'http://x.test'",
            "[[repository]]\npath = '/u'\nupstream = 'x.test/u'",
            "[[repository]]\npath = '/u'\nupstream = 'ftp://x.test/u'",
            "[[repository]]\npath = '/u'\nupstream = 'http://me:pw@x.test/u'",
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test/u?a=1'",
            "[[repository]]\npath = '/u'\nupstream = []",
            "[[repository]]\npath = '/u'",
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test'\npaths = ['pool']",
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test'\nsuites = ['noble']",
            &format!("{ONE}\nttl = '1m'"),
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }

    #[test]
    fn an_upstream_names_its_host_with_or_without_default_ports() {
        let ubuntu = Upstream::new("http://Archive.Ubuntu.com/ubuntu").unwrap();
        assert!(ubuntu.is_host("archive.ubuntu.com", 80));
        assert!(ubuntu.is_host("ARCHIVE.ubuntu.com:80", 80));
        assert!(!ubuntu.is_host("archive.ubuntu.com:8080", 80));
        assert!(!ubuntu.is_host("security.ubuntu.com", 80));
        let secure = Upstream::new("https://deb.example.org:8443/x").unwrap();
        assert!(secure.is_host("deb.example.org:8443", 80));
        assert!(!secure.is_host("deb.example.org", 80));
        assert_eq!(secure.segments(), ["x"]);
    }
}
