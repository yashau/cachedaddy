//! The settings of a `conda` cache, and their resolution: defaults filled in, so `check-config`
//! prints exactly what runs.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

/// How long repodata (`repodata.json` in every form, `current_repodata.json`,
/// `run_exports.json`) and `channeldata.json` are fresh. anaconda.org serves them with
/// `max-age=1200`; ten minutes keeps a new build no more than that late, while a revalidation of
/// conda-forge's 61 MB `repodata.json.zst` is a 304 in between.
pub const DEFAULT_REPODATA_TTL: Duration = Duration::from_mins(10);

/// How long a subdir's shard index is fresh: it is small (580 KB for conda-forge's `linux-64`)
/// and names every shard, so clients that read shards see a new build within a minute. CEP 16
/// suggests serving it with a `max-age` of a minute to an hour.
pub const DEFAULT_SHARD_INDEX_TTL: Duration = Duration::from_mins(1);

/// How long an upstream 404 or 410 is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// The settings as written: everything optional but the upstream.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: String,
    channels: Option<Vec<String>>,
    repodata_ttl: Option<HumanDuration>,
    shard_index_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
}

/// A `conda` cache's settings, resolved. Reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct CondaConfig {
    /// The URL channels are found below, without a trailing `/`: a request for
    /// `<channel>/<subdir>/<file>` is fetched from `<upstream>/<channel>/<subdir>/<file>`
    /// (`https://conda.anaconda.org` for conda-forge, bioconda and the other community
    /// channels, `https://repo.anaconda.com` for `pkgs/main` and the rest of `defaults`).
    /// Required.
    pub upstream: String,
    /// The channels served, each as its path below the upstream (`conda-forge`, `pkgs/main`);
    /// a channel's labels (`conda-forge/label/broken`) are served with it. Empty (the default)
    /// serves every channel the upstream has.
    pub channels: Vec<String>,
    /// How long repodata and `channeldata.json` are fresh (default `10m`).
    pub repodata_ttl: HumanDuration,
    /// How long a shard index is fresh (default `1m`).
    pub shard_index_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
}

/// Checks the upstream: `http` or `https`, a host, a path; no query, fragment or credentials.
/// Kept without a trailing `/`.
fn upstream(text: &str) -> Result<String, String> {
    let fail = |why: &str| Err(format!("upstream {text:?}: {why}"));
    let Some(rest) = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))
    else {
        return fail("must be an http:// or https:// URL");
    };
    if text.contains(['?', '#']) {
        return fail("must not have a query or fragment");
    }
    if rest.split('/').next().is_none_or(|host| host.contains('@')) {
        return fail("must not hold credentials; put them in fetch.headers");
    }
    let host = rest.split('/').next().unwrap_or_default();
    if host.is_empty()
        || text
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return fail("must be an http:// or https:// URL with a host");
    }
    Ok(text.trim_end_matches('/').to_owned())
}

/// Checks a channel: segments as a channel path has them, no leading or trailing `/`.
fn channel(text: &str) -> Result<String, String> {
    let ok = !text.is_empty()
        && text.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._+!-".contains(&b))
        });
    if ok {
        Ok(text.to_owned())
    } else {
        Err(format!(
            "channels: {text:?} is not a channel's path (`conda-forge`, `pkgs/main`)"
        ))
    }
}

impl TryFrom<Written> for CondaConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        Ok(Self {
            upstream: upstream(&written.upstream)?,
            channels: written
                .channels
                .unwrap_or_default()
                .iter()
                .map(|text| channel(text))
                .collect::<Result<_, _>>()?,
            repodata_ttl: written
                .repodata_ttl
                .unwrap_or(HumanDuration(DEFAULT_REPODATA_TTL)),
            shard_index_ttl: written
                .shard_index_ttl
                .unwrap_or(HumanDuration(DEFAULT_SHARD_INDEX_TTL)),
            negative_ttl: written
                .negative_ttl
                .unwrap_or(HumanDuration(DEFAULT_NEGATIVE_TTL)),
        })
    }
}

impl CondaConfig {
    /// Whether the cache serves `channel`: every channel when none is listed, else a listed one
    /// or a label of one (`<channel>/label/<label>`).
    pub(crate) fn serves(&self, channel: &str) -> bool {
        self.channels.is_empty()
            || self.channels.iter().any(|listed| {
                channel == listed
                    || channel
                        .strip_prefix(listed.as_str())
                        .and_then(|rest| rest.strip_prefix("/label/"))
                        .is_some_and(|label| !label.is_empty() && !label.contains('/'))
            })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::CondaConfig;

    fn parse(text: &str) -> Result<CondaConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn defaults_fill_in_and_the_printed_form_reads_back() {
        let config = parse("upstream = 'https://conda.anaconda.org/'").unwrap();
        assert_eq!(config.upstream, "https://conda.anaconda.org");
        assert_eq!(config.channels, Vec::<String>::new());
        assert_eq!(config.repodata_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(
            config.shard_index_ttl,
            HumanDuration(Duration::from_mins(1))
        );
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        let set = parse(
            "upstream = 'http://mirror.example.org:8080/conda'\nchannels = ['pkgs/main', 'conda-forge']\nrepodata_ttl = '1h'\nshard_index_ttl = '30s'\nnegative_ttl = '0s'",
        )
        .unwrap();
        assert_eq!(set.upstream, "http://mirror.example.org:8080/conda");
        assert_eq!(set.channels, ["pkgs/main", "conda-forge"]);
        assert_eq!(set.repodata_ttl, HumanDuration(Duration::from_hours(1)));
        assert_eq!(set.shard_index_ttl, HumanDuration(Duration::from_secs(30)));
        assert_eq!(set.negative_ttl, HumanDuration(Duration::ZERO));
        for config in [config, set] {
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_values_and_unknown_keys_are_refused() {
        for text in [
            "",
            "upstream = 'conda.anaconda.org'",
            "upstream = 'ftp://conda.anaconda.org'",
            "upstream = 'https://'",
            "upstream = 'https://user:pw@conda.example.org'",
            "upstream = 'https://conda.example.org/?a=1'",
            "upstream = 'https://conda.example.org/#x'",
            "upstream = 'https://conda.example.org'\nchannels = ['/conda-forge']",
            "upstream = 'https://conda.example.org'\nchannels = ['conda-forge/']",
            "upstream = 'https://conda.example.org'\nchannels = ['a/../b']",
            "upstream = 'https://conda.example.org'\nrepodata_ttl = 'often'",
            "upstream = 'https://conda.example.org'\nttl = '1m'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }

    #[test]
    fn listed_channels_are_served_with_their_labels() {
        let all = parse("upstream = 'https://conda.anaconda.org'").unwrap();
        assert!(all.serves("anything/at/all"));
        let some = parse(
            "upstream = 'https://conda.anaconda.org'\nchannels = ['conda-forge', 'pkgs/main']",
        )
        .unwrap();
        for channel in ["conda-forge", "conda-forge/label/broken", "pkgs/main"] {
            assert!(some.serves(channel), "{channel}");
        }
        for channel in [
            "bioconda",
            "conda-forge-extra",
            "conda-forge/label",
            "conda-forge/label/",
            "conda-forge/label/a/b",
            "conda-forge/other",
            "pkgs",
            "pkgs/main/label/x/y",
        ] {
            assert!(!some.serves(channel), "{channel}");
        }
    }
}
