//! The settings of an `arch` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use cachedaddy_mirror::{Mirrored, Pattern, RepoPath, Upstreams};
use serde::{Deserialize, Serialize};

/// How long a repository's sync database (`<repo>.db`, `<repo>.files`) is fresh before it is
/// revalidated: a burst of `pacman -Sy`s asks upstream once, and an update shows two minutes late
/// at most.
pub const DEFAULT_DATABASE_TTL: Duration = Duration::from_mins(2);

/// How long an upstream 404 or 410 is remembered: the protocol trait's default. Most repositories
/// publish no database signature, and pacman asks for one on every refresh.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// What a repository serves when it names no `paths`: every sync database, package and their
/// signatures below the tree, at any depth (a mirror's tree holds every repository and
/// architecture). These are all pacman asks for.
pub const DEFAULT_PATHS: [&str; 5] = [
    "/**/*.db",
    "/**/*.db.sig",
    "/**/*.files",
    "/**/*.files.sig",
    "/**/*.pkg.tar*",
];

/// An `arch` cache's settings, every default filled in. This is what `check-config` prints, and
/// reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Raw")]
pub struct ArchConfig {
    /// How long sync databases (and anything else the allowlist admits but packages and
    /// signatures) are fresh (default `2m`); a repository's own `database_ttl` overrides it.
    pub database_ttl: HumanDuration,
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
    #[serde(default = "default_database_ttl")]
    database_ttl: HumanDuration,
    #[serde(default = "default_negative_ttl")]
    negative_ttl: HumanDuration,
    #[serde(default, rename = "repository")]
    repositories: Vec<Repository>,
}

impl TryFrom<Raw> for ArchConfig {
    type Error = String;

    fn try_from(raw: Raw) -> Result<Self, String> {
        cachedaddy_mirror::check("an arch cache", &raw.repositories)?;
        Ok(Self {
            database_ttl: raw.database_ttl,
            negative_ttl: raw.negative_ttl,
            repositories: raw.repositories,
        })
    }
}

/// One upstream tree of pacman repositories, served under its own path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    /// Where it is served below the cache: `/archlinux`, or `/` for a cache that is one tree.
    pub path: RepoPath,
    /// The tree's root upstream (a mirror's root, above `<repo>/os/<arch>`, or any directory
    /// holding a `<repo>.db`), or a list of mirrors of it tried in order on a connect error, a
    /// timeout or a 5xx.
    pub upstream: Upstreams,
    /// The paths below the tree it serves; anything else is 404 without asking upstream
    /// (default `["/**/*.db", "/**/*.db.sig", "/**/*.files", "/**/*.files.sig",
    /// "/**/*.pkg.tar*"]`).
    #[serde(default = "default_paths")]
    pub paths: Vec<Pattern>,
    /// This tree's `database_ttl`, if not the cache's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_ttl: Option<HumanDuration>,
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

const fn default_database_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_DATABASE_TTL)
}

const fn default_negative_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_NEGATIVE_TTL)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::ArchConfig;

    fn parse(text: &str) -> Result<ArchConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    const ONE: &str = r#"
        [[repository]]
        path = "/archlinux"
        upstream = "https://geo.mirror.pkgbuild.com/"
    "#;

    #[test]
    fn one_repository_with_every_default() {
        let config = parse(ONE).unwrap();
        assert_eq!(config.database_ttl, HumanDuration(Duration::from_mins(2)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let repository = &config.repositories[0];
        assert_eq!(repository.path.as_str(), "/archlinux");
        assert_eq!(
            repository.upstream.0[0].as_str(),
            "https://geo.mirror.pkgbuild.com"
        );
        let paths: Vec<String> = repository.paths.iter().map(ToString::to_string).collect();
        assert_eq!(
            paths,
            [
                "/**/*.db",
                "/**/*.db.sig",
                "/**/*.files",
                "/**/*.files.sig",
                "/**/*.pkg.tar*"
            ]
        );
        assert_eq!(repository.database_ttl, None);
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            r#"
            database_ttl = "5m"
            negative_ttl = "30s"

            [[repository]]
            path = "/archlinux/"
            upstream = ["https://geo.mirror.pkgbuild.com", "https://mirror.example.org/archlinux"]
            paths = ["/core/**", "/extra/**"]
            database_ttl = "1m"

            [[repository]]
            path = "/"
            upstream = "https://packages.example.org/pacman"
            "#,
        )
        .unwrap();
        assert_eq!(config.database_ttl, HumanDuration(Duration::from_mins(5)));
        assert_eq!(config.repositories[0].upstream.0.len(), 2);
        assert_eq!(
            config.repositories[0].database_ttl,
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
            "database_ttl = '2m'",
            &format!("{ONE}\n[[repository]]\npath = '/archlinux'\nupstream = 'http://x.test'"),
            "[[repository]]\npath = 'archlinux'\nupstream = 'http://x.test'",
            "[[repository]]\npath = '/u'\nupstream = 'ftp://x.test/u'",
            "[[repository]]\npath = '/u'\nupstream = []",
            "[[repository]]\npath = '/u'",
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test'\npaths = ['core']",
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test'\nindex_ttl = '1m'",
            &format!("{ONE}\nttl = '1m'"),
            &format!("ttl = '1m'\n{ONE}"),
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
