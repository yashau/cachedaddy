//! The settings of an `http` cache, and their resolution: a preset expanded, defaults filled in.

use std::fmt;
use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::pattern::Pattern;
use crate::preset::Preset;

/// The TTL of a mutable path when nothing else says (design.md, *Protocol modules*).
pub const DEFAULT_TTL: Duration = Duration::from_mins(10);

/// How long an upstream 404 or 410 is remembered when nothing else says: the protocol trait's
/// default.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// How many leading path segments name a request's stats group when nothing else says.
pub const DEFAULT_GROUP: usize = 1;

/// One upstream base URL: `http` or `https`, a host, an optional path; no query, fragment or
/// credentials (those go in the cache's `fetch.headers`). Kept without a trailing `/`; a
/// request's normal path is appended to it.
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
        if uri.query().is_some() || text.contains('#') {
            return fail("must not have a query or fragment");
        }
        let base = text.trim_end_matches('/');
        Ok(Self(base.to_owned()))
    }

    /// The base URL, without a trailing `/`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Serialize for Upstream {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Upstream {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).map_err(de::Error::custom)
    }
}

/// `upstream`: one base URL, or a list tried in order (on a connect error, a timeout or a 5xx).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Upstreams(Vec<Upstream>);

impl<'de> Deserialize<'de> for Upstreams {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OneOrMany;

        impl<'de> Visitor<'de> for OneOrMany {
            type Value = Upstreams;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a base URL, or a list of them")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<Upstreams, E> {
                Upstream::new(text)
                    .map(|u| Upstreams(vec![u]))
                    .map_err(E::custom)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Upstreams, A::Error> {
                let mut all = Vec::new();
                while let Some(upstream) = seq.next_element::<Upstream>()? {
                    all.push(upstream);
                }
                if all.is_empty() {
                    return Err(de::Error::custom("give at least one upstream"));
                }
                Ok(Upstreams(all))
            }
        }

        deserializer.deserialize_any(OneOrMany)
    }
}

/// `github_api`: the GitHub REST API whose release JSON names the digest of each tagged release
/// asset, or `false` for none. Written as a base URL (`https://api.github.com`, or a GitHub
/// Enterprise Server's `https://<host>/api/v3`) or `false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubApi {
    /// Release assets are not verified (`false`).
    Off,
    /// Release assets are verified against the digests this API's release JSON names.
    Url(Upstream),
}

impl GithubApi {
    /// The API's base URL, when assets are verified.
    #[must_use]
    pub const fn url(&self) -> Option<&Upstream> {
        match self {
            Self::Off => None,
            Self::Url(url) => Some(url),
        }
    }
}

impl Serialize for GithubApi {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Off => serializer.serialize_bool(false),
            Self::Url(url) => url.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for GithubApi {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UrlOrFalse;

        impl Visitor<'_> for UrlOrFalse {
            type Value = GithubApi;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("the GitHub API's base URL, or false")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<GithubApi, E> {
                if value {
                    Err(E::custom(
                        "give the GitHub API's base URL (https://api.github.com), or false",
                    ))
                } else {
                    Ok(GithubApi::Off)
                }
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<GithubApi, E> {
                Upstream::new(text).map(GithubApi::Url).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(UrlOrFalse)
    }
}

/// How long the release JSON a tagged asset is verified against is fresh when nothing else
/// says: a replaced asset is noticed within this long (design.md, *Generic HTTP*).
pub const DEFAULT_GITHUB_API_TTL: Duration = Duration::from_hours(1);

/// How a path is cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClassName {
    /// Kept until evicted, never revalidated.
    Immutable,
    /// Fresh for a TTL, then revalidated with its validators.
    Mutable,
    /// Forwarded and streamed back, never stored.
    PassThrough,
}

/// What a request's query string does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueryMode {
    /// Part of the cache key and sent upstream: `?a=1` and `?a=2` are two objects.
    #[default]
    Key,
    /// Dropped: neither keyed nor sent upstream.
    Strip,
    /// A request with a query is refused with 400.
    Refuse,
}

/// One classification rule: requests whose path matches `path` get `class`. The first matching
/// rule wins; a path no rule matches gets the cache's `class`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// The paths it applies to.
    pub path: Pattern,
    /// Their class.
    pub class: ClassName,
    /// For a mutable rule, how long a copy is fresh; the cache's `ttl` when absent. Only a
    /// mutable rule has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<HumanDuration>,
}

