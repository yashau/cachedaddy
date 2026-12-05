//! The settings of a `cran` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use cachedaddy_mirror::{Mirrored, RepoPath, Upstreams};
use serde::{Deserialize, Serialize};

/// How long an index (`PACKAGES`, `PACKAGES.gz`, `PACKAGES.rds`, `Meta/*.rds`) is fresh before it
/// is revalidated: a burst of `install.packages` asks upstream once, and a release shows five
/// minutes late at most.
pub const DEFAULT_INDEX_TTL: Duration = Duration::from_mins(5);

/// How long a binary package (`.zip`, `.tgz`) is fresh before it is revalidated: a repository
/// may rebuild a binary under the same name and version (for a new toolchain), so a rebuild
/// reaches clients a day late at most, and a revalidation is one conditional request.
pub const DEFAULT_BINARY_TTL: Duration = Duration::from_hours(24);

/// How long an upstream 404 or 410 is remembered: the protocol trait's default.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// A `cran` cache's settings, every default filled in. This is what `check-config` prints, and
/// reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Raw")]
pub struct CranConfig {
    /// How long indexes are fresh (default `5m`); a repository's own `index_ttl` overrides it.
    pub index_ttl: HumanDuration,
    /// How long binary packages are fresh (default `1d`); a repository's own `binary_ttl`
    /// overrides it.
    pub binary_ttl: HumanDuration,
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
    #[serde(default = "default_index_ttl")]
    index_ttl: HumanDuration,
    #[serde(default = "default_binary_ttl")]
    binary_ttl: HumanDuration,
    #[serde(default = "default_negative_ttl")]
    negative_ttl: HumanDuration,
    #[serde(default, rename = "repository")]
    repositories: Vec<Repository>,
}

impl TryFrom<Raw> for CranConfig {
    type Error = String;

    fn try_from(raw: Raw) -> Result<Self, String> {
        cachedaddy_mirror::check("a cran cache", &raw.repositories)?;
        Ok(Self {
            index_ttl: raw.index_ttl,
            binary_ttl: raw.binary_ttl,
            negative_ttl: raw.negative_ttl,
            repositories: raw.repositories,
        })
    }
}

/// One upstream repository tree, served under its own path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    /// Where it is served below the cache: `/cran`, or `/` for a cache that is one repository.
    pub path: RepoPath,
    /// The tree's root upstream (the directory holding `src/contrib`, or any directory above
    /// it), or a list of mirrors of it tried in order on a connect error, a timeout, a 5xx or a
    /// 404.
    pub upstream: Upstreams,
    /// This tree's `index_ttl`, if not the cache's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_ttl: Option<HumanDuration>,
    /// This tree's `binary_ttl`, if not the cache's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_ttl: Option<HumanDuration>,
    /// How long a source package is fresh, for a repository that rebuilds a version under the
    /// same name; unset (the default) keeps source packages until evicted, as a repository that
    /// never publishes two files under one name and version (CRAN, Bioconductor) allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_ttl: Option<HumanDuration>,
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

const fn default_binary_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_BINARY_TTL)
}

const fn default_negative_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_NEGATIVE_TTL)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::CranConfig;

    fn parse(text: &str) -> Result<CranConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    const ONE: &str = r#"
        [[repository]]
        path = "/cran"
        upstream = "https://cloud.r-project.org/"
    "#;

    #[test]
    fn one_repository_with_every_default() {
        let config = parse(ONE).unwrap();
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(5)));
        assert_eq!(config.binary_ttl, HumanDuration(Duration::from_hours(24)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let repository = &config.repositories[0];
        assert_eq!(repository.path.as_str(), "/cran");
        assert_eq!(
            repository.upstream.0[0].as_str(),
            "https://cloud.r-project.org"
        );
        assert_eq!(repository.index_ttl, None);
        assert_eq!(repository.binary_ttl, None);
        assert_eq!(repository.package_ttl, None);
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            r#"
            index_ttl = "10m"
            binary_ttl = "6h"
            negative_ttl = "30s"

            [[repository]]
            path = "/cran/"
            upstream = ["https://cloud.r-project.org", "https://cran.example.org/cran"]
            index_ttl = "1m"
            binary_ttl = "1h"

            [[repository]]
            path = "/"
            upstream = "https://r.example.org"
            package_ttl = "15m"
            "#,
        )
        .unwrap();
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.binary_ttl, HumanDuration(Duration::from_hours(6)));
        assert_eq!(config.repositories[0].upstream.0.len(), 2);
        assert_eq!(config.repositories[1].path.as_str(), "");
        assert_eq!(
            config.repositories[1].package_ttl,
            Some(HumanDuration(Duration::from_mins(15)))
        );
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
            &format!("{ONE}\n[[repository]]\npath = '/cran'\nupstream = 'http://x.test'"),
            "[[repository]]\npath = 'cran'\nupstream = 'http://x.test'",
            "[[repository]]\npath = '/u'\nupstream = 'ftp://x.test/u'",
            "[[repository]]\npath = '/u'\nupstream = []",
            "[[repository]]\npath = '/u'",
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test'\npaths = ['/src/**']",
            // A repository's setting alone, never the cache's.
            &format!("package_ttl = '1m'\n{ONE}"),
            &format!("{ONE}\nttl = '1m'"),
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
