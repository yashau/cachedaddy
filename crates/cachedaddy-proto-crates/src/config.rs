//! The settings of a `crates` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// crates.io's sparse index, the upstream when none is given.
pub const DEFAULT_INDEX: &str = "https://index.crates.io";

/// Where crates.io's files are: the `dl` of its `config.json`. Cargo appends
/// `/{crate}/{version}/download` to a template without markers.
pub const DEFAULT_DOWNLOAD: &str = "https://static.crates.io/crates";

/// crates.io's web API: the `api` of its `config.json`.
pub const DEFAULT_API: &str = "https://crates.io";

/// How long `config.json` and an index file are fresh: R7's minute. Cargo revalidates every
/// index file it reads on every resolution, with the `ETag` it has (the cache answers 304), so
/// the TTL only bounds how long a newly published version takes to show through the cache.
pub const DEFAULT_INDEX_TTL: Duration = Duration::from_mins(1);

/// How long an upstream 404 or 410 is remembered: the protocol trait's default.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// A base URL: `http` or `https`, a host, an optional path; no query, fragment or credentials
/// (those go in the cache's `fetch.headers`). Kept without a trailing `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base(String);

impl Base {
    /// Checks and normalises a base URL; `what` names the key in messages.
    ///
    /// # Errors
    ///
    /// A message saying what is wrong with it.
    pub fn new(what: &str, text: &str) -> Result<Self, String> {
        check_url(what, text, false)?;
        Ok(Self(text.trim_end_matches('/').to_owned()))
    }

    /// The base URL, without a trailing `/`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Checks a URL; `query` allows one (a download template may put its markers there).
fn check_url(what: &str, text: &str, query: bool) -> Result<(), String> {
    let fail = |why: &str| Err(format!("{what} {text:?}: {why}"));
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
    if text.contains('#') {
        return fail("must not have a fragment");
    }
    if uri.query().is_some() && !query {
        return fail("must not have a query");
    }
    Ok(())
}

/// The markers cargo replaces in a `dl` template (cargo-util's `crate_url`).
pub const MARKERS: [&str; 5] = [
    "{crate}",
    "{version}",
    "{prefix}",
    "{lowerprefix}",
    "{sha256-checksum}",
];

/// The upstream's download template, written as the `dl` of its `config.json`: a URL that may
/// hold cargo's markers; without any, cargo appends `/{crate}/{version}/download`, and so does
/// the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download(String);

impl Download {
    /// Checks a template.
    ///
    /// # Errors
    ///
    /// A message saying what is wrong with it: not an `http`/`https` URL once its markers are
    /// filled, or a `{...}` that is no marker of cargo's.
    pub fn new(text: &str) -> Result<Self, String> {
        let bare = MARKERS
            .iter()
            .fold(text.to_owned(), |text, marker| text.replace(marker, ""));
        if bare.contains(['{', '}']) {
            return Err(format!(
                "download {text:?}: only cargo's markers ({}) may be in braces",
                MARKERS.join(", ")
            ));
        }
        let filled = MARKERS
            .iter()
            .fold(text.to_owned(), |text, marker| text.replace(marker, "x"));
        check_url("download", &filled, true)?;
        let template = if MARKERS.iter().any(|marker| text.contains(marker)) {
            text.to_owned()
        } else {
            text.trim_end_matches('/').to_owned()
        };
        Ok(Self(template))
    }

    /// The template as configured (a trailing `/` dropped when it has no marker).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the template needs the crate's SHA-256.
    #[must_use]
    pub fn needs_checksum(&self) -> bool {
        self.0.contains("{sha256-checksum}")
    }

