//! The settings of a `git` cache.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// The default upstream: GitHub, whose smart-HTTP URLs are `https://github.com/<owner>/<repo>`.
pub const DEFAULT_UPSTREAM: &str = "https://github.com";

/// How long a ref advertisement (`info/refs`) and a protocol v2 `ls-refs` answer are fresh: a
/// client sees a pushed commit at most this late.
pub const DEFAULT_REFS_TTL: Duration = Duration::from_mins(1);

/// How long an `upload-pack` answer to a clone-shaped request (wants and no haves) is fresh.
/// The objects a commit names never change, but upstreams answer an error in a `200` too
/// (`ERR upload-pack: not our ref`, for a commit not pushed yet), and the cache cannot tell one
/// from a pack, so no answer is kept for ever.
pub const DEFAULT_PACK_TTL: Duration = Duration::from_hours(1);

/// How long an upstream 404 (or refusal, see [`crate::Git`]) is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// How long a cached answer to a Git LFS batch request is fresh. Its download links name the
/// cache, but each carries the storage URL the cache fetches the object from when it holds none,
/// and storage URLs expire (GitHub's after an hour, `X-Amz-Expires=3600`): the answer is kept
/// well within that.
pub const DEFAULT_LFS_BATCH_TTL: Duration = Duration::from_mins(10);

/// The hosts a well-known git server's Git LFS batch answers link downloads to, by the server's
/// host. Seen on 2026-11-30 in batch answers for public repositories: GitHub's signed storage
/// URLs on `github-cloud.githubusercontent.com`, Hugging Face's on regional CDN names below
/// `hf.co` (`us.aws.cdn.hf.co`).
pub const DEFAULT_LFS_HOSTS: [(&str, &[&str]); 2] = [
    ("github.com", &["github-cloud.githubusercontent.com"]),
    ("huggingface.co", &["*.hf.co"]),
];

/// The base URL of a git server: `http` or `https`, a host, an optional path; no query,
/// fragment or credentials (those go in the cache's `fetch.headers`). Kept without a trailing
/// `/`. A client's repository path is appended to it.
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

/// A `git` cache's settings, every default filled in. This is what `check-config` prints, and
/// reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct GitConfig {
    /// The git server (default `https://github.com`). One server per cache: two servers'
    /// repositories are not mirrors of each other, so a second server is a second cache.
    pub upstream: Upstream,
    /// How long `info/refs` and a protocol v2 `ls-refs` answer are fresh (default `1m`).
    pub refs_ttl: HumanDuration,
    /// How long the answer to a clone-shaped `upload-pack` request is fresh (default `1h`).
    pub pack_ttl: HumanDuration,
    /// How long the answer to a Git LFS batch request is fresh (default `10m`); keep it well
    /// below the life of the server's storage URLs.
    pub lfs_batch_ttl: HumanDuration,
    /// Hosts, besides the server's own, the cache fetches Git LFS objects from when a batch
    /// answer links them: exact names, or `*.<domain>` for any name below it; lowercase, no
    /// port. Default: a well-known server's storage hosts ([`DEFAULT_LFS_HOSTS`]), none for any
    /// other server. An object linked anywhere else is answered with an error.
    pub lfs_hosts: Vec<String>,
    /// How long an upstream 404 or refusal is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
}

/// The settings as written: everything optional.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: Option<Upstream>,
    refs_ttl: Option<HumanDuration>,
    pack_ttl: Option<HumanDuration>,
    lfs_batch_ttl: Option<HumanDuration>,
    lfs_hosts: Option<Vec<String>>,
    negative_ttl: Option<HumanDuration>,
}

impl GitConfig {
    /// The server's host, lowercase, without its port.
    pub(crate) fn upstream_host(&self) -> String {
        self.upstream
            .as_str()
            .parse::<http::Uri>()
            .ok()
            .and_then(|uri| uri.host().map(str::to_ascii_lowercase))
            .unwrap_or_default()
    }
}

fn default_upstream() -> Upstream {
    Upstream::new(DEFAULT_UPSTREAM).expect("the built-in upstream is valid")
}

/// Checks a host pattern: a lowercase DNS name, or `*.` and one; no port, scheme or path.
fn lfs_host(text: &str) -> Result<String, String> {
    let name = text.strip_prefix("*.").unwrap_or(text);
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if name.len() <= 253 && name.split('.').all(label_ok) {
        Ok(text.to_owned())
    } else {
        Err(format!(
            "lfs_hosts: {text:?} is not a host name or `*.<domain>` (lowercase, no port, scheme \
             or path)"
        ))
    }
}

