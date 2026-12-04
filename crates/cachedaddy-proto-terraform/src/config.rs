//! The settings of a `terraform` cache, and their resolution: defaults filled in, so
//! `check-config` prints exactly what runs.

use std::collections::BTreeMap;
use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

use crate::url::Url;

/// How long a version listing is fresh: a provider's `index.json` and a module's `versions`. A
/// version published upstream is seen at most this late.
pub const DEFAULT_INDEX_TTL: Duration = Duration::from_mins(10);

/// How long a document about one version is fresh: a provider version's download documents and
/// its `<version>.json`, a module version's download location. A published version does not
/// change, but a registry may correct a URL.
pub const DEFAULT_VERSION_TTL: Duration = Duration::from_hours(24);

/// How long an upstream 404 or 410 is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// The registries every cache knows, with the hosts their providers are downloaded from (seen
/// in their download documents on 2026-12-04): `HashiCorp`'s own providers from
/// `releases.hashicorp.com`, every other provider from its GitHub releases. Both registries'
/// discovery documents (`/.well-known/terraform.json`) name `/v1/providers/` and
/// `/v1/modules/`.
pub const DEFAULT_REGISTRIES: [(&str, &[&str]); 2] = [
    ("registry.opentofu.org", &["github.com"]),
    (
        "registry.terraform.io",
        &["releases.hashicorp.com", "github.com"],
    ),
];

/// One registry as written: its host, and optionally its API's base URLs and download hosts.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenRegistry {
    host: String,
    providers: Option<String>,
    modules: Option<String>,
    download_hosts: Option<Vec<String>>,
    credentials: Option<bool>,
}

/// The settings as written: everything optional.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    registry: Option<Vec<WrittenRegistry>>,
    git: Option<BTreeMap<String, String>>,
    index_ttl: Option<HumanDuration>,
    version_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
}

/// One registry the cache serves, resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    /// The registry's host name as provider and module addresses write it, lowercase: the
    /// segment after `/providers/` and `/modules/` in the cache's paths.
    pub host: String,
    /// The base URL of its provider registry API (service `providers.v1`), without a trailing
    /// `/`. Default: `https://<host>/v1/providers`.
    pub providers: String,
    /// The base URL of its module registry API (service `modules.v1`), without a trailing `/`.
    /// Default: `https://<host>/v1/modules`.
    pub modules: String,
    /// Hosts, besides the API's own, that provider packages, checksum files and module archives
    /// are fetched from when the registry names them: exact names, or `*.<domain>` for any name
    /// below it; lowercase, no port. Anything named elsewhere is refused (a provider) or left
    /// pointing there (a module).
    pub download_hosts: Vec<String>,
    /// Whether the cache's upstream fields (`fetch.headers`, its credentials) go to this
    /// registry's API (default `false`): one cache serves several registries, and a token for
    /// one must not reach the others. They never go to a download host.
    pub credentials: bool,
}

/// A `terraform` cache's settings, resolved. Reading the printed form back gives the same
/// settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct TerraformConfig {
    /// The registries served, by host, sorted: `registry.opentofu.org` and
    /// `registry.terraform.io` always, a configured one of the same host replacing the default.
    pub registry: Vec<Registry>,
    /// git caches that module sources on a git host are pointed at, by the host
    /// (`github.com`): a cache's URL (`https://cache.example.org/github`), or a path on the
    /// cache's own origin (`/github`). A `git::` source on any other host is left as it is.
    pub git: BTreeMap<String, String>,
    /// How long a version listing is fresh (default `10m`).
    pub index_ttl: HumanDuration,
    /// How long a document about one version is fresh (default `24h`).
    pub version_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
}

/// Checks a DNS name: lowercase labels of letters, digits and `-`, with an optional port.
fn host_name(text: &str, what: &str) -> Result<String, String> {
    let (name, port) = text.split_once(':').unwrap_or((text, ""));
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    let port_ok = text.find(':').is_none()
        || (!port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit()));
    if name.len() <= 253 && name.split('.').all(label_ok) && port_ok {
        Ok(text.to_owned())
    } else {
        Err(format!(
            "{what}: {text:?} is not a host name (lowercase, an optional port, no scheme or path)"
        ))
    }
}

