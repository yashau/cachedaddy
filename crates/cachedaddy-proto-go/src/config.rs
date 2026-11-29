//! The settings of a `go` cache.

use std::collections::BTreeMap;
use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The Go module mirror run by Google, the go command's default `GOPROXY`.
pub const DEFAULT_UPSTREAM: &str = "https://proxy.golang.org";

/// The go command's default checksum database, `GOSUMDB=sum.golang.org`.
pub const DEFAULT_SUMDB: &str = "sum.golang.org";

/// Where that database is served. `proxy.golang.org` does not proxy it (its
/// `/sumdb/sum.golang.org/supported` is 404), so the database itself is asked.
pub const DEFAULT_SUMDB_UPSTREAM: &str = "https://sum.golang.org";

/// How long a version list, `@latest`, a query's `.info` and a checksum database's `latest`
/// are fresh.
pub const DEFAULT_METADATA_TTL: Duration = Duration::from_mins(10);

/// How long an upstream 404 or 410 is remembered: `go get` asks for every prefix of a package's
/// import path to find its module, and most of those answers are 404.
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

/// Base URLs of one server, tried in order on a connect error, a timeout or a 5xx: mirrors of
/// the same content, never a fallback for what the first lacks (a 404 from the first is the
/// answer, R17).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstreams(pub Vec<Upstream>);

impl Upstreams {
    fn one(url: &str) -> Self {
        Self(vec![
            Upstream::new(url).expect("a built-in upstream is valid"),
        ])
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

/// The checksum databases proxied, by name (`GOSUMDB`'s name, `host[/path]`), each with the
/// URL it is served at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SumDbs(pub BTreeMap<String, Upstreams>);

impl<'de> Deserialize<'de> for SumDbs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let all = BTreeMap::<String, Upstreams>::deserialize(deserializer)?;
        for name in all.keys() {
            if !sumdb_name_ok(name) {
                return Err(de::Error::custom(format!(
                    "sumdb {name:?}: a checksum database's name is host[/path], as GOSUMDB names it"
                )));
            }
        }
        Ok(Self(all))
    }
}

/// A database name as the go command takes one (`modfetch.dbDial`): `host[/path]`, no scheme,
/// no trailing `/`: a host (letters, digits, `-` and `.`, an optional `:port`), then path
/// segments of letters, digits and `-._~`, none empty, `.` or `..`.
fn sumdb_name_ok(name: &str) -> bool {
    let (host, path) = match name.split_once('/') {
        Some((host, path)) => (host, Some(path)),
        None => (name, None),
    };
    let (host, port) = host.split_once(':').unwrap_or((host, "0"));
    let segment = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    };
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && path.is_none_or(|path| path.split('/').all(segment))
}

/// A `go` cache's settings, every default filled in. This is what `check-config` prints, and
/// reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoConfig {
    /// The module proxy (default `https://proxy.golang.org`), or a list of its mirrors tried in
    /// order.
    #[serde(default = "default_upstream")]
    pub upstream: Upstreams,
    /// How long `@v/list`, `@latest`, a query's `.info` (a branch, a commit, a version prefix)
    /// and a checksum database's `latest` are fresh (default `10m`).
    #[serde(default = "default_metadata_ttl")]
    pub metadata_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    #[serde(default = "default_negative_ttl")]
    pub negative_ttl: HumanDuration,
    /// Whether an answer's `ETag`, when it is a strong one of 64 hex digits, is the SHA-256 of
    /// its body, which the body must then match (default `true`): proxy.golang.org and
    /// sum.golang.org answer so. Set `false` for an upstream whose 64-digit `ETag` is something
    /// else.
    #[serde(default = "default_etag_sha256")]
    pub etag_sha256: bool,
    /// The checksum databases proxied under `/sumdb/<name>/`, each name with its URL (default
    /// `sum.golang.org` at `https://sum.golang.org`). `{}` proxies none: `supported` is then
    /// 404, and the go command asks the database directly.
    #[serde(default = "default_sumdb")]
    pub sumdb: SumDbs,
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

const fn default_etag_sha256() -> bool {
    true
}

fn default_sumdb() -> SumDbs {
    SumDbs(BTreeMap::from([(
        DEFAULT_SUMDB.to_owned(),
        Upstreams::one(DEFAULT_SUMDB_UPSTREAM),
    )]))
}

impl Default for GoConfig {
    fn default() -> Self {
        Self {
            upstream: default_upstream(),
            metadata_ttl: default_metadata_ttl(),
            negative_ttl: default_negative_ttl(),
            etag_sha256: default_etag_sha256(),
            sumdb: default_sumdb(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::GoConfig;

    fn parse(text: &str) -> Result<GoConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn an_empty_section_is_the_go_module_mirror_and_sum_golang_org() {
        let config = parse("").unwrap();
        assert_eq!(config, GoConfig::default());
        assert_eq!(config.upstream.0[0].as_str(), "https://proxy.golang.org");
        assert_eq!(config.metadata_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        assert!(config.etag_sha256);
        assert_eq!(
            config.sumdb.0["sum.golang.org"].0[0].as_str(),
            "https://sum.golang.org"
        );
        let printed = toml::to_string(&config).unwrap();
        assert!(
            printed.contains("upstream = \"https://proxy.golang.org\""),
            "{printed}"
        );
        assert!(
            printed.contains("\"sum.golang.org\" = \"https://sum.golang.org\""),
            "{printed}"
        );
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        for text in [
            r#"
            upstream = ["https://goproxy.example/", "https://mirror.example/go"]
            metadata_ttl = "1m"
            negative_ttl = "30s"
            etag_sha256 = false
            [sumdb]
            "sum.golang.org" = "https://sum.golang.google.cn/"
            "sumdb.example.com/go" = ["https://a.example/sumdb", "https://b.example"]
            "#,
            "sumdb = {}",
        ] {
            let config = parse(text).unwrap();
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
        let config =
            parse("upstream = 'https://goproxy.example/'\nsumdb = { 'db.example:8443/x' = 'https://db.example:8443/x' }")
                .unwrap();
        assert_eq!(config.upstream.0[0].as_str(), "https://goproxy.example");
        assert!(config.sumdb.0.contains_key("db.example:8443/x"));
        assert!(parse("sumdb = {}").unwrap().sumdb.0.is_empty());
    }

    #[test]
    fn bad_upstreams_names_unknown_keys_and_values_are_refused() {
        for text in [
            "upstream = 'proxy.golang.org'",
            "upstream = 'ftp://proxy.golang.org'",
            "upstream = 'https://user:pw@proxy.example/'",
            "upstream = 'https://proxy.example/?a=1'",
            "upstream = []",
            "metadata_ttl = '10'",
            "etag_sha256 = 'yes'",
            "sumdb = { 'https://sum.golang.org' = 'https://sum.golang.org' }",
            "sumdb = { 'sum.golang.org/' = 'https://sum.golang.org' }",
            "sumdb = { 'sum.golang.org/../x' = 'https://sum.golang.org' }",
            "sumdb = { 'sum golang' = 'https://sum.golang.org' }",
            "sumdb = { '' = 'https://sum.golang.org' }",
            "sumdb = { 'sum.golang.org' = 'sum.golang.org' }",
            "ttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