/// The settings as written: everything optional, so a preset can fill the gaps.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Written {
    pub(crate) preset: Option<Preset>,
    pub(crate) upstream: Option<Upstreams>,
    pub(crate) paths: Option<Vec<Pattern>>,
    pub(crate) deny_paths: Option<Vec<Pattern>>,
    pub(crate) rules: Option<Vec<Rule>>,
    pub(crate) class: Option<ClassName>,
    pub(crate) ttl: Option<HumanDuration>,
    pub(crate) negative_ttl: Option<HumanDuration>,
    pub(crate) query: Option<QueryMode>,
    pub(crate) group: Option<usize>,
    pub(crate) github_api: Option<GithubApi>,
    pub(crate) github_api_ttl: Option<HumanDuration>,
    pub(crate) rewrite_links: Option<bool>,
}

impl Written {
    pub(crate) fn upstream(mut self, urls: &[&str]) -> Self {
        let all = urls
            .iter()
            .map(|url| Upstream::new(url).expect("a preset's upstream is valid"))
            .collect();
        self.upstream = Some(Upstreams(all));
        self
    }
}

/// An `http` cache's settings, resolved: the preset expanded and every default filled in. This is
/// what `check-config` prints, and reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct HttpConfig {
    /// The preset these settings started from, if any. Every key set beside it replaces the
    /// preset's value for that key whole.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<Preset>,
    /// Base URLs, tried in order.
    pub upstream: Vec<Upstream>,
    /// The paths served; any other path is 404. Required: `/**` serves every path.
    pub paths: Vec<Pattern>,
    /// Paths refused with 404 even when `paths` allows them.
    pub deny_paths: Vec<Pattern>,
    /// The class of a path no rule matches (default `mutable`).
    pub class: ClassName,
    /// The TTL of mutable paths whose rule gives none (default `10m`).
    pub ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
    /// What a query string does (default `key`).
    pub query: QueryMode,
    /// How many leading path segments name the stats group (default `1`; `0` for none).
    pub group: usize,
    /// The GitHub REST API whose release JSON names each tagged release asset's digest
    /// (`/<owner>/<repo>/releases/download/<tag>/<asset>`): the asset is verified against it,
    /// and fetched again once a revalidated JSON names another; `false` (or absent) for none.
    /// The `github-releases` preset sets `https://api.github.com`. The cache's `fetch.headers`
    /// then go to this API alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github_api: Option<GithubApi>,
    /// How long that release JSON is fresh before it is revalidated (default `1h`); only with
    /// `github_api`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github_api_ttl: Option<HumanDuration>,
    /// Whether an answer's `Link` field (a paginated API's next and last pages) is pointed at the
    /// cache: each URL starting with an `upstream` base gets the cache's base instead. The
    /// `github-api` preset sets it.
    pub rewrite_links: bool,
    /// Classification rules, first match wins. Last, so it prints after the plain keys.
    pub rules: Vec<Rule>,
}

