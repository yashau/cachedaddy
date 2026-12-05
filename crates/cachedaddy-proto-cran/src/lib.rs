//! The CRAN protocol of cachedaddy (`type = "cran"`): a mirror by path of any number of R
//! package repositories in CRAN's layout (CRAN, Bioconductor, a company's own), each under its
//! own path below the cache, for R's `install.packages` and every tool that reads the same
//! repositories.
//!
//! - **Indexes** (`PACKAGES`, `PACKAGES.gz`, `PACKAGES.rds` of every package directory, and
//!   `src/contrib/Meta/*.rds`) are mutable, fresh for `index_ttl` (5 minutes), then revalidated.
//! - **Source packages** (`src/contrib/<name>_<version>.tar.gz`) are immutable: a repository
//!   never publishes two files under one name and version. Once a newer version is out, the
//!   older one moves to `src/contrib/Archive/<name>/`, so an index a few minutes old (the
//!   cache's, or the one R keeps for its session) may name a file that has just moved: the
//!   cache asks the archive next, and the client gets the same bytes. A request for the
//!   archived path asks the archive first and `src/contrib` next. Both paths are one entry.
//!   A repository whose versions are rebuilt under the same name sets `package_ttl`.
//! - **Binary packages** (`bin/.../contrib/<R version>/<name>_<version>.zip`, `.tgz`) are
//!   revalidated after `binary_ttl` (a day): a repository may rebuild a binary under the same
//!   name and version.
//! - Nothing is verified by the cache: the indexes name only an MD5 of each package (R does not
//!   check it either).
//! - Anything outside the layout (`web/`, R's own installers, directory listings) is 404 without
//!   asking upstream. Only GET and HEAD; a write is 405.
//!
//! A request whose host is one of the upstreams' hosts (a client whose `http_proxy` is the cache,
//! or a name pointed at the cache) is matched by the upstream's own path instead.

mod config;
mod describe;
mod layout;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Class, Error, Headers, Method, Plan, Request, Result, UpstreamRequest,
};
use cachedaddy_mirror::path;

pub use config::{CranConfig, Repository};
use layout::Kind;

/// The factory, registered as `type = "cran"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = CranConfig;
    const TYPE: &'static str = "cran";

    fn build(&self, config: CranConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Cran::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `cran` cache.
#[derive(Debug)]
pub struct Cran {
    config: CranConfig,
}

impl Cran {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: CranConfig) -> Self {
        Self { config }
    }

    fn class(&self, repository: &Repository, kind: &Kind) -> Class {
        let ttl = match kind {
            Kind::Index => repository.index_ttl.unwrap_or(self.config.index_ttl),
            Kind::Binary(_) => repository.binary_ttl.unwrap_or(self.config.binary_ttl),
            Kind::Source(_) | Kind::Archived(_) => match repository.package_ttl {
                Some(ttl) => ttl,
                None => return Class::Immutable,
            },
        };
        Class::Mutable { ttl: ttl.0 }
    }
}

fn read_only() -> Error {
    Error::Unsupported("a cran cache is read-only: it serves GET and HEAD".to_owned())
}

/// The requests of `path` (below the repository) to each of the repository's upstreams.
fn requests(repository: &Repository, path: &[String]) -> impl Iterator<Item = UpstreamRequest> {
    let encoded: Vec<String> = path.iter().map(|s| path::upstream(s)).collect();
    let encoded = encoded.join("/");
    repository
        .upstream
        .0
        .iter()
        .map(move |upstream| UpstreamRequest {
            method: Method::Get,
            url: format!("{}/{encoded}", upstream.as_str()),
            headers: Headers::new(),
        })
}

impl cachedaddy_api::Protocol for Cran {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(&self.config, base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(read_only());
        }
        let (segments, directory) = path::normalise(&request.path)?;
        let (repository, rest) =
            cachedaddy_mirror::find(&self.config.repositories, &request.base_url, &segments)
                .ok_or(Error::NotFound)?;
        if rest.is_empty() || directory {
            return Err(Error::NotFound);
        }
        let kind = layout::kind(rest).ok_or(Error::NotFound)?;
        let class = self.class(repository, &kind);
        let name = repository.path.as_str().trim_start_matches('/');
        let grouped = |package: &str| {
            Some(if name.is_empty() {
                package.to_owned()
            } else {
                format!("{name}/{package}")
            })
        };
        let (key, upstreams, group): (Vec<String>, Vec<UpstreamRequest>, _) = match &kind {
            Kind::Index => (
                rest.to_vec(),
                requests(repository, rest).collect(),
                (!name.is_empty()).then(|| name.to_owned()),
            ),
            Kind::Binary(package) => (
                rest.to_vec(),
                requests(repository, rest).collect(),
                grouped(package),
            ),
            // One entry for both paths, and the other path asked when this one is missing.
            Kind::Source(package) | Kind::Archived(package) => {
                let current = package.current(rest);
                let archived = package.archived(rest);
                let (first, then) = if matches!(kind, Kind::Source(_)) {
                    (&current, &archived)
                } else {
                    (&archived, &current)
                };
                (
                    archived.clone(),
                    requests(repository, first)
                        .chain(requests(repository, then))
                        .collect(),
                    grouped(&package.name),
                )
            }
        };
        Ok(Plan {
            key: CacheKey::new(format!("{}/{}", repository.path.as_str(), key.join("/"))),
            class,
            upstreams,
            expected_digest: None,
            rewrite: false,
            group,
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    /// Every upstream's 404 moves on: to the archive for a source package superseded since its
    /// index was read, and to the next mirror for a file one mirror has not synced yet.
    fn missing_tries_next(&self, _upstream: &UpstreamRequest) -> bool {
        true
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }
}

#[cfg(test)]
mod tests;
