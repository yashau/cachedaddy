//! The settings of an `oci` cache, and their resolution: defaults filled in, so `check-config`
//! prints exactly what runs.

use std::collections::BTreeMap;
use std::time::Duration;

use cachedaddy_api::{HumanDuration, Secret};
use serde::{Deserialize, Serialize};

/// Docker Hub's registry name, as image references spell it.
pub const DOCKER_HUB: &str = "docker.io";

/// Where Docker Hub's registry API answers: `docker.io` itself redirects elsewhere.
pub const DOCKER_HUB_UPSTREAM: &str = "https://registry-1.docker.io";

/// The registries a cache fronts when it names none: the public ones most images come from.
pub const WELL_KNOWN: [&str; 5] = [
    DOCKER_HUB,
    "ghcr.io",
    "quay.io",
    "registry.k8s.io",
    "gcr.io",
];

/// How long a manifest fetched by tag is fresh (design.md, *Protocol modules*).
pub const DEFAULT_TTL: Duration = Duration::from_mins(10);

/// How long a tag list or a referrers list is fresh.
pub const DEFAULT_LIST_TTL: Duration = Duration::from_mins(10);

/// How long an upstream 404 or 410 is remembered.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// One upstream registry as written.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenRegistry {
    upstream: Option<String>,
    username: Option<String>,
    password: Option<Secret>,
    library: Option<bool>,
}

/// The settings as written: everything optional.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    registries: Option<BTreeMap<String, WrittenRegistry>>,
    default_registry: Option<String>,
    ttl: Option<HumanDuration>,
    list_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
}

/// One upstream registry, resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registry {
    /// The registry's API root, without `/v2` or a trailing `/` (default `https://<name>`, and
    /// `https://registry-1.docker.io` for `docker.io`).
    pub upstream: String,
    /// The account the cache pulls as (a Docker Hub account raises its pull limit); anonymous
    /// without one. Sent, with `password`, only to the registry's token endpoint over HTTPS.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// The account's password or access token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<Secret>,
    /// Whether a one-component name means `library/<name>`, as Docker Hub's official images do
    /// (default: true for `docker.io` only).
    pub library: bool,
}

impl Registry {
    /// Whether the cache pulls from it as an account rather than anonymously.
    #[must_use]
    pub fn authenticated(&self) -> bool {
        self.username.is_some()
    }
}

/// An `oci` cache's settings, resolved. Reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct OciConfig {
    /// The upstream registries by name, the name as image references spell it (`docker.io`,
    /// `ghcr.io`, `registry.example.org:5000`). A client names one as the first path segment
    /// (`/v2/ghcr.io/<repository>/...`) or with containerd's `ns` query parameter. Default: the
    /// five well-known public registries ([`WELL_KNOWN`]).
    pub registries: BTreeMap<String, Registry>,
    /// The registry a request names no registry for (`/v2/library/alpine/...`, as dockerd's
    /// `registry-mirrors` sends): `docker.io` when it is configured, else none (`""`), which
    /// answers such requests 404.
    pub default_registry: String,
    /// How long a manifest fetched by tag is fresh before it is revalidated (default `10m`).
    pub ttl: HumanDuration,
    /// How long a tag list or a referrers list is fresh (default `10m`).
    pub list_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
}

impl Default for OciConfig {
    fn default() -> Self {
        Self::try_from(Written::default()).expect("the defaults are valid")
    }
}

/// Checks a registry name: a lowercase host name with an optional port.
fn registry_name(text: &str) -> Result<(), String> {
    let (host, port) = text.split_once(':').unwrap_or((text, ""));
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    let port_ok = !text.contains(':')
        || (!port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit()));
    if host.len() <= 253 && host.split('.').all(label_ok) && port_ok {
        Ok(())
    } else {
        Err(format!(
            "registries: {text:?} is not a registry name (a lowercase host name, an optional :port)"
        ))
    }
}

/// Checks an upstream API root: `http` or `https`, a host and an optional port, nothing else.
fn upstream(name: &str, text: &str) -> Result<String, String> {
    let fail = |why: &str| Err(format!("registries.{name}.upstream {text:?}: {why}"));
    let Some((scheme, rest)) = text.split_once("://") else {
        return fail("must be an http:// or https:// URL");
    };
    if scheme != "http" && scheme != "https" {
        return fail("must be an http:// or https:// URL");
    }
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.contains('@') {
        return fail("must not hold credentials; use username and password");
    }
    if authority.is_empty() || authority.contains(['/', '?', '#', ' ']) {
        return fail(
            "must be a scheme and a host with an optional port, no path (the API is at /v2/)",
        );
    }
    Ok(format!("{scheme}://{}", authority.to_ascii_lowercase()))
}