/// Checks a host pattern: a lowercase DNS name, or `*.` and one; no port, scheme or path.
fn host_pattern(text: &str, what: &str) -> Result<String, String> {
    let name = text.strip_prefix("*.").unwrap_or(text);
    if name.contains(':') {
        return Err(format!("{what}: {text:?} must not name a port"));
    }
    host_name(name, what).map(|_| text.to_owned())
}

/// Checks an API base URL: `http` or `https`, a host, a path; no query, fragment or
/// credentials. Kept without a trailing `/`.
fn base_url(text: &str, what: &str) -> Result<String, String> {
    let fail = |why: &str| Err(format!("{what} {text:?}: {why}"));
    if text.contains(['?', '#']) {
        return fail("must not have a query or fragment");
    }
    if text.contains('@') {
        return fail("must not hold credentials; put them in fetch.headers");
    }
    match Url::parse(text) {
        Some(url) => Ok(url.as_string().trim_end_matches('/').to_owned()),
        None => fail("must be an http:// or https:// URL with a host"),
    }
}

/// Checks where a git host's module sources are pointed: an `http` or `https` URL, or a path
/// from `/`. Kept without a trailing `/`.
fn git_cache(host: &str, text: &str) -> Result<(String, String), String> {
    let host = host_pattern(host, "git")?;
    if host.starts_with("*.") {
        return Err(format!("git: {host:?} must be one host, not a pattern"));
    }
    let value = if text.starts_with('/') {
        let path = text.trim_end_matches('/');
        let ok = !path.is_empty()
            && path
                .bytes()
                .all(|b| b.is_ascii_graphic() && !b"?#\\".contains(&b))
            && !path[1..]
                .split('/')
                .any(|s| s.is_empty() || s == "." || s == "..");
        if !ok {
            return Err(format!(
                "git.{host}: {text:?} is not a path such as /github"
            ));
        }
        path.to_owned()
    } else {
        base_url(text, &format!("git.{host}"))?
    };
    Ok((host, value))
}

fn registry(written: WrittenRegistry) -> Result<Registry, String> {
    let host = host_name(&written.host, "registry.host")?;
    let what = |field: &str| format!("registry {host:?}: {field}");
    let providers = match written.providers {
        Some(url) => base_url(&url, &what("providers"))?,
        None => format!("https://{host}/v1/providers"),
    };
    let modules = match written.modules {
        Some(url) => base_url(&url, &what("modules"))?,
        None => format!("https://{host}/v1/modules"),
    };
    let download_hosts = written
        .download_hosts
        .unwrap_or_default()
        .iter()
        .map(|h| host_pattern(h, &what("download_hosts")))
        .collect::<Result<_, _>>()?;
    Ok(Registry {
        host,
        providers,
        modules,
        download_hosts,
        credentials: written.credentials.unwrap_or(false),
    })
}