    /// The URL of one crate file, as cargo builds it (cargo-util's `crate_url`): `checksum` is
    /// the SHA-256 in lowercase hex, or empty when the request named none.
    #[must_use]
    pub fn url(&self, name: &str, version: &str, checksum: &str) -> String {
        if !MARKERS.iter().any(|marker| self.0.contains(marker)) {
            return format!("{}/{name}/{version}/download", self.0);
        }
        let prefix = crate::path::prefix(name);
        self.0
            .replace("{crate}", name)
            .replace("{version}", version)
            .replace("{prefix}", &prefix)
            .replace("{lowerprefix}", &prefix.to_ascii_lowercase())
            .replace("{sha256-checksum}", checksum)
    }
}

/// What the registry's web API does through the cache: `cargo search` (`GET /api/v1/crates`),
/// the only call that needs no token. Its answer depends on the moment, so it is never cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Online {
    /// Forwarded to the registry's API and streamed back; the cache's `config.json` names the
    /// cache as the `api`.
    #[default]
    PassThrough,
    /// Answered 404 without asking upstream, and the cache's `config.json` names no `api`, so
    /// cargo says the registry does not support API commands.
    Refuse,
}

/// A `crates` cache's settings, every default filled in. This is what `check-config` prints,
/// and reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Given")]
pub struct CratesConfig {
    /// The sparse index (default `https://index.crates.io`), with or without cargo's `sparse+`.
    pub index: Base,
    /// The upstream's download template, its `config.json`'s `dl` (default, for crates.io's
    /// index only, `https://static.crates.io/crates`; required for any other).
    pub download: Download,
    /// The upstream's web API, its `config.json`'s `api` (default, for crates.io's index only,
    /// `https://crates.io`; none for any other unless given).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api: Option<Base>,
    /// How long `config.json` and each index file are fresh before they are revalidated
    /// (default `1m`).
    pub index_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
    /// What `cargo search` does (default `pass-through`).
    pub online: Online,
    /// Whether the cache's `config.json` says `auth-required` (default `false`): set it when the
    /// cache admits only authenticated clients, so cargo sends its token on every request.
    pub auth_required: bool,
}

/// The settings as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Given {
    index: Option<String>,
    download: Option<String>,
    api: Option<String>,
    #[serde(default = "default_index_ttl")]
    index_ttl: HumanDuration,
    #[serde(default = "default_negative_ttl")]
    negative_ttl: HumanDuration,
    #[serde(default)]
    online: Online,
    #[serde(default)]
    auth_required: bool,
}

impl TryFrom<Given> for CratesConfig {
    type Error = String;

    fn try_from(given: Given) -> Result<Self, String> {
        let index = match &given.index {
            Some(text) => Base::new("index", text.strip_prefix("sparse+").unwrap_or(text))?,
            None => Base::new("index", DEFAULT_INDEX)?,
        };
        let public = index.as_str() == DEFAULT_INDEX;
        let download = match (&given.download, public) {
            (Some(text), _) => Download::new(text)?,
            (None, true) => Download::new(DEFAULT_DOWNLOAD)?,
            (None, false) => {
                return Err(format!(
                    "download is required for an index other than {DEFAULT_INDEX}: the `dl` of \
                     {}/config.json",
                    index.as_str()
                ));
            }
        };
        let api = match (&given.api, public) {
            (Some(text), _) => Some(Base::new("api", text)?),
            (None, true) => Some(Base::new("api", DEFAULT_API)?),
            (None, false) => None,
        };
        Ok(Self {
            index,
            download,
            api,
            index_ttl: given.index_ttl,
            negative_ttl: given.negative_ttl,
            online: given.online,
            auth_required: given.auth_required,
        })
    }
}

impl Default for CratesConfig {
    fn default() -> Self {
        Self::try_from(Given {
            index: None,
            download: None,
            api: None,
            index_ttl: default_index_ttl(),
            negative_ttl: default_negative_ttl(),
            online: Online::default(),
            auth_required: false,
        })
        .expect("the defaults are valid")
    }
}

const fn default_index_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_INDEX_TTL)
}

const fn default_negative_ttl() -> HumanDuration {
    HumanDuration(DEFAULT_NEGATIVE_TTL)
}

impl Serialize for Base {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Base {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new("url", &text).map_err(de::Error::custom)
    }
}

impl Serialize for Download {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Download {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::{CratesConfig, Download, Online};

