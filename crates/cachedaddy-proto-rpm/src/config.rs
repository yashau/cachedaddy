//! The settings of an `rpm` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use cachedaddy_mirror::{Mirrored, Pattern, RepoPath, Upstreams};
use serde::{Deserialize, Serialize};

/// How long a repository's `repodata/repomd.xml` (and its signature, its key and any metadata
/// file by a plain name) is fresh before it is revalidated: a burst of `dnf makecache`s asks
/// upstream once, and an update shows two minutes late at most.
pub const DEFAULT_METADATA_TTL: Duration = Duration::from_mins(2);

/// How long an upstream 404 or 410 is remembered: the protocol trait's default.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// What a repository serves when it names no `paths`: every repository's metadata directory and
/// every package below the repository's path, at any depth (a tree such as Fedora's holds many
/// repositories), and the files zypper asks for beside `repodata/` (`media.1/media`, `content`,
/// `gpg-pubkey-*.asc`).
pub const DEFAULT_PATHS: [&str; 6] = [
    "/**/repodata/*",
    "/**/*.rpm",
    "/**/*.drpm",
    "/**/media.1/media",
    "/**/content",
    "/**/gpg-pubkey-*.asc",
];

/// An `rpm` cache's settings, every default filled in. This is what `check-config` prints, and
/// reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Raw")]
pub struct RpmConfig {
    /// How long `repomd.xml`, its signature and key, and metadata files by a plain name are
    /// fresh (default `2m`); a repository's own `metadata_ttl` overrides it.
    pub metadata_ttl: HumanDuration,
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
    #[serde(default = "default_metadata_ttl")]
    metadata_ttl: HumanDuration,
    #[serde(default = "default_negative_ttl")]
    negative_ttl: HumanDuration,
    #[serde(default, rename = "repository")]
    repositories: Vec<Repository>,
}

impl TryFrom<Raw> for RpmConfig {
    type Error = String;

    fn try_from(raw: Raw) -> Result<Self, String> {
        cachedaddy_mirror::check("an rpm cache", &raw.repositories)?;
        Ok(Self {
            metadata_ttl: raw.metadata_ttl,
            negative_ttl: raw.negative_ttl,
            repositories: raw.repositories,
        })
    }
}

/// One upstream tree of repositories, served under its own path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    /// Where it is served below the cache: `/fedora`, `/rocky`, or `/` for a cache that is one
    /// tree.
    pub path: RepoPath,
    /// The tree's root upstream (a repository's directory, the one holding `repodata/`, or any
    /// directory above it), or a list of mirrors of it tried in order on a connect error, a
    /// timeout or a 5xx.
    pub upstream: Upstreams,
    /// The paths below the tree it serves; anything else is 404 without asking upstream
    /// (default `["/**/repodata/*", "/**/*.rpm", "/**/*.drpm", "/**/media.1/media",
    /// "/**/content", "/**/gpg-pubkey-*.asc"]`).
    #[serde(default = "default_paths")]
    pub paths: Vec<Pattern>,
    /// This tree's `metadata_ttl`, if not the cache's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_ttl: Option<HumanDuration>,
}

impl Mirrored for Repository {
    fn path(&self) -> &RepoPath {
        &self.path
    }

    fn upstreams(&self) -> &Upstreams {
        &self.upstream
    }
}

impl Repository {
    /// Whether `rest` (the segments below the repository) is in its allowlist.
    #[must_use]
    pub fn allows(&self, rest: &[String]) -> bool {
        self.paths.iter().any(|pattern| pattern.matches(rest))
    }
}

fn default_paths() -> Vec<Pattern> {
    DEFAULT_PATHS
        .iter()
        .map(|text| Pattern::new(text).expect("the default paths are valid"))
        .collect()
}

const fn default_metadata_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_METADATA_TTL)
}

const fn default_negative_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_NEGATIVE_TTL)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::RpmConfig;

    fn parse(text: &str) -> Result<RpmConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    const ONE: &str = r#"
        [[repository]]
        path = "/fedora"
        upstream = "https://dl.fedoraproject.org/pub/fedora/linux/"
    "#;

    #[test]
    fn one_repository_with_every_default() {
        let config = parse(ONE).unwrap();
        assert_eq!(config.metadata_ttl, HumanDuration(Duration::from_mins(2)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let repository = &config.repositories[0];
        assert_eq!(repository.path.as_str(), "/fedora");
        assert_eq!(
            repository.upstream.0[0].as_str(),
            "https://dl.fedoraproject.org/pub/fedora/linux"
        );
        let paths: Vec<String> = repository.paths.iter().map(ToString::to_string).collect();
        assert_eq!(
            paths,
            [
                "/**/repodata/*",
                "/**/*.rpm",
                "/**/*.drpm",
                "/**/media.1/media",
                "/**/content",
                "/**/gpg-pubkey-*.asc"
            ]
        );
        assert_eq!(repository.metadata_ttl, None);
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            r#"
            metadata_ttl = "5m"
            negative_ttl = "30s"

            [[repository]]
            path = "/rocky/"
            upstream = ["https://download.rockylinux.org/pub/rocky", "https://mirror.example.org/rocky"]
            paths = ["/10/**"]
            metadata_ttl = "1m"

            [[repository]]
            path = "/"
            upstream = "https://download.docker.com/linux/fedora"
            "#,
        )
        .unwrap();
        assert_eq!(config.metadata_ttl, HumanDuration(Duration::from_mins(5)));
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
            "metadata_ttl = '2m'",
            &format!("{ONE}\n[[repository]]\npath = '/fedora'\nupstream = 'http://x.test'"),
            "[[repository]]\npath = 'fedora'\nupstream = 'http://x.test'",
            "[[repository]]\npath = '/u'\nupstream = 'ftp://x.test/u'",
            "[[repository]]\npath = '/u'\nupstream = []",
            "[[repository]]\npath = '/u'",
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test'\npaths = ['repodata']",
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test'\nrelease_ttl = '1m'",
            &format!("{ONE}\nttl = '1m'"),
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
