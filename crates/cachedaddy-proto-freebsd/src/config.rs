//! The settings of a `freebsd` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use cachedaddy_mirror::{Mirrored, Pattern, RepoPath, Upstreams};
use serde::{Deserialize, Serialize};

/// How long a repository's catalogue (`meta.conf`, `data.pkg`, `packagesite.pkg`, `files.pkg`),
/// the files of `Latest/` and the packages not named by their hash are fresh before they are
/// revalidated: a burst of `pkg update`s asks upstream once, and a new build shows two minutes
/// late at most.
pub const DEFAULT_INDEX_TTL: Duration = Duration::from_mins(2);

/// How long an upstream 404 or 410 is remembered: the protocol trait's default.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// What a repository serves when it names no `paths`: every catalogue, package and `Latest/`
/// signature below the tree, at any depth (FreeBSD's holds every ABI and branch).
pub const DEFAULT_PATHS: [&str; 9] = [
    "/**/meta.conf",
    "/**/meta.txz",
    "/**/*.pkg",
    "/**/*.tzst",
    "/**/*.txz",
    "/**/*.tbz",
    "/**/*.tgz",
    "/**/*.tar",
    "/**/Latest/*.sig",
];

/// A `freebsd` cache's settings, every default filled in. This is what `check-config` prints,
/// and reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Raw")]
pub struct FreebsdConfig {
    /// How long catalogues (and everything else but packages named by their hash) are fresh
    /// (default `2m`); a repository's own `index_ttl` overrides it.
    pub index_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
    /// The trees, each under its own path (at least one).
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

impl TryFrom<Raw> for FreebsdConfig {
    type Error = String;

    fn try_from(raw: Raw) -> Result<Self, String> {
        cachedaddy_mirror::check("a freebsd cache", &raw.repositories)?;
        Ok(Self {
            index_ttl: raw.index_ttl,
            negative_ttl: raw.negative_ttl,
            repositories: raw.repositories,
        })
    }
}

/// One upstream tree of pkg repositories, served under its own path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    /// Where it is served below the cache: `/freebsd`, or `/` for a cache that is one tree.
    pub path: RepoPath,
    /// The tree's root upstream (a repository's directory, the one holding `meta.conf`, or any
    /// directory above it: `https://pkg.FreeBSD.org` holds every ABI and branch), or a list of
    /// mirrors of it tried in order on a connect error, a timeout or a 5xx.
    pub upstream: Upstreams,
    /// The paths below the tree it serves; anything else is 404 without asking upstream
    /// (default: every catalogue, package and `Latest/` signature, [`DEFAULT_PATHS`]).
    #[serde(default = "default_paths")]
    pub paths: Vec<Pattern>,
    /// This tree's `index_ttl`, if not the cache's.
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

    use super::FreebsdConfig;

    fn parse(text: &str) -> Result<FreebsdConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    const ONE: &str = r#"
        [[repository]]
        path = "/freebsd"
        upstream = "https://pkg.FreeBSD.org/"
    "#;

    #[test]
    fn one_repository_with_every_default() {
        let config = parse(ONE).unwrap();
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(2)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let repository = &config.repositories[0];
        assert_eq!(repository.path.as_str(), "/freebsd");
        assert_eq!(repository.upstream.0[0].as_str(), "https://pkg.FreeBSD.org");
        let paths: Vec<String> = repository.paths.iter().map(ToString::to_string).collect();
        assert_eq!(
            paths,
            [
                "/**/meta.conf",
                "/**/meta.txz",
                "/**/*.pkg",
                "/**/*.tzst",
                "/**/*.txz",
                "/**/*.tbz",
                "/**/*.tgz",
                "/**/*.tar",
                "/**/Latest/*.sig",
            ]
        );
        assert_eq!(repository.index_ttl, None);
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            r#"
            index_ttl = "5m"
            negative_ttl = "30s"

            [[repository]]
            path = "/freebsd/"
            upstream = ["https://pkg.FreeBSD.org", "https://mirror.example.org/freebsd"]
            paths = ["/FreeBSD:14:amd64/**"]
            index_ttl = "1m"

            [[repository]]
            path = "/"
            upstream = "https://packages.example.org/poudriere/14amd64-default"
            "#,
        )
        .unwrap();
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(5)));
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
            "index_ttl = '2m'",
            &format!("{ONE}\n[[repository]]\npath = '/freebsd'\nupstream = 'http://x.test'"),
            "[[repository]]\npath = 'freebsd'\nupstream = 'http://x.test'",
            "[[repository]]\npath = '/u'\nupstream = 'pkg+https://x.test/u'",
            "[[repository]]\npath = '/u'\nupstream = []",
            "[[repository]]\npath = '/u'",
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test'\npaths = ['All']",
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test'\nmirror_type = 'srv'",
            &format!("{ONE}\nttl = '1m'"),
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
