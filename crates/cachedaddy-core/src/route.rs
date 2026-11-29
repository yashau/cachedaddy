//! The route table: which cache answers a Host and path (R16).

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use cachedaddy_api::{AuthScheme, CacheName, JobTokenValidator, Protocol};

use crate::net::{AddrPrefix, Host, PathPrefix};
use crate::settings::Fetch;

/// One cache as the router sees it: where it answers, who may use it, and its protocol.
pub struct Route {
    /// Its name.
    pub name: CacheName,
    /// Its protocol's `type` (`npm`, `oci`...), the `ecosystem` of its metrics.
    pub ecosystem: String,
    /// The hostnames it answers to; more than one are aliases.
    pub hosts: Vec<Host>,
    /// The path it answers under on those hosts.
    pub path_prefix: PathPrefix,
    /// Client address prefixes allowed, besides the listener's; empty allows all.
    pub allow: Vec<AddrPrefix>,
    /// The largest request body read, in bytes; larger gets 413.
    pub max_request_body: u64,
    /// The protocol plugin.
    pub protocol: Arc<dyn Protocol>,
    /// Its auth schemes; empty for anonymous access. A request passes when any allows it.
    pub auth: Vec<Arc<dyn AuthScheme>>,
    /// Client address prefixes whose requests without a credential are admitted as
    /// [`cachedaddy_api::Principal::ANONYMOUS`]; empty for none. Only with `auth`: a credential
    /// sent from them is still checked.
    pub anonymous_from: Vec<AddrPrefix>,
    /// Verifies the job tokens of its writes (the Actions cache); `None` refuses every write
    /// that carries a token, since tokens are never trusted unverified.
    pub validator: Option<Arc<dyn JobTokenValidator>>,
    /// How it talks to its upstreams.
    pub fetch: Fetch,
}

impl fmt::Debug for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Route")
            .field("name", &self.name)
            .field("ecosystem", &self.ecosystem)
            .field("hosts", &self.hosts)
            .field("path_prefix", &self.path_prefix)
            .field("allow", &self.allow)
            .field("max_request_body", &self.max_request_body)
            .field("auth", &self.auth.len())
            .field("anonymous_from", &self.anonymous_from)
            .field("fetch", &self.fetch)
            .finish_non_exhaustive()
    }
}

/// Every cache by host, each host's caches longest prefix first. Immutable: a reload builds a new
/// table and swaps it in whole.
#[derive(Debug, Default)]
pub struct RouteTable {
    by_host: HashMap<String, Vec<Arc<Route>>>,
    caches: usize,
}

impl RouteTable {
    /// Builds the table.
    ///
    /// # Errors
    ///
    /// If two caches claim one host and prefix; the configuration's validation already refuses
    /// that, so this is a bug guard.
    pub fn new(routes: Vec<Route>) -> Result<Self, String> {
        let mut by_host: HashMap<String, Vec<Arc<Route>>> = HashMap::new();
        let caches = routes.len();
        for route in routes {
            let route = Arc::new(route);
            for host in &route.hosts {
                let entries = by_host.entry(host.as_str().to_owned()).or_default();
                if let Some(other) = entries
                    .iter()
                    .find(|other| other.path_prefix == route.path_prefix)
                {
                    return Err(format!(
                        "{host}{} is both cache {} and cache {}",
                        route.path_prefix, other.name, route.name
                    ));
                }
                entries.push(Arc::clone(&route));
            }
        }
        for entries in by_host.values_mut() {
            entries.sort_by_key(|route| std::cmp::Reverse(route.path_prefix.as_str().len()));
        }
        Ok(Self { by_host, caches })
    }

    /// The cache for `host` (a name as [`host_name`] gives it) and `path`, and the path below its
    /// prefix.
    #[must_use]
    pub fn route<'p>(&self, host: &str, path: &'p str) -> Option<(&Arc<Route>, &'p str)> {
        self.by_host
            .get(host)?
            .iter()
            .find_map(|route| route.path_prefix.strip(path).map(|rest| (route, rest)))
    }

    /// The number of caches.
    #[must_use]
    pub fn len(&self) -> usize {
        self.caches
    }

    /// Whether there are no caches.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.caches == 0
    }
}

/// The host name in an authority or `Host` value: lowercase, without port, brackets or a
/// trailing dot. `None` if it is empty.
#[must_use]
pub fn host_name(authority: &str) -> Option<String> {
    let name = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once(']')?.0
    } else {
        match authority.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => authority,
        }
    };
    let name = name.strip_suffix('.').unwrap_or(name);
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::host_name;

    #[test]
    fn host_names_lose_port_brackets_case_and_trailing_dot() {
        assert_eq!(
            host_name("NPM.example.org:8080").as_deref(),
            Some("npm.example.org")
        );
        assert_eq!(
            host_name("npm.example.org.").as_deref(),
            Some("npm.example.org")
        );
        assert_eq!(
            host_name("[2001:DB8::1]:443").as_deref(),
            Some("2001:db8::1")
        );
        assert_eq!(host_name("192.0.2.1").as_deref(), Some("192.0.2.1"));
        assert_eq!(host_name(""), None);
        assert_eq!(host_name(":80"), None);
    }
}