impl TryFrom<Written> for HttpConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let base = written
            .preset
            .map_or_else(Written::default, Preset::settings);
        let preset = written.preset;
        let upstream = written
            .upstream
            .or(base.upstream)
            .ok_or("upstream: missing; give the base URL to fetch from, or a list of them")?
            .0;
        let paths = written.paths.or(base.paths).unwrap_or_default();
        if paths.is_empty() {
            return Err(
                "paths: missing; list the path patterns this cache serves (`/**` for all)"
                    .to_owned(),
            );
        }
        let ttl = written
            .ttl
            .or(base.ttl)
            .unwrap_or(HumanDuration(DEFAULT_TTL));
        let mut rules = written.rules.or(base.rules).unwrap_or_default();
        for (i, rule) in rules.iter_mut().enumerate() {
            match (rule.class, rule.ttl) {
                (ClassName::Mutable, None) => rule.ttl = Some(ttl),
                (ClassName::Immutable | ClassName::PassThrough, Some(_)) => {
                    return Err(format!(
                        "rules[{i}].ttl: only a mutable rule has a ttl ({} has {:?})",
                        rule.path, rule.class
                    ));
                }
                _ => {}
            }
        }
        let github_api = written.github_api.or(base.github_api);
        let verified = github_api.as_ref().and_then(GithubApi::url).is_some();
        let github_api_ttl = match (verified, written.github_api_ttl) {
            (true, ttl) => Some(
                ttl.or(base.github_api_ttl)
                    .unwrap_or(HumanDuration(DEFAULT_GITHUB_API_TTL)),
            ),
            (false, Some(_)) => {
                return Err(
                    "github_api_ttl: only with github_api, the API it is the TTL of".to_owned(),
                );
            }
            (false, None) => None,
        };
        if github_api_ttl.is_some_and(|ttl| ttl.0.is_zero()) {
            return Err("github_api_ttl: must be longer than 0ms".to_owned());
        }
        Ok(Self {
            preset,
            github_api,
            github_api_ttl,
            rewrite_links: written
                .rewrite_links
                .or(base.rewrite_links)
                .unwrap_or(false),
            upstream,
            paths,
            deny_paths: written.deny_paths.or(base.deny_paths).unwrap_or_default(),
            class: written.class.or(base.class).unwrap_or(ClassName::Mutable),
            ttl,
            negative_ttl: written
                .negative_ttl
                .or(base.negative_ttl)
                .unwrap_or(HumanDuration(DEFAULT_NEGATIVE_TTL)),
            query: written.query.or(base.query).unwrap_or_default(),
            group: written.group.or(base.group).unwrap_or(DEFAULT_GROUP),
            rules,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::{ClassName, HttpConfig, QueryMode};

    fn parse(text: &str) -> Result<HttpConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn the_least_config_fills_every_default() {
        let config = parse("upstream = 'https://example.org/'\npaths = ['/**']").unwrap();
        assert_eq!(config.upstream.len(), 1);
        assert_eq!(config.upstream[0].as_str(), "https://example.org");
        assert_eq!(config.class, ClassName::Mutable);
        assert_eq!(config.ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.query, QueryMode::Key);
        assert_eq!(config.group, 1);
        assert!(config.rules.is_empty() && config.deny_paths.is_empty());
        assert_eq!(config.preset, None);
    }

    #[test]
    fn upstream_is_one_url_or_a_list() {
        let config = parse(
            "upstream = ['https://a.example.org/mirror/', 'http://b.example.org:8080']\npaths = ['/**']",
        )
        .unwrap();
        let urls: Vec<_> = config
            .upstream
            .iter()
            .map(super::Upstream::as_str)
            .collect();
        assert_eq!(
            urls,
            ["https://a.example.org/mirror", "http://b.example.org:8080"]
        );
    }

    #[test]
    fn bad_upstreams_are_refused() {
        for upstream in [
            "'example.org'",
            "'ftp://example.org'",
            "'https://user:pw@example.org'",
            "'https://example.org/?a=1'",
            "'https://example.org/#x'",
            "[]",
            "1",
        ] {
            let error = parse(&format!("upstream = {upstream}\npaths = ['/**']")).unwrap_err();
            assert!(error.contains("upstream"), "{upstream}: {error}");
        }
    }

    #[test]
    fn paths_and_upstream_are_required() {
        let error = parse("paths = ['/**']").unwrap_err();
        assert!(error.contains("upstream: missing"), "{error}");
        let error = parse("upstream = 'https://example.org'").unwrap_err();
        assert!(error.contains("paths: missing"), "{error}");
        let error = parse("upstream = 'https://example.org'\npaths = []").unwrap_err();
        assert!(error.contains("paths: missing"), "{error}");
    }

    #[test]
    fn mutable_rules_get_the_cache_ttl_and_others_may_not_have_one() {
        let config = parse(
            r#"
            upstream = "https://example.org"
            paths = ["/**"]
            ttl = "2m"
            rules = [
                { path = "/a/**", class = "mutable" },
                { path = "/b/**", class = "mutable", ttl = "30s" },
                { path = "/c/**", class = "immutable" },
            ]
            "#,
        )
        .unwrap();
        let ttls: Vec<_> = config.rules.iter().map(|r| r.ttl).collect();
        assert_eq!(
            ttls,
            [
                Some(HumanDuration(Duration::from_mins(2))),
                Some(HumanDuration(Duration::from_secs(30))),
                None
            ]
        );
        let error = parse(
            r#"
            upstream = "https://example.org"
            paths = ["/**"]
            rules = [{ path = "/c/**", class = "pass-through", ttl = "1m" }]
            "#,
        )
        .unwrap_err();
        assert!(error.contains("rules[0].ttl"), "{error}");
    }

    #[test]
    fn unknown_keys_and_values_are_refused() {
        for text in [
            "upstream = 'https://example.org'\npaths = ['/**']\npath = '/x'",
            "upstream = 'https://example.org'\npaths = ['/**']\nclass = 'sometimes'",
            "upstream = 'https://example.org'\npaths = ['/**']\nquery = 'ignore'",
            "upstream = 'https://example.org'\npaths = ['/**']\npreset = 'nope'",
            "upstream = 'https://example.org'\npaths = ['x']",
            "upstream = 'https://example.org'\npaths = ['/**']\nrules = [{ path = '/a', class = 'immutable', extra = 1 }]",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }

    #[test]
    fn the_printed_form_reads_back_the_same() {
        let config = parse(
            r#"
            upstream = ["https://a.example.org", "https://b.example.org"]
            paths = ["/dl/**"]
            deny_paths = ["/dl/private/**"]
            class = "immutable"
            query = "strip"
            group = 2
            negative_ttl = "30s"
            rules = [{ path = "/dl/latest/**", class = "mutable" }]
            "#,
        )
        .unwrap();
        let printed = toml::to_string(&config).unwrap();
        assert_eq!(parse(&printed).unwrap(), config, "{printed}");
    }
}