impl TryFrom<Written> for TerraformConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let mut registries: BTreeMap<String, Registry> = DEFAULT_REGISTRIES
            .iter()
            .map(|(host, downloads)| {
                let registry = Registry {
                    host: (*host).to_owned(),
                    providers: format!("https://{host}/v1/providers"),
                    modules: format!("https://{host}/v1/modules"),
                    download_hosts: downloads.iter().map(|&h| h.to_owned()).collect(),
                    credentials: false,
                };
                ((*host).to_owned(), registry)
            })
            .collect();
        let mut configured = Vec::new();
        for written in written.registry.unwrap_or_default() {
            let registry = registry(written)?;
            if configured.contains(&registry.host) {
                return Err(format!("registry {:?} is configured twice", registry.host));
            }
            configured.push(registry.host.clone());
            registries.insert(registry.host.clone(), registry);
        }
        let git = written
            .git
            .unwrap_or_default()
            .iter()
            .map(|(host, value)| git_cache(host, value))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            registry: registries.into_values().collect(),
            git,
            index_ttl: written
                .index_ttl
                .unwrap_or(HumanDuration(DEFAULT_INDEX_TTL)),
            version_ttl: written
                .version_ttl
                .unwrap_or(HumanDuration(DEFAULT_VERSION_TTL)),
            negative_ttl: written
                .negative_ttl
                .unwrap_or(HumanDuration(DEFAULT_NEGATIVE_TTL)),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::TerraformConfig;

    fn parse(text: &str) -> Result<TerraformConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn defaults_fill_in_and_the_printed_form_reads_back() {
        let config = parse("").unwrap();
        let hosts: Vec<&str> = config.registry.iter().map(|r| r.host.as_str()).collect();
        assert_eq!(hosts, ["registry.opentofu.org", "registry.terraform.io"]);
        let terraform = &config.registry[1];
        assert_eq!(
            terraform.providers,
            "https://registry.terraform.io/v1/providers"
        );
        assert_eq!(
            terraform.modules,
            "https://registry.terraform.io/v1/modules"
        );
        assert_eq!(
            terraform.download_hosts,
            ["releases.hashicorp.com", "github.com"]
        );
        assert_eq!(config.registry[0].download_hosts, ["github.com"]);
        assert!(config.git.is_empty());
        assert_eq!(config.index_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.version_ttl, HumanDuration(Duration::from_hours(24)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));

        let set = parse(
            "index_ttl = '1m'\nversion_ttl = '1h'\nnegative_ttl = '0s'\n\
             git = { 'github.com' = '/github', 'gitlab.com' = 'https://cache.example.org/gitlab/' }\n\
             [[registry]]\nhost = 'registry.example.com:8443'\n\
             providers = 'https://registry.example.com:8443/api/providers/'\n\
             download_hosts = ['dl.example.com', '*.cdn.example.net']\ncredentials = true\n\
             [[registry]]\nhost = 'registry.terraform.io'\ndownload_hosts = []",
        )
        .unwrap();
        let hosts: Vec<&str> = set.registry.iter().map(|r| r.host.as_str()).collect();
        assert_eq!(
            hosts,
            [
                "registry.example.com:8443",
                "registry.opentofu.org",
                "registry.terraform.io"
            ]
        );
        let own = &set.registry[0];
        assert_eq!(
            own.providers,
            "https://registry.example.com:8443/api/providers"
        );
        assert_eq!(own.modules, "https://registry.example.com:8443/v1/modules");
        assert_eq!(own.download_hosts, ["dl.example.com", "*.cdn.example.net"]);
        assert!(own.credentials);
        assert!(!set.registry[1].credentials);
        assert!(set.registry[2].download_hosts.is_empty(), "replaced");
        assert_eq!(set.git["github.com"], "/github");
        assert_eq!(set.git["gitlab.com"], "https://cache.example.org/gitlab");
        assert_eq!(set.index_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(set.version_ttl, HumanDuration(Duration::from_hours(1)));
        assert_eq!(set.negative_ttl, HumanDuration(Duration::ZERO));
        for config in [config, set] {
            let printed = toml::to_string(&config).unwrap();
            assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        }
    }

    #[test]
    fn bad_values_and_unknown_keys_are_refused() {
        for text in [
            "upstream = 'https://registry.terraform.io'",
            "[[registry]]\nhost = 'https://registry.example.com'",
            "[[registry]]\nhost = 'Registry.example.com'",
            "[[registry]]\nhost = 'registry.example.com/x'",
            "[[registry]]\nhost = 'r.example.com'\nproviders = 'ftp://r.example.com/v1'",
            "[[registry]]\nhost = 'r.example.com'\nmodules = 'https://u:p@r.example.com/v1'",
            "[[registry]]\nhost = 'r.example.com'\nmodules = 'https://r.example.com/v1?x=1'",
            "[[registry]]\nhost = 'r.example.com'\ndownload_hosts = ['https://dl.example.com']",
            "[[registry]]\nhost = 'r.example.com'\ndownload_hosts = ['dl.example.com:443']",
            "[[registry]]\nhost = 'r.example.com'\n[[registry]]\nhost = 'r.example.com'",
            "[[registry]]\nhost = 'r.example.com'\ntoken = 'x'",
            "[[registry]]\nhost = 'r.example.com'\ncredentials = 'yes'",
            "git = { 'github.com' = 'github' }",
            "git = { 'github.com' = '/a/../b' }",
            "git = { '*.github.com' = '/github' }",
            "git = { 'GitHub.com' = '/github' }",
            "index_ttl = 'often'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }
}