impl TryFrom<Written> for OciConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let registries = written.registries.unwrap_or_else(|| {
            WELL_KNOWN
                .iter()
                .map(|name| ((*name).to_owned(), WrittenRegistry::default()))
                .collect()
        });
        let mut resolved = BTreeMap::new();
        for (name, registry) in registries {
            registry_name(&name)?;
            let default_upstream = if name == DOCKER_HUB {
                DOCKER_HUB_UPSTREAM.to_owned()
            } else {
                format!("https://{name}")
            };
            let upstream = upstream(
                &name,
                registry.upstream.as_deref().unwrap_or(&default_upstream),
            )?;
            // The token flow finds a request's registry by its upstream, so each has its own.
            if let Some((other, _)) = resolved
                .iter()
                .find(|(_, r): &(&String, &Registry)| r.upstream == upstream)
            {
                return Err(format!(
                    "registries.{name}.upstream is also registries.{other}'s: name each upstream once"
                ));
            }
            if registry.username.is_some() != registry.password.is_some() {
                return Err(format!(
                    "registries.{name}: username and password go together"
                ));
            }
            resolved.insert(
                name.clone(),
                Registry {
                    upstream,
                    username: registry.username,
                    password: registry.password,
                    library: registry.library.unwrap_or(name == DOCKER_HUB),
                },
            );
        }
        if resolved.is_empty() {
            return Err("registries: name at least one".to_owned());
        }
        let default_registry = match written.default_registry {
            Some(name) if name.is_empty() || resolved.contains_key(&name) => name,
            Some(name) => {
                return Err(format!(
                    "default_registry {name:?} is not one of the registries"
                ));
            }
            None if resolved.contains_key(DOCKER_HUB) => DOCKER_HUB.to_owned(),
            None => String::new(),
        };
        Ok(Self {
            registries: resolved,
            default_registry,
            ttl: written.ttl.unwrap_or(HumanDuration(DEFAULT_TTL)),
            list_ttl: written.list_ttl.unwrap_or(HumanDuration(DEFAULT_LIST_TTL)),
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

    use super::OciConfig;

    fn parse(text: &str) -> Result<OciConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn the_empty_config_fronts_the_well_known_registries() {
        let config = parse("").unwrap();
        let names: Vec<&str> = config.registries.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "docker.io",
                "gcr.io",
                "ghcr.io",
                "quay.io",
                "registry.k8s.io"
            ]
        );
        let hub = &config.registries["docker.io"];
        assert_eq!(hub.upstream, "https://registry-1.docker.io");
        assert!(hub.library);
        assert!(!hub.authenticated());
        assert_eq!(config.registries["ghcr.io"].upstream, "https://ghcr.io");
        assert!(!config.registries["ghcr.io"].library);
        assert_eq!(config.default_registry, "docker.io");
        assert_eq!(config.ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.list_ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config, OciConfig::default());
    }

    #[test]
    fn registries_are_configured_by_name() {
        let config = parse(
            "default_registry = ''\n[registries.'registry.example.org:5000']\nupstream = 'http://10.0.0.5:5000/'\n[registries.'docker.io']\nusername = 'me'\npassword = 'dckr_pat_x'\n",
        )
        .unwrap();
        assert_eq!(config.registries.len(), 2);
        assert_eq!(
            config.registries["registry.example.org:5000"].upstream,
            "http://10.0.0.5:5000"
        );
        let hub = &config.registries["docker.io"];
        assert!(hub.authenticated());
        assert_eq!(hub.password.as_ref().unwrap().expose(), "dckr_pat_x");
        assert_eq!(config.default_registry, "");
        let config = parse("[registries.'ghcr.io']\n").unwrap();
        assert_eq!(config.default_registry, "", "no docker.io, no default");
    }

    #[test]
    fn bad_settings_are_refused() {
        for text in [
            "registries = {}",
            "[registries.'Docker.io']",
            "[registries.'ghcr.io/x']",
            "[registries.'ghcr.io']\nupstream = 'ghcr.io'",
            "[registries.'ghcr.io']\nupstream = 'https://ghcr.io/v2'",
            "[registries.'ghcr.io']\nupstream = 'https://u:p@ghcr.io'",
            "[registries.'ghcr.io']\nupstream = 'ftp://ghcr.io'",
            "[registries.'ghcr.io']\nusername = 'me'",
            "[registries.'ghcr.io']\nmirror = 'x'",
            "[registries.'ghcr.io']\n[registries.'ghcr.example']\nupstream = 'https://ghcr.io/'",
            "default_registry = 'quay.io'\n[registries.'ghcr.io']",
            "ttl = '10'",
            "upstream = 'https://ghcr.io'",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }

    #[test]
    fn the_printed_form_reads_back_the_same_without_secrets() {
        let config = parse(
            "ttl = '5m'\nlist_ttl = '1h'\nnegative_ttl = '30s'\n[registries.'docker.io']\nusername = 'me'\npassword = 'pw'\nlibrary = false\n[registries.'quay.io']\n",
        )
        .unwrap();
        let printed = toml::to_string(&config).unwrap();
        assert!(!printed.contains("pw"), "{printed}");
        let back = parse(&printed).unwrap();
        assert_eq!(back.registries["quay.io"], config.registries["quay.io"]);
        assert!(!back.registries["docker.io"].library);
        assert_eq!(back.ttl, config.ttl);
        let printed = toml::to_string(&OciConfig::default()).unwrap();
        assert_eq!(parse(&printed).unwrap(), OciConfig::default(), "{printed}");
    }
}
