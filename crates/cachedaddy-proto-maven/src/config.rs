//! The settings of a `maven` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Maven Central, the upstream when none is given.
pub const DEFAULT_UPSTREAM: &str = "https://repo.maven.apache.org/maven2";

/// How long `maven-metadata.xml` (and the repository's other indexes) is fresh: Central
/// regenerates an artifact's metadata within minutes of a release, and a build that asks for a
/// version range or a plugin prefix should not wait on upstream for every one.
pub const DEFAULT_METADATA_TTL: Duration = Duration::from_mins(10);

/// How long a SNAPSHOT version's files are fresh before they are revalidated.
pub const DEFAULT_SNAPSHOT_TTL: Duration = Duration::from_mins(10);

/// How long an upstream 404 or 410 is remembered: build tools ask every repository they know for
/// each artefact until one has it, so a 404 is the commonest answer a second repository gives.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(2);

/// A repository's base URL: `http` or `https`, a host, an optional path (`/maven2`, `/m2`); no
/// query, fragment or credentials (those go in the cache's `fetch.headers`). Kept without a
/// trailing `/`.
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

/// One repository's base URLs, tried in order on a connect error, a timeout or a 5xx: mirrors of
/// the same repository (`repo1.maven.org` and `repo.maven.apache.org` are one), never different
/// repositories, which a client names as caches of their own (R17).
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
        enum OneOrMany {
            One(String),
            Many(Vec<String>),
        }
        let texts = match OneOrMany::deserialize(deserializer)
            .map_err(|_| de::Error::custom("upstream must be a URL or a list of URLs"))?
        {
            OneOrMany::One(text) => vec![text],
            OneOrMany::Many(texts) => texts,
        };
        if texts.is_empty() {
            return Err(de::Error::custom("upstream must name at least one URL"));
        }
        texts
            .iter()
            .map(|text| Upstream::new(text))
            .collect::<Result<Vec<_>, _>>()
            .map(Self)
            .map_err(de::Error::custom)
    }
}

/// Which versions the cache serves, as Nexus's version policy: a request for any other is 404
/// without asking upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Versions {
    /// Releases and SNAPSHOTs.
    #[default]
    Mixed,
    /// Releases only: SNAPSHOT files and their version-level metadata are 404. Maven Central
    /// publishes no SNAPSHOTs, and a `mirrorOf = "*"` mirror is asked for every repository's.
    Release,
    /// SNAPSHOTs only: release files are 404.
    Snapshot,
}

/// Which paths the cache serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Layout {
    /// Only the Maven 2 layout: artefacts named `<artifactId>-<version>...` in their version's
    /// directory, `maven-metadata.xml` at any level, `archetype-catalog.xml` and
    /// `.meta/prefixes.txt` at the root; anything else 404 without asking upstream.
    #[default]
    Strict,
    /// Any path: one outside the layout (a directory listing, a vendor's own file) is mutable,
    /// fresh for `metadata_ttl`.
    Permissive,
}

/// A `maven` cache's settings, every default filled in. This is what `check-config` prints, and
/// reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MavenConfig {
    /// The repository (default Maven Central, `https://repo.maven.apache.org/maven2`), or a list
    /// of its mirrors tried in order.
    #[serde(default = "default_upstream")]
    pub upstream: Upstreams,
    /// How long `maven-metadata.xml` at any level, its checksums, `archetype-catalog.xml` and
    /// `.meta/prefixes.txt` are fresh before they are revalidated (default `10m`).
    #[serde(default = "default_metadata_ttl")]
    pub metadata_ttl: HumanDuration,
    /// How long a SNAPSHOT version's files are fresh (default `10m`).
    #[serde(default = "default_snapshot_ttl")]
    pub snapshot_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `2m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    #[serde(default = "default_negative_ttl")]
    pub negative_ttl: HumanDuration,
    /// Which versions are served (default `mixed`).
    #[serde(default)]
    pub versions: Versions,
    /// Which paths are served (default `strict`).
    #[serde(default)]
    pub layout: Layout,
    /// Whether the repository publishes a `.sha256` file beside its artefacts (Google's Maven
    /// repository does; Maven Central does not), so each artefact miss first fetches it and the
    /// artefact is verified against it (default `false`).
    #[serde(default)]
    pub sha256_files: bool,
}

fn default_upstream() -> Upstreams {
    Upstreams(vec![
        Upstream::new(DEFAULT_UPSTREAM).expect("the default upstream is valid"),
    ])
}

const fn default_metadata_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_METADATA_TTL)
}

const fn default_snapshot_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_SNAPSHOT_TTL)
}

const fn default_negative_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_NEGATIVE_TTL)
}

impl Default for MavenConfig {
    fn default() -> Self {
        Self {
            upstream: default_upstream(),
            metadata_ttl: default_metadata_ttl(),
            snapshot_ttl: default_snapshot_ttl(),
            negative_ttl: default_negative_ttl(),
            versions: Versions::default(),
            layout: Layout::default(),
            sha256_files: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::{Layout, MavenConfig, Versions};

    fn parse(text: &str) -> Result<MavenConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn an_empty_section_is_maven_central_with_every_default() {
        let config = parse("").unwrap();
        assert_eq!(config, MavenConfig::default());
        assert_eq!(config.upstream.0.len(), 1);
        assert_eq!(
            config.upstream.0[0].as_str(),
            "https://repo.maven.apache.org/maven2"
        );
        assert_eq!(config.metadata_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.snapshot_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(2)));
        assert_eq!(config.versions, Versions::Mixed);
        assert_eq!(config.layout, Layout::Strict);
        assert!(!config.sha256_files);
        let printed = toml::to_string(&config).unwrap();
        assert!(
            printed.contains("upstream = \"https://repo.maven.apache.org/maven2\""),
            "{printed}"
        );
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        for text in [
            r#"
            upstream = "https://maven.google.com/"
            metadata_ttl = "5m"
            snapshot_ttl = "1m"
            negative_ttl = "30s"
            versions = "release"
            layout = "permissive"
            sha256_files = true
            "#,
            r#"
            upstream = ["https://repo.maven.apache.org/maven2", "https://repo1.maven.org/maven2/"]
            versions = "snapshot"
            "#,
        ] {
            let config = parse(text).unwrap();
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
        let config = parse("upstream = 'https://maven.google.com/'\nsha256_files = true").unwrap();
        assert_eq!(config.upstream.0[0].as_str(), "https://maven.google.com");
        assert!(config.sha256_files);
        let mirrors =
            parse("upstream = ['https://a.example/m2', 'https://b.example/m2/']").unwrap();
        assert_eq!(mirrors.upstream.0[1].as_str(), "https://b.example/m2");
    }

    #[test]
    fn bad_upstreams_unknown_keys_and_values_are_refused() {
        for text in [
            "upstream = 'repo.maven.apache.org'",
            "upstream = 'ftp://repo.maven.apache.org/maven2'",
            "upstream = 'https://user:pw@repo.example.org/'",
            "upstream = 'https://repo.example.org/?a=1'",
            "upstream = 'https://repo.example.org/#x'",
            "upstream = []",
            "upstream = 1",
            "metadata_ttl = '10'",
            "versions = 'all'",
            "layout = 'loose'",
            "sha256_files = 'yes'",
            "ttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
