//! The Alpine apk repository protocol of cachedaddy (`type = "apk"`): a mirror by path of any
//! number of apk repository trees (Alpine Linux's, `postmarketOS`', a vendor's), each under its own
//! path below the cache, for apk-tools 2 and 3.
//!
//! - **`APKINDEX.tar.gz`** is mutable, fresh for `index_ttl` (2 minutes), then revalidated. It
//!   carries its signature inside (a signed tar segment), so it is served exactly as upstream
//!   wrote it and apk verifies it against its keys (`/etc/apk/keys`). `Packages.adb`, apk-tools
//!   3's own index format, is treated the same.
//! - **`.apk` packages** are immutable: Alpine never publishes two contents under one name,
//!   version and release (a rebuild bumps the release, `-r<n>`). They are not verified by the
//!   cache: the index's `C:` checksum covers only a package's control segment, not the file, so
//!   no index names a digest of the file the cache could check. apk checks the control
//!   segment's checksum against the index, and the package's signature, itself.
//! - Anything outside a configured repository, or outside its `paths`, is 404 without asking
//!   upstream. Only GET and HEAD; a write is 405.
//!
//! A request whose host is one of the upstreams' hosts (a client whose `http_proxy` is the cache,
//! or a name pointed at the cache) is matched by the upstream's own path instead.

mod config;
mod describe;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Class, Error, Headers, Method, Plan, Request, Result, UpstreamRequest,
};
use cachedaddy_mirror::path;

pub use config::{ApkConfig, Repository};

/// The factory, registered as `type = "apk"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = ApkConfig;
    const TYPE: &'static str = "apk";

    fn build(&self, config: ApkConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Apk::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `apk` cache.
#[derive(Debug)]
pub struct Apk {
    config: ApkConfig,
}

/// The index file names of apk-tools 2 and 3.
const INDEXES: [&str; 2] = ["APKINDEX.tar.gz", "Packages.adb"];

/// What a path below a repository is.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    /// An index.
    Index,
    /// A package, with its name.
    Package(String),
    /// Anything else the allowlist admits: mutable.
    Other,
}

/// A package's name from its file name, `<name>-<version>.apk`: the name ends at the last `-`
/// followed by a digit, which is how apk splits a `name-version` (`apk-package(5)`; the version
/// may end in a build release, `-r<n>`).
fn package_name(file: &str) -> Option<String> {
    let stem = file.strip_suffix(".apk")?;
    let split = stem
        .rmatch_indices('-')
        .map(|(at, _)| at)
        .find(|&at| stem[at + 1..].starts_with(|c: char| c.is_ascii_digit()))?;
    let name = &stem[..split];
    (!name.is_empty()).then(|| name.to_owned())
}

fn kind(rest: &[String]) -> Kind {
    let base = rest[rest.len() - 1].as_str();
    if INDEXES.contains(&base) {
        return Kind::Index;
    }
    package_name(base).map_or(Kind::Other, Kind::Package)
}

impl Apk {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: ApkConfig) -> Self {
        Self { config }
    }

    fn ttl(&self, repository: &Repository) -> Duration {
        repository.index_ttl.unwrap_or(self.config.index_ttl).0
    }
}

fn read_only() -> Error {
    Error::Unsupported("an apk cache is read-only: it serves GET and HEAD".to_owned())
}

impl cachedaddy_api::Protocol for Apk {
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
        if rest.is_empty() || directory || !repository.allows(rest) {
            return Err(Error::NotFound);
        }
        let kind = kind(rest);
        let class = match kind {
            Kind::Package(_) => Class::Immutable,
            Kind::Index | Kind::Other => Class::Mutable {
                ttl: self.ttl(repository),
            },
        };
        let name = repository.path.as_str().trim_start_matches('/');
        let group = match kind {
            Kind::Package(package) => Some(if name.is_empty() {
                package
            } else {
                format!("{name}/{package}")
            }),
            _ => (!name.is_empty()).then(|| name.to_owned()),
        };
        let encoded: Vec<String> = rest.iter().map(|s| path::upstream(s)).collect();
        let encoded = encoded.join("/");
        Ok(Plan {
            key: CacheKey::new(format!("{}/{}", repository.path.as_str(), rest.join("/"))),
            class,
            upstreams: repository
                .upstream
                .0
                .iter()
                .map(|upstream| UpstreamRequest {
                    method: Method::Get,
                    url: format!("{}/{encoded}", upstream.as_str()),
                    headers: Headers::new(),
                })
                .collect(),
            expected_digest: None,
            rewrite: false,
            group,
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }
}

#[cfg(test)]
mod tests;
