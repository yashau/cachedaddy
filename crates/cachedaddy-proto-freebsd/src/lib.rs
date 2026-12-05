//! The FreeBSD pkg repository protocol of cachedaddy (`type = "freebsd"`): a read-only mirror by
//! path of any number of pkg repository trees (`pkg.FreeBSD.org`, a poudriere build's output, a
//! vendor's), each under its own path below the cache, for pkg 1.x and 2.x with
//! `mirror_type: "none"`.
//!
//! - **The catalogue** is mutable, fresh for `index_ttl` (2 minutes), then revalidated: a
//!   repository's `meta.conf` (or the older `meta.txz`), and the signed archives it names beside
//!   it (`data.pkg`, `packagesite.pkg`, `files.pkg`, or their `.tzst`, `.txz` spellings). Each
//!   archive carries its signature inside, so it is served exactly as upstream wrote it and pkg
//!   verifies it against its fingerprints or public key. An archive is fresh only while it was
//!   fetched at or after its repository's `meta.conf`: revalidating `meta.conf`, which every
//!   `pkg update` asks for first, revalidates the archives too, so a client never gets a
//!   catalogue older than the `meta.conf` it was served.
//! - **A package named by its hash** (`All/Hashed/<name>-<version>~<hash>.pkg`, or
//!   `Hashed/...` in a base repository), as `pkg repo --hash` writes them, is immutable: a
//!   rebuild gets another name.
//! - **A package named by its version alone** (`All/<name>-<version>.pkg`) is mutable: a
//!   rebuild after a dependency changed keeps its name, so it is revalidated (a conditional
//!   request) after its repository's `meta.conf` was, and never served from a build older than
//!   the catalogue a client read.
//! - **`Latest/`** (`pkg.pkg` and its `pkg.pkg.sig`, which the base system's bootstrap fetches)
//!   is mutable; a signature is fresh only while fetched at or after the file it signs.
//! - Nothing is verified by the cache: the catalogue names each package's digest only inside a
//!   compressed, signed archive, and pkg checks each package against it itself.
//! - Anything outside a configured repository, or outside its `paths`, is 404 without asking
//!   upstream. Only GET and HEAD; a write is 405.
//!
//! A request whose host is one of the upstreams' hosts (a client whose `HTTP_PROXY` is the
//! cache, or a name pointed at the cache) is matched by the upstream's own path instead.

mod config;
mod describe;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Class, Error, Headers, Method, Plan, Request, Result, UpstreamRequest,
};
use cachedaddy_mirror::path;

pub use config::{FreebsdConfig, Repository};

/// The factory, registered as `type = "freebsd"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = FreebsdConfig;
    const TYPE: &'static str = "freebsd";

    fn build(&self, config: FreebsdConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Freebsd::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `freebsd` cache.
#[derive(Debug)]
pub struct Freebsd {
    config: FreebsdConfig,
    /// Where `pkg.FreeBSD.org` redirects: its base repositories' CDN.
    storage_hosts: Vec<String>,
}

/// The project's own repository host, whose base repositories (`base_release_<n>`) answer with
/// a redirect to their CDN.
const PKG_FREEBSD_ORG: &str = "pkg.freebsd.org";

/// The hosts `pkg.FreeBSD.org` redirects to (`cloudfront.aws.pkgbase.freebsd.org`, 2026-12-05).
const STORAGE_HOSTS: [&str; 1] = ["*.pkgbase.freebsd.org"];

/// The file a repository's catalogue starts from: `pkg update` asks for it first.
const META: &str = "meta.conf";

/// The directories of a repository that hold packages and `Latest/`.
const PACKAGE_DIRS: [&str; 3] = ["All", "Hashed", "Latest"];

/// What a path below a tree is.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    /// `meta.conf` or `meta.txz`: a catalogue's start.
    Meta,
    /// A catalogue archive beside `meta.conf`; the segments of its repository's directory.
    Catalogue(usize),
    /// A package named by its hash, with its name.
    Hashed(String),
    /// A package named by its version alone, with its name; the segments of its repository.
    Package(String, usize),
    /// A file of `Latest/`; the file it signs, for a `.sig`.
    Latest(Option<String>),
    /// Anything else the allowlist admits: mutable.
    Other,
}

