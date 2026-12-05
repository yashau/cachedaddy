//! The apt repository protocol of cachedaddy (`type = "apt"`, R2): a mirror by path of any
//! number of Debian-format repositories (the Ubuntu and Debian archives, their security
//! archives, third-party repositories), each under its own path below the cache.
//!
//! - **`InRelease`, `Release`, `Release.gpg`** are mutable, fresh for `release_ttl` (2 minutes),
//!   then revalidated. They are served as upstream signed them: the cache never re-signs, so apt
//!   verifies the archive's own signature end to end (apt-secure).
//! - **`by-hash/<hash>/<digest>`** paths are immutable, and a `SHA256` one is verified against the
//!   digest it names before it is stored.
//! - **Index files by name** (`Packages`, `Sources`, `Contents-*`, `Translation-*`, every
//!   compressed form, anything else under `dists/<suite>/`) are mutable like the `InRelease`, and
//!   fresh only while they were fetched at or after their suite's `InRelease` (and `Release`):
//!   revalidating the release file revalidates its indexes, so the cache never hands out an
//!   index older than the release file it serves (apt's "Hash Sum mismatch").
//! - **`pool/`** files (`.deb`, `.dsc`, `.tar.*`, everything there) are immutable: an archive
//!   never publishes two contents under one name and version.
//! - **Extra files** (`extra_files`, by default `*.asc`, `*.gpg`, `*.key` and `gpg` at the
//!   repository's root): the signing keys a repository publishes beside its archive, which image
//!   builds fetch before `apt update`. Mutable, fresh for `key_ttl` (an hour), then revalidated,
//!   and passed through unchanged from the repository's own upstream: the same trust as fetching
//!   them there. They never widen the archive layout: a release file, an index or a package
//!   outside `paths` is still 404.
//! - Anything outside a configured repository, or outside its `paths` and `extra_files`, is 404
//!   without asking upstream. Only GET and HEAD; a write is 405.
//!
//! A request whose host is one of the repositories' upstream hosts (apt's
//! `Acquire::http::Proxy`, which sends `GET http://archive.ubuntu.com/ubuntu/...`, or a name
//! pointed at the cache) is matched by the upstream's own path instead, so the cache also works
//! as a proxy for exactly the configured repositories, and nothing else.

mod config;
mod describe;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Class, Digest, Error, Headers, Method, Plan, Request, Result,
    UpstreamRequest,
};

use cachedaddy_mirror::path;
pub use cachedaddy_mirror::{Pattern, RepoPath, Upstream, Upstreams};
pub use config::{AptConfig, Repository};

/// The factory, registered as `type = "apt"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = AptConfig;
    const TYPE: &'static str = "apt";

    fn build(&self, config: AptConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Apt::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `apt` cache.
#[derive(Debug)]
pub struct Apt {
    config: AptConfig,
}

/// What a path below a repository is.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    /// `InRelease`, `Release`; `Release.gpg` is bound to its `Release`.
    Release { after: Vec<String> },
    /// A `by-hash` path, with its digest when it is a SHA-256.
    ByHash(Option<Digest>),
    /// An index file by name, bound to its suite's release files.
    Index { after: Vec<String> },
    /// A package or source file: immutable.
    Package,
    /// Anything else the allowlist admits: mutable, on its own.
    Other,
    /// One of the repository's `extra_files` (a signing key): mutable, fresh for `key_ttl`.
    Extra,
}

/// The digest length, in hex, of each hash apt names `by-hash` directories after (the release
/// file's field names).
const BY_HASH: [(&str, usize); 4] = [
    ("MD5Sum", 32),
    ("SHA1", 40),
    ("SHA256", 64),
    ("SHA512", 128),
];

/// Basenames (before any compression extension) of the index files a flat repository has beside
/// its release file.
const FLAT_INDEXES: [&str; 5] = ["Packages", "Sources", "Translation-", "Contents-", "Index"];

/// Suffixes of package and source files, immutable wherever a repository keeps them.
const PACKAGE_SUFFIXES: [&str; 7] = [
    ".deb",
    ".udeb",
    ".ddeb",
    ".dsc",
    ".changes",
    ".buildinfo",
    ".diff.gz",
];

/// What follows a name's last `.`, compared exactly: archive names are case-sensitive.
fn extension(name: &str) -> Option<&str> {
    name.rsplit_once('.').map(|(_, extension)| extension)
}

/// The package and version a binary package's or a source package's file name carries:
/// `<name>_<version>_<arch>.deb` (also `.udeb` and `.ddeb`), `<source>_<version>.dsc` (Debian
/// Policy 4.5.1 and dpkg-name). The version has no epoch: file names leave it out.
fn package_file(name: &str) -> Option<(String, String)> {
    let stem = [".deb", ".udeb", ".ddeb"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix));
    if let Some(stem) = stem {
        let mut parts = stem.split('_');
        let (package, version, _arch) = (parts.next()?, parts.next()?, parts.next()?);
        return (parts.next().is_none() && !package.is_empty() && !version.is_empty())
            .then(|| (package.to_owned(), version.to_owned()));
    }
    let (package, version) = name.strip_suffix(".dsc")?.split_once('_')?;
    (!package.is_empty() && !version.is_empty() && !version.contains('_'))
        .then(|| (package.to_owned(), version.to_owned()))
}