    fn parse(text: &str) -> Result<CratesConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn an_empty_section_is_crates_io_with_every_default() {
        let config = parse("").unwrap();
        assert_eq!(config, CratesConfig::default());
        assert_eq!(config.index.as_str(), "https://index.crates.io");
        assert_eq!(config.download.as_str(), "https://static.crates.io/crates");
        assert_eq!(config.api.unwrap().as_str(), "https://crates.io");
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.online, Online::PassThrough);
        assert!(!config.auth_required);
        // `sparse+` and a trailing `/`, as cargo writes the index, are the same index.
        assert_eq!(
            parse("index = 'sparse+https://index.crates.io/'").unwrap(),
            CratesConfig::default()
        );
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            r#"
            index = "sparse+https://cargo.example.org/api/v1/index/"
            download = "https://cargo.example.org/dl/{lowerprefix}/{crate}/{version}/{sha256-checksum}"
            api = "https://cargo.example.org/"
            index_ttl = "5m"
            negative_ttl = "30s"
            online = "refuse"
            auth_required = true
            "#,
        )
        .unwrap();
        assert_eq!(
            config.index.as_str(),
            "https://cargo.example.org/api/v1/index"
        );
        assert!(config.download.needs_checksum());
        assert_eq!(
            config.api.as_ref().unwrap().as_str(),
            "https://cargo.example.org"
        );
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(5)));
        assert_eq!(config.online, Online::Refuse);
        assert!(config.auth_required);
        let printed = toml::to_string(&config).unwrap();
        assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        let printed = toml::to_string(&CratesConfig::default()).unwrap();
        assert_eq!(
            parse(&printed).unwrap(),
            CratesConfig::default(),
            "{printed}"
        );
    }

    #[test]
    fn another_index_needs_its_download_template_and_has_no_api_unless_given() {
        let error = parse("index = 'https://cargo.example.org/index'").unwrap_err();
        assert!(error.contains("download is required"), "{error}");
        let config = parse(
            "index = 'https://cargo.example.org/index'\ndownload = 'https://cargo.example.org/dl'",
        )
        .unwrap();
        assert_eq!(config.api, None);
        let printed = toml::to_string(&config).unwrap();
        assert!(!printed.contains("api"), "{printed}");
        assert_eq!(parse(&printed).unwrap(), config);
    }

    #[test]
    fn bad_urls_templates_unknown_keys_and_values_are_refused() {
        for text in [
            "index = 'index.crates.io'",
            "index = 'ftp://index.crates.io'",
            "index = 'https://user:pw@index.crates.io'",
            "index = 'https://index.crates.io/?a=1'",
            "index = 'git+https://github.com/rust-lang/crates.io-index'",
            "download = 'static.crates.io/crates'",
            "download = 'https://static.crates.io/{name}/{version}'",
            "download = 'https://static.crates.io/{crate'",
            "download = 'https://static.crates.io/crate}'",
            "download = 'https://static.crates.io/{crate}}'",
            "download = 'https://static.crates.io/{crate}#x'",
            "api = 'https://crates.io/?q=1'",
            "index_ttl = '60'",
            "online = 'sometimes'",
            "auth_required = 'yes'",
            "ttl = '1m'",
            "token = 'x'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }

    #[test]
    fn a_download_url_is_built_as_cargo_builds_it() {
        let plain = Download::new("https://static.crates.io/crates/").unwrap();
        assert_eq!(
            plain.url("Inflector", "0.11.4", ""),
            "https://static.crates.io/crates/Inflector/0.11.4/download"
        );
        let marked = Download::new(
            "https://dl.example.org/{prefix}/{lowerprefix}/{crate}-{version}.crate?{sha256-checksum}",
        );
        // A template may put markers in a query; only the base URLs refuse one.
        assert_eq!(
            marked.unwrap().url("serde", "1.0.0", "ab12"),
            "https://dl.example.org/se/rd/se/rd/serde-1.0.0.crate?ab12"
        );
        let marked = Download::new(
            "https://dl.example.org/{prefix}/{lowerprefix}/{crate}-{version}/{sha256-checksum}",
        )
        .unwrap();
        assert_eq!(
            marked.url("AbCd", "1.0.0", "ab12"),
            "https://dl.example.org/Ab/Cd/ab/cd/AbCd-1.0.0/ab12"
        );
        assert_eq!(
            marked.url("Abc", "1.0.0+x", ""),
            "https://dl.example.org/3/A/3/a/Abc-1.0.0+x/"
        );
    }
}
