//! The settings of a `tuf` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Sigstore's public-good TUF repository, the default of every Sigstore client (cosign,
/// sigstore-go, sigstore-python, sigstore-js).
pub const DEFAULT_UPSTREAM: &str = "https://tuf-repo-cdn.sigstore.dev";

/// Where a repository's target files are, below its metadata: every Sigstore client names the
/// targets `<mirror>/targets`.
pub const TARGETS_DIR: &str = "targets";

/// How long `timestamp.json`, and metadata and target files fetched by an unversioned name, are
/// fresh before they are revalidated.
pub const DEFAULT_METADATA_TTL: Duration = Duration::from_mins(1);

/// How long an upstream 404 or 410 is remembered: every refresh probes for the next root
/// (`<N+1>.root.json`), which is 404 until the root is rotated.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// A base URL: `http` or `https`, a host, an optional path; no query, fragment or credentials
/// (those go in the cache's `fetch.headers`). Kept without a trailing `/`.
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

/// Base URLs of one repository, tried in order on a connect error, a timeout or a 5xx: mirrors
/// of the same content, never a fallback for what the first lacks (a 404 from the first is the
/// answer, R17).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstreams(pub Vec<Upstream>);

impl Upstreams {
    fn one(url: &str) -> Self {
        Self(vec![
            Upstream::new(url).expect("a built-in upstream is valid"),
        ])
    }

    /// Each base URL with `dir` below it.
    fn below(&self, dir: &str) -> Self {
        Self(
            self.0
                .iter()
                .map(|base| Upstream(format!("{}/{dir}", base.as_str())))
                .collect(),
        )
    }
}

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
        enum OneOrMany {
            One(String),
            Many(Vec<String>),
        }
        let texts = match OneOrMany::deserialize(deserializer)
            .map_err(|_| de::Error::custom("an upstream must be a URL or a list of URLs"))?
        {
            OneOrMany::One(text) => vec![text],
            OneOrMany::Many(texts) => texts,
        };
        if texts.is_empty() {
            return Err(de::Error::custom("an upstream must name at least one URL"));
        }
        texts
            .iter()
            .map(|text| Upstream::new(text))
            .collect::<Result<Vec<_>, _>>()
            .map(Self)
            .map_err(de::Error::custom)
    }
}

/// A `tuf` cache's settings, every default filled in. This is what `check-config` prints, and
/// reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Raw")]
pub struct TufConfig {
    /// The repository's metadata (`timestamp.json`, `<N>.root.json`...), as a base URL or a list
    /// of its mirrors tried in order (default `https://tuf-repo-cdn.sigstore.dev`).
    pub upstream: Upstreams,
    /// The repository's target files, served below the cache's `/targets/` (default: each
    /// `upstream` with `/targets` after it, where Sigstore's repositories keep them).
    pub targets: Upstreams,
    /// How long `timestamp.json` is fresh before it is revalidated, and with it metadata and
    /// target files asked for by an unversioned name (default `1m`).
    pub metadata_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it. It bounds how late a new root is seen.
    pub negative_ttl: HumanDuration,
    /// Whether a target file named `<hex>.<name>` (a consistent snapshot's) must hash to the
    /// digest its name gives, as SHA-256 for 64 digits and SHA-512 for 128 (default `true`).
    /// Set `false` for a repository whose target names carry another algorithm's digest of
    /// those lengths (`blake2b-256`, `blake2b`).
    pub verify_target_hashes: bool,
}

/// What a configuration names, before the defaults that depend on other keys are filled in.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default = "default_upstream")]
    upstream: Upstreams,
    #[serde(default)]
    targets: Option<Upstreams>,
    #[serde(default = "default_metadata_ttl")]
    metadata_ttl: HumanDuration,
    #[serde(default = "default_negative_ttl")]
    negative_ttl: HumanDuration,
    #[serde(default = "default_verify_target_hashes")]
    verify_target_hashes: bool,
}

impl TryFrom<Raw> for TufConfig {
    type Error = String;

    fn try_from(raw: Raw) -> Result<Self, String> {
        let targets = raw
            .targets
            .unwrap_or_else(|| raw.upstream.below(TARGETS_DIR));
        Ok(Self {
            upstream: raw.upstream,
            targets,
            metadata_ttl: raw.metadata_ttl,
            negative_ttl: raw.negative_ttl,
            verify_target_hashes: raw.verify_target_hashes,
        })
    }
}

fn default_upstream() -> Upstreams {
    Upstreams::one(DEFAULT_UPSTREAM)
}

const fn default_metadata_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_METADATA_TTL)
}

const fn default_negative_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_NEGATIVE_TTL)
}

const fn default_verify_target_hashes() -> bool {
    true
}

impl Default for TufConfig {
    fn default() -> Self {
        let upstream = default_upstream();
        Self {
            targets: upstream.below(TARGETS_DIR),
            upstream,
            metadata_ttl: default_metadata_ttl(),
            negative_ttl: default_negative_ttl(),
            verify_target_hashes: default_verify_target_hashes(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::TufConfig;

    fn parse(text: &str) -> Result<TufConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn an_empty_section_is_sigstores_public_good_repository() {
        let config = parse("").unwrap();
        assert_eq!(config, TufConfig::default());
        assert_eq!(
            config.upstream.0[0].as_str(),
            "https://tuf-repo-cdn.sigstore.dev"
        );
        assert_eq!(
            config.targets.0[0].as_str(),
            "https://tuf-repo-cdn.sigstore.dev/targets"
        );
        assert_eq!(config.metadata_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        assert!(config.verify_target_hashes);
        let printed = toml::to_string(&config).unwrap();
        assert!(
            printed.contains("targets = \"https://tuf-repo-cdn.sigstore.dev/targets\""),
            "{printed}"
        );
    }

    #[test]
    fn the_targets_follow_the_upstream_unless_named() {
        let config = parse("upstream = ['https://a.example/tuf/', 'https://b.example']").unwrap();
        let targets: Vec<&str> = config
            .targets
            .0
            .iter()
            .map(super::Upstream::as_str)
            .collect();
        assert_eq!(
            targets,
            ["https://a.example/tuf/targets", "https://b.example/targets"]
        );
        let config = parse(
            "upstream = 'https://repo.example/metadata'\ntargets = 'https://cdn.example/files/'",
        )
        .unwrap();
        assert_eq!(config.targets.0[0].as_str(), "https://cdn.example/files");
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        for text in [
            r"
            upstream = ['https://tuf.example/', 'https://mirror.example/tuf']
            targets = 'https://files.example/targets'
            metadata_ttl = '30s'
            negative_ttl = '0ms'
            verify_target_hashes = false
            ",
            "upstream = 'http://tuf.example:8080'",
        ] {
            let config = parse(text).unwrap();
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_upstreams_unknown_keys_and_bad_values_are_refused() {
        for text in [
            "upstream = 'tuf-repo-cdn.sigstore.dev'",
            "upstream = 'ftp://tuf.example'",
            "upstream = 'https://user:pw@tuf.example/'",
            "upstream = 'https://tuf.example/?a=1'",
            "upstream = []",
            "targets = 'https://tuf.example/#t'",
            "targets = []",
            "metadata_ttl = '1'",
            "verify_target_hashes = 'yes'",
            "ttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