impl TryFrom<Written> for GitConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let mut config = Self {
            upstream: written.upstream.unwrap_or_else(default_upstream),
            refs_ttl: written.refs_ttl.unwrap_or(HumanDuration(DEFAULT_REFS_TTL)),
            pack_ttl: written.pack_ttl.unwrap_or(HumanDuration(DEFAULT_PACK_TTL)),
            lfs_batch_ttl: written
                .lfs_batch_ttl
                .unwrap_or(HumanDuration(DEFAULT_LFS_BATCH_TTL)),
            lfs_hosts: Vec::new(),
            negative_ttl: written
                .negative_ttl
                .unwrap_or(HumanDuration(DEFAULT_NEGATIVE_TTL)),
        };
        config.lfs_hosts = if let Some(hosts) = written.lfs_hosts {
            hosts
                .iter()
                .map(|host| lfs_host(host))
                .collect::<Result<_, _>>()?
        } else {
            let host = config.upstream_host();
            DEFAULT_LFS_HOSTS
                .iter()
                .find(|(server, _)| *server == host)
                .map_or_else(Vec::new, |(_, hosts)| {
                    hosts.iter().map(|&h| h.to_owned()).collect()
                })
        };
        Ok(config)
    }
}

impl Default for GitConfig {
    fn default() -> Self {
        Self::try_from(Written::default()).expect("the defaults are valid")
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::GitConfig;

    fn parse(text: &str) -> Result<GitConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn an_empty_section_is_github_with_the_default_ttls() {
        let config = parse("").unwrap();
        assert_eq!(config, GitConfig::default());
        assert_eq!(config.upstream.as_str(), "https://github.com");
        assert_eq!(config.refs_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.pack_ttl, HumanDuration(Duration::from_hours(1)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let printed = toml::to_string(&config).unwrap();
        assert!(
            printed.contains("upstream = \"https://github.com\""),
            "{printed}"
        );
        assert_eq!(parse(&printed).unwrap(), config);
    }

    #[test]
    fn every_key_can_be_set_and_the_printed_form_reads_back() {
        let config = parse(
            "upstream = 'https://git.example.org/scm/'\nrefs_ttl = '30s'\npack_ttl = '1d'\nnegative_ttl = '0s'",
        )
        .unwrap();
        assert_eq!(config.upstream.as_str(), "https://git.example.org/scm");
        assert_eq!(config.refs_ttl, HumanDuration(Duration::from_secs(30)));
        assert_eq!(config.pack_ttl, HumanDuration(Duration::from_hours(24)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::ZERO));
        let printed = toml::to_string(&config).unwrap();
        assert_eq!(parse(&printed).unwrap(), config, "{printed}");
    }

    #[test]
    fn lfs_hosts_default_by_server_and_can_be_set() {
        let github = parse("").unwrap();
        assert_eq!(github.lfs_batch_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(github.lfs_hosts, ["github-cloud.githubusercontent.com"]);
        let hf = parse("upstream = 'https://huggingface.co'").unwrap();
        assert_eq!(hf.lfs_hosts, ["*.hf.co"]);
        let other = parse("upstream = 'https://git.example.org'").unwrap();
        assert_eq!(other.lfs_hosts, Vec::<String>::new());
        let set = parse(
            "upstream = 'https://git.example.org'\nlfs_hosts = ['lfs.example.net', '*.cdn.example.com']\nlfs_batch_ttl = '2m'",
        )
        .unwrap();
        assert_eq!(set.lfs_hosts, ["lfs.example.net", "*.cdn.example.com"]);
        assert_eq!(set.lfs_batch_ttl, HumanDuration(Duration::from_mins(2)));
        // An empty list turns the default off; the printed form reads back as it is.
        let none = parse("lfs_hosts = []").unwrap();
        assert_eq!(none.lfs_hosts, Vec::<String>::new());
        for config in [github, hf, other, set, none] {
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_upstreams_unknown_keys_and_values_are_refused() {
        for text in [
            "upstream = 'github.com'",
            "upstream = 'ssh://git@github.com'",
            "upstream = 'https://user:token@github.com'",
            "upstream = 'https://github.com/?a=1'",
            "upstream = ['https://github.com']",
            "refs_ttl = '1'",
            "pack_ttl = 'forever'",
            "ttl = '1m'",
            "lfs_hosts = ['https://cdn.example.org']",
            "lfs_hosts = ['cdn.example.org:443']",
            "lfs_hosts = ['CDN.example.org']",
            "lfs_hosts = ['*']",
            "lfs_hosts = ['a.*.example.org']",
            "lfs_batch_ttl = 'soon'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