fn kind(rest: &[String]) -> Result<Kind> {
    let n = rest.len();
    let base = rest[n - 1].as_str();
    let dir = |file: &str| {
        let mut parts: Vec<&str> = rest[..n - 1].iter().map(String::as_str).collect();
        parts.push(file);
        parts.join("/")
    };
    if n >= 3 && rest[n - 3] == "by-hash" {
        let hash = rest[n - 2].as_str();
        let (_, len) = BY_HASH
            .iter()
            .find(|(name, _)| *name == hash)
            .ok_or(Error::NotFound)?;
        if base.len() != *len || !base.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::NotFound);
        }
        let digest = if hash == "SHA256" {
            Some(base.parse()?)
        } else {
            None
        };
        return Ok(Kind::ByHash(digest));
    }
    match base {
        "InRelease" | "Release" => return Ok(Kind::Release { after: Vec::new() }),
        "Release.gpg" => {
            return Ok(Kind::Release {
                after: vec![dir("Release")],
            });
        }
        _ => {}
    }
    if rest[0] == "pool" {
        return Ok(Kind::Package);
    }
    if rest[0] == "dists" && n >= 3 {
        // pdiff patches have names of their own (`Packages.diff/T-<time>-F-<time>.gz`), never
        // rewritten; the `Index` beside them is an index.
        if extension(&rest[n - 2]) == Some("diff") && base != "Index" {
            return Ok(Kind::Package);
        }
        let suite = format!("dists/{}", rest[1]);
        return Ok(Kind::Index {
            after: vec![format!("{suite}/InRelease"), format!("{suite}/Release")],
        });
    }
    if FLAT_INDEXES.iter().any(|name| base.starts_with(name)) {
        return Ok(Kind::Index {
            after: vec![dir("InRelease"), dir("Release")],
        });
    }
    if PACKAGE_SUFFIXES.iter().any(|suffix| base.ends_with(suffix))
        || base.contains(".tar.")
        || extension(base) == Some("tar")
    {
        return Ok(Kind::Package);
    }
    Ok(Kind::Other)
}

impl Apt {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: AptConfig) -> Self {
        Self { config }
    }

    fn ttl(&self, repository: &Repository) -> Duration {
        repository.release_ttl.unwrap_or(self.config.release_ttl).0
    }
}

fn read_only() -> Error {
    Error::Unsupported("an apt cache is read-only: it serves GET and HEAD".to_owned())
}

impl cachedaddy_api::Protocol for Apt {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(&self.config, base)
    }

    /// A package file in `pool/` (a `.deb`, `.udeb`, `.ddeb` or `.dsc`) is that version of its
    /// package (the source package's, for a `.dsc`). The signed indexes that list it are never
    /// changed; clients pinning a denied version are refused its download.
    fn artefact_version(&self, request: &Request, _plan: &Plan) -> Option<(String, String)> {
        let (segments, _) = path::normalise(&request.path).ok()?;
        let (_, rest) =
            cachedaddy_mirror::find(&self.config.repositories, &request.base_url, &segments)?;
        if rest.first().map(String::as_str) != Some("pool") {
            return None;
        }
        package_file(rest.last()?)
    }

    /// Debian versions as file names spell them: without an epoch (`1:2.30-1` is `2.30-1`).
    fn version_name(&self, version: &str) -> String {
        let version = version.trim();
        match version.split_once(':') {
            Some((epoch, rest))
                if !epoch.is_empty() && epoch.bytes().all(|b| b.is_ascii_digit()) =>
            {
                rest.to_owned()
            }
            _ => version.to_owned(),
        }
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
        // The archive layout keeps its own classes; `extra_files` only admit what it does not
        // name, so they never let in a release file, an index or a package outside `paths`.
        let kind = match (kind(rest)?, repository.allows(rest)) {
            (Kind::Other, _) if repository.extra(rest) => Kind::Extra,
            (kind, true) => kind,
            (_, false) => return Err(Error::NotFound),
        };
        let below = rest.join("/");
        let key = |path: &str| CacheKey::new(format!("{}/{path}", repository.path.as_str()));
        let mutable = Class::Mutable {
            ttl: self.ttl(repository),
        };
        let (class, expected_digest, after) = match kind {
            Kind::Release { after } | Kind::Index { after } => (mutable, None, after),
            Kind::ByHash(digest) => (Class::Immutable, digest, Vec::new()),
            Kind::Package => (Class::Immutable, None, Vec::new()),
            Kind::Other => (mutable, None, Vec::new()),
            Kind::Extra => (
                Class::Mutable {
                    ttl: self.config.key_ttl.0,
                },
                None,
                Vec::new(),
            ),
        };
        let encoded: Vec<String> = rest.iter().map(|s| path::upstream(s)).collect();
        let encoded = encoded.join("/");
        let name = repository.path.as_str().trim_start_matches('/');
        // A pool file counts under its source package: `pool/<component>/<prefix>/<source>/`.
        let group = match rest {
            [pool, _, _, source, _, ..] if pool == "pool" => Some(if name.is_empty() {
                source.clone()
            } else {
                format!("{name}/{source}")
            }),
            _ => (!name.is_empty()).then(|| name.to_owned()),
        };
        Ok(Plan {
            key: key(&below),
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
            expected_digest,
            rewrite: false,
            group,
            fresh_after: after.iter().map(|path| key(path)).collect(),
            stats_type: None,
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }
}

#[cfg(test)]
mod tests;
