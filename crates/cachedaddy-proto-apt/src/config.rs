//! The settings of an `apt` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use cachedaddy_mirror::{Mirrored, Pattern, RepoPath, Upstreams};
use serde::{Deserialize, Serialize};

/// How long a suite's `InRelease` (and `Release`, `Release.gpg`, and its index files by name) is
/// fresh before it is revalidated. apt-cacher-ng holds index files 27 seconds
/// (`FreshIndexMaxAge`), approx 60 minutes (`$interval`); two minutes keeps a security update a
/// couple of minutes behind the archive while a burst of `apt-get update`s asks upstream once.
pub const DEFAULT_RELEASE_TTL: Duration = Duration::from_mins(2);

/// How long an upstream 404 or 410 is remembered: the protocol trait's default.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// What a repository serves when it names no `paths`: the archive layout.
pub const DEFAULT_PATHS: [&str; 2] = ["/dists/**", "/pool/**"];

/// How long a file served by `extra_files` (a signing key) is fresh before it is revalidated.
/// Keys are trust anchors that rotate, expire and get re-signed: a key held past a rotation fails
/// every client's `apt update` (`NO_PUBKEY`) until it is renewed, while asking again costs one
/// conditional request, usually a 304, an hour.
pub const DEFAULT_KEY_TTL: Duration = Duration::from_hours(1);

/// What a repository serves beside `dists/` and `pool/` when it names no `extra_files`: the
/// names repositories publish their signing keys under, at the repository's root only
/// (`ACCC4CF8.asc`, `archive.key`, `KEY.gpg`, `gpg`).
pub const DEFAULT_EXTRA_FILES: [&str; 4] = ["/*.asc", "/*.gpg", "/*.key", "/gpg"];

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
    /// How long a file served by a repository's `extra_files` is fresh (default `1h`).
    pub key_ttl: HumanDuration,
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
    #[serde(default = "default_key_ttl")]
    key_ttl: HumanDuration,
    #[serde(default, rename = "repository")]
    repositories: Vec<Repository>,
}

impl TryFrom<Raw> for AptConfig {
    type Error = String;

    fn try_from(raw: Raw) -> Result<Self, String> {
        cachedaddy_mirror::check("an apt cache", &raw.repositories)?;
        Ok(Self {
            release_ttl: raw.release_ttl,
            negative_ttl: raw.negative_ttl,
            key_ttl: raw.key_ttl,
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
    /// Files outside the archive layout it serves too, as patterns like `paths`: the signing
    /// keys a repository publishes beside `dists/` and `pool/` (default
    /// `["/*.asc", "/*.gpg", "/*.key", "/gpg"]`, at its root only; `[]` serves none). Mutable,
    /// fresh for the cache's `key_ttl`. A path the archive layout names (a release file, an
    /// index, a package) keeps its own class.
    #[serde(default = "default_extra_files")]
    pub extra_files: Vec<Pattern>,
    /// This repository's `release_ttl`, if not the cache's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_ttl: Option<HumanDuration>,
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

    /// Whether `rest` (the segments below the repository) is one of its `extra_files`.
    #[must_use]
    pub fn extra(&self, rest: &[String]) -> bool {
        self.extra_files.iter().any(|pattern| pattern.matches(rest))
    }
}

fn patterns(texts: &[&str]) -> Vec<Pattern> {
    texts
        .iter()
        .map(|text| Pattern::new(text).expect("the default patterns are valid"))
        .collect()
}

fn default_paths() -> Vec<Pattern> {
    patterns(&DEFAULT_PATHS)
}

fn default_extra_files() -> Vec<Pattern> {
    patterns(&DEFAULT_EXTRA_FILES)
}

const fn default_key_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_KEY_TTL)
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

    use super::AptConfig;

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
        assert_eq!(config.key_ttl, HumanDuration(Duration::from_hours(1)));
        let extra: Vec<String> = repository
            .extra_files
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(extra, ["/*.asc", "/*.gpg", "/*.key", "/gpg"]);
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            r#"
            release_ttl = "5m"
            negative_ttl = "30s"
            key_ttl = "1d"

            [[repository]]
            path = "/ubuntu/"
            upstream = ["http://archive.ubuntu.com/ubuntu", "https://mirror.example.org/ubuntu"]
            paths = ["/dists/noble*/**", "/pool/**"]
            release_ttl = "1m"
            extra_files = []

            [[repository]]
            path = "/"
            upstream = "https://download.docker.com/linux/ubuntu"
            extra_files = ["/gpg", "/keys/**"]
            "#,
        )
        .unwrap();
        assert_eq!(config.release_ttl, HumanDuration(Duration::from_mins(5)));
        assert_eq!(config.key_ttl, HumanDuration(Duration::from_hours(24)));
        assert_eq!(config.repositories[0].extra_files, []);
        assert_eq!(config.repositories[1].extra_files.len(), 2);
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
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test'\nextra_files = ['*.asc']",
            "[[repository]]\npath = '/u'\nupstream = 'http://x.test'\nextra_files = '/gpg'",
            &format!("{ONE}\nttl = '1m'"),
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
