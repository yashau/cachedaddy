//! The settings of a `galaxy` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use cachedaddy_mirror::{Mirrored, RepoPath, Upstreams};
use serde::{Deserialize, Serialize};

/// How long the API root, a collection, and the lists of collections and of a collection's
/// versions are fresh before they are revalidated: a burst of installs asks upstream once, and a
/// new release reaches clients five minutes late at most.
pub const DEFAULT_INDEX_TTL: Duration = Duration::from_mins(5);

/// How long an upstream 404 or 410 is remembered: the protocol trait's default.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// A `galaxy` cache's settings, every default filled in. This is what `check-config` prints, and
/// reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Raw")]
pub struct GalaxyConfig {
    /// How long the API root, collections and version lists are fresh (default `5m`); a
    /// repository's own `index_ttl` overrides it.
    pub index_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
    /// The Galaxy servers, each under its own path (at least one).
    #[serde(rename = "repository")]
    pub repositories: Vec<Repository>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default = "default_index_ttl")]
    index_ttl: HumanDuration,
    #[serde(default = "default_negative_ttl")]
    negative_ttl: HumanDuration,
    #[serde(default, rename = "repository")]
    repositories: Vec<Repository>,
}

impl TryFrom<Raw> for GalaxyConfig {
    type Error = String;

    fn try_from(raw: Raw) -> Result<Self, String> {
        cachedaddy_mirror::check("a galaxy cache", &raw.repositories)?;
        Ok(Self {
            index_ttl: raw.index_ttl,
            negative_ttl: raw.negative_ttl,
            repositories: raw.repositories,
        })
    }
}

/// One Galaxy server, served under its own path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    /// Where it is served below the cache: `/galaxy`, or `/` for a cache that is one server.
    pub path: RepoPath,
    /// The server's root upstream (the URL a client's `--server` names, the directory holding
    /// `api/`), or a list of mirrors of it tried in order on a connect error, a timeout or a 5xx.
    pub upstream: Upstreams,
    /// This server's `index_ttl`, if not the cache's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_ttl: Option<HumanDuration>,
}

impl Mirrored for Repository {
    fn path(&self) -> &RepoPath {
        &self.path
    }

    fn upstreams(&self) -> &Upstreams {
        &self.upstream
    }
}

const fn default_index_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_INDEX_TTL)
}

const fn default_negative_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_NEGATIVE_TTL)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::GalaxyConfig;

    fn parse(text: &str) -> Result<GalaxyConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    const ONE: &str = r#"
        [[repository]]
        path = "/galaxy"
        upstream = "https://galaxy.ansible.com/"
    "#;

    #[test]
    fn one_repository_with_every_default() {
        let config = parse(ONE).unwrap();
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(5)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let repository = &config.repositories[0];
        assert_eq!(repository.path.as_str(), "/galaxy");
        assert_eq!(
            repository.upstream.0[0].as_str(),
            "https://galaxy.ansible.com"
        );
        assert_eq!(repository.index_ttl, None);
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            r#"
            index_ttl = "10m"
            negative_ttl = "30s"

            [[repository]]
            path = "/galaxy/"
            upstream = ["https://galaxy.ansible.com", "https://galaxy-mirror.example.org"]
            index_ttl = "1m"

            [[repository]]
            path = "/"
            upstream = "https://hub.example.org"
            "#,
        )
        .unwrap();
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_secs(30)));
        assert_eq!(config.repositories[0].upstream.0.len(), 2);
        assert_eq!(
            config.repositories[0].index_ttl,
            Some(HumanDuration(Duration::from_mins(1)))
        );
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
            "index_ttl = '5m'",
            &format!("{ONE}\n[[repository]]\npath = '/galaxy'\nupstream = 'http://x.test'"),
            "[[repository]]\npath = 'galaxy'\nupstream = 'http://x.test'",
            "[[repository]]\npath = '/u'\nupstream = 'ftp://x.test/u'",
            "[[repository]]\npath = '/u'\nupstream = []",
            "[[repository]]\npath = '/u'",
            "[[repository]]\npath = '/u'\nupstream = 'https://user:pw@x.test'",
            &format!("{ONE}\nttl = '1m'"),
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
