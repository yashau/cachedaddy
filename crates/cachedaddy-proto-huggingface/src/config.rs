//! The settings of a `huggingface` cache, and their resolution: defaults filled in, so
//! `check-config` prints exactly what runs.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

/// The Hub clients use when `HF_ENDPOINT` is not set.
pub const DEFAULT_UPSTREAM: &str = "https://huggingface.co";

/// How long a repository's metadata (its info, a revision's commit, a file listing) is fresh: a
/// push to a branch is seen at most this late.
pub const DEFAULT_METADATA_TTL: Duration = Duration::from_mins(1);

/// How long an upstream 404 or 410, or a refusal, is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// The settings as written: all optional.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: Option<String>,
    metadata_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
}

/// A `huggingface` cache's settings, resolved. Reading the printed form back gives the same
/// settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct HuggingFaceConfig {
    /// The Hub's URL, as clients' `HF_ENDPOINT` takes it, without a trailing `/` (default
    /// `https://huggingface.co`).
    pub upstream: String,
    /// How long repository metadata is fresh before it is revalidated (default `1m`): the
    /// `/api/...` documents, and so which commit a branch or tag names.
    pub metadata_ttl: HumanDuration,
    /// How long an upstream 404 or 410, or a refusal, is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
}

impl Default for HuggingFaceConfig {
    fn default() -> Self {
        Self {
            upstream: DEFAULT_UPSTREAM.to_owned(),
            metadata_ttl: HumanDuration(DEFAULT_METADATA_TTL),
            negative_ttl: HumanDuration(DEFAULT_NEGATIVE_TTL),
        }
    }
}

impl HuggingFaceConfig {
    /// The upstream's host, without its port. Checked when the settings were read.
    pub(crate) fn host(&self) -> &str {
        host(&self.upstream).unwrap_or_default()
    }
}

/// The host of an `http` or `https` URL (`scheme://host[:port][/path]`), without its port.
fn host(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split('/').next().unwrap_or_default();
    let host = authority
        .rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(authority, |(host, _)| host);
    Some(host)
}

/// Checks the Hub's URL: `http` or `https`, a lowercase host, an optional port and path; no
/// query, fragment or credentials. Kept without a trailing `/`.
fn upstream(text: &str) -> Result<String, String> {
    let fail = |why: &str| Err(format!("upstream {text:?}: {why}"));
    if text.contains(['?', '#']) {
        return fail("must not have a query or fragment");
    }
    if text.contains('@') {
        return fail("must not hold credentials; put them in fetch.headers");
    }
    let Some(host) = host(text) else {
        return fail("must be an http:// or https:// URL");
    };
    let host_ok = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.".contains(&b));
    let visible = text.bytes().all(|b| b.is_ascii_graphic() && b != b'\\');
    if !host_ok || !visible {
        return fail("must be an http:// or https:// URL with a lowercase host name");
    }
    Ok(text.trim_end_matches('/').to_owned())
}

impl TryFrom<Written> for HuggingFaceConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let defaults = Self::default();
        Ok(Self {
            upstream: match written.upstream {
                Some(text) => upstream(&text)?,
                None => defaults.upstream,
            },
            metadata_ttl: written.metadata_ttl.unwrap_or(defaults.metadata_ttl),
            negative_ttl: written.negative_ttl.unwrap_or(defaults.negative_ttl),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::HuggingFaceConfig;

    fn parse(text: &str) -> Result<HuggingFaceConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn defaults_fill_in_and_the_printed_form_reads_back() {
        let config = parse("").unwrap();
        assert_eq!(config.upstream, "https://huggingface.co");
        assert_eq!(config.host(), "huggingface.co");
        assert_eq!(config.metadata_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let set = parse(
            "upstream = 'http://hub.example.org:8080/mirror/'\nmetadata_ttl = '10m'\nnegative_ttl = '0s'",
        )
        .unwrap();
        assert_eq!(set.upstream, "http://hub.example.org:8080/mirror");
        assert_eq!(set.host(), "hub.example.org");
        assert_eq!(set.metadata_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(set.negative_ttl, HumanDuration(Duration::ZERO));
        for config in [config, set] {
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_values_and_unknown_keys_are_refused() {
        for text in [
            "upstream = 'huggingface.co'",
            "upstream = 'ftp://huggingface.co'",
            "upstream = 'https://user:token@huggingface.co'",
            "upstream = 'https://huggingface.co/?a=1'",
            "upstream = 'https://huggingface.co/#x'",
            "upstream = 'https://HuggingFace.co'",
            "upstream = 'https://'",
            "upstream = 'https://hub.example.org/a b'",
            "metadata_ttl = 'often'",
            "ttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
