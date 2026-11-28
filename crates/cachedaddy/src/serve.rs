//! From a loaded configuration and its built plugins to what the core serves.

use std::sync::Arc;

use cachedaddy_api::{CacheName, Protocol};
use cachedaddy_core::{Route, RouteTable, Spec};

use crate::config::Config;

/// The route table for `config`'s caches, each with its built protocol.
///
/// # Errors
///
/// If a cache has no built protocol, or two caches claim one host and prefix; loading
/// validates both, so either is a bug.
pub fn routes(
    config: &Config,
    protocols: &[(CacheName, Arc<dyn Protocol>)],
) -> Result<RouteTable, String> {
    let mut routes = Vec::new();
    for cache in &config.cache {
        let common = &cache.common;
        let protocol = protocols
            .iter()
            .find(|(name, _)| *name == common.name)
            .map(|(_, protocol)| Arc::clone(protocol))
            .ok_or_else(|| format!("cache {} was not built", common.name))?;
        routes.push(Route {
            name: common.name.clone(),
            ecosystem: common.type_name.clone(),
            hosts: common.hosts.clone(),
            path_prefix: common.path_prefix.clone(),
            allow: common.allow.clone(),
            max_request_body: common.max_request_body.0,
            protocol,
            // No auth scheme plugin exists yet, so the configuration names none.
            auth: Vec::new(),
        });
    }
    RouteTable::new(routes)
}

/// What the core serves for `config`.
///
/// # Errors
///
/// As [`routes`].
pub fn spec(config: &Config, protocols: &[(CacheName, Arc<dyn Protocol>)]) -> Result<Spec, String> {
    Ok(Spec {
        listeners: config.listener.clone(),
        admin: config.admin.clone(),
        routes: routes(config, protocols)?,
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::routes;
    use crate::config::{self, build_caches};
    use crate::dummy;

    #[test]
    fn every_cache_is_routed_by_each_of_its_hosts() {
        let text = r#"
            [[cache]]
            name = "npm"
            type = "dummy"
            hosts = ["npm.example.org", "npm.old.example.org"]
            max_request_body = "4KiB"

            [[cache]]
            name = "pypi"
            type = "dummy"
            hosts = ["cache.example.org"]
            path_prefix = "/pypi"

            [blob]
            type = "dummy"

            [metadata]
            type = "dummy"
        "#;
        let loaded =
            config::parse(text, Vec::<(OsString, OsString)>::new(), &dummy::registry()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let protocols = runtime
            .block_on(build_caches(loaded.plugins.caches))
            .unwrap();
        let table = routes(&loaded.config, &protocols).unwrap();
        assert_eq!(table.len(), 2);
        let (npm, rest) = table.route("npm.old.example.org", "/lodash").unwrap();
        assert_eq!((npm.name.as_str(), rest), ("npm", "/lodash"));
        assert_eq!(npm.max_request_body, 4096);
        assert_eq!(npm.ecosystem, "dummy");
        let (pypi, rest) = table.route("cache.example.org", "/pypi/simple/").unwrap();
        assert_eq!((pypi.name.as_str(), rest), ("pypi", "/simple/"));
        assert_eq!(pypi.max_request_body, 1 << 20);
        assert!(table.route("cache.example.org", "/npm").is_none());
    }
}