/// The extensions of a package file and of a catalogue archive, by `packing_format` (`pkg.pkg`
/// is a package as much as `data.pkg` is a catalogue).
const ARCHIVES: [&str; 6] = [".pkg", ".tzst", ".txz", ".tbz", ".tgz", ".tar"];

/// A package's name from its file name, `<name>-<version>[~<hash>].<ext>`: a pkg version never
/// holds a `-`, so the name ends at the last one.
fn package_name(file: &str) -> Option<String> {
    let stem = ARCHIVES
        .iter()
        .find_map(|extension| file.strip_suffix(extension))?;
    let stem = stem.split_once('~').map_or(stem, |(stem, _)| stem);
    let (name, version) = stem.rsplit_once('-')?;
    (!name.is_empty() && !version.is_empty()).then(|| name.to_owned())
}

fn kind(rest: &[String]) -> Kind {
    let file = rest[rest.len() - 1].as_str();
    let Some(at) = rest
        .iter()
        .position(|segment| PACKAGE_DIRS.contains(&segment.as_str()))
    else {
        if file == META || file == "meta.txz" {
            return Kind::Meta;
        }
        if ARCHIVES.iter().any(|extension| file.ends_with(extension)) {
            return Kind::Catalogue(rest.len() - 1);
        }
        return Kind::Other;
    };
    if rest[at] == "Latest" {
        return if rest.len() == at + 2 {
            Kind::Latest(file.strip_suffix(".sig").map(str::to_owned))
        } else {
            Kind::Other
        };
    }
    match package_name(file) {
        Some(name) if rest[at..].iter().any(|segment| segment == "Hashed") => Kind::Hashed(name),
        Some(name) => Kind::Package(name, at),
        None => Kind::Other,
    }
}

impl Freebsd {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: FreebsdConfig) -> Self {
        Self {
            config,
            storage_hosts: STORAGE_HOSTS.iter().map(|&host| host.to_owned()).collect(),
        }
    }

    fn ttl(&self, repository: &Repository) -> Duration {
        repository.index_ttl.unwrap_or(self.config.index_ttl).0
    }
}

fn read_only() -> Error {
    Error::Unsupported("a freebsd cache is read-only: it serves GET and HEAD".to_owned())
}

/// The host of an absolute URL, as written.
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host)
}

impl cachedaddy_api::Protocol for Freebsd {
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
        let key = |below: &[String], file: &str| {
            let mut path = below.to_vec();
            path.push(file.to_owned());
            CacheKey::new(format!("{}/{}", repository.path.as_str(), path.join("/")))
        };
        let kind = kind(rest);
        let mutable = Class::Mutable {
            ttl: self.ttl(repository),
        };
        let (class, fresh_after) = match &kind {
            Kind::Hashed(_) => (Class::Immutable, Vec::new()),
            Kind::Catalogue(depth) | Kind::Package(_, depth) => {
                (mutable, vec![key(&rest[..*depth], META)])
            }
            Kind::Latest(Some(signed)) => (mutable, vec![key(&rest[..rest.len() - 1], signed)]),
            Kind::Meta | Kind::Latest(None) | Kind::Other => (mutable, Vec::new()),
        };
        let name = repository.path.as_str().trim_start_matches('/');
        let group = match kind {
            Kind::Hashed(package) | Kind::Package(package, _) => Some(if name.is_empty() {
                package
            } else {
                format!("{name}/{package}")
            }),
            _ => (!name.is_empty()).then(|| name.to_owned()),
        };
        let encoded: Vec<String> = rest.iter().map(|s| path::upstream(s)).collect();
        let encoded = encoded.join("/");
        Ok(Plan {
            key: key(&rest[..rest.len() - 1], &rest[rest.len() - 1]),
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
            fresh_after,
            stats_type: None,
        })
    }

    fn redirect_hosts(&self, upstream: &UpstreamRequest) -> &[String] {
        if host(&upstream.url).eq_ignore_ascii_case(PKG_FREEBSD_ORG) {
            &self.storage_hosts
        } else {
            &[]
        }
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }
}

#[cfg(test)]
mod tests;
