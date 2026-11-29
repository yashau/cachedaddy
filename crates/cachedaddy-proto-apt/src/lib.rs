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
//! - Anything outside a configured repository, or outside its `paths`, is 404 without asking
//!   upstream. Only GET and HEAD; a write is 405.
//!
//! A request whose host is one of the repositories' upstream hosts (apt's
//! `Acquire::http::Proxy`, which sends `GET http://archive.ubuntu.com/ubuntu/...`, or a name
//! pointed at the cache) is matched by the upstream's own path instead, so the cache also works
//! as a proxy for exactly the configured repositories, and nothing else.

mod config;
mod path;
mod pattern;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Class, Digest, Error, Headers, Method, Plan, Request, Result,
    UpstreamRequest,
};

pub use config::{AptConfig, RepoPath, Repository, Upstream, Upstreams};
pub use pattern::Pattern;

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

    /// The repository a request is for, and the segments below it. A request naming one of the
    /// upstreams' hosts (a proxy request) is matched against those upstreams' paths and nothing
    /// else; any other against the repositories' own paths. The longest match wins.
    fn find<'a>(
        &self,
        base_url: &str,
        segments: &'a [String],
    ) -> Option<(&Repository, &'a [String])> {
        if let Some(found) = self.proxied(base_url, segments) {
            return found;
        }
        self.config
            .repositories
            .iter()
            .filter(|repository| segments.starts_with(repository.path.segments()))
            .max_by_key(|repository| repository.path.segments().len())
            .map(|repository| (repository, &segments[repository.path.segments().len()..]))
    }

    /// `Some` if the base URL is one of the upstreams' hosts: then the match by that upstream's
    /// path, if any.
    #[expect(
        clippy::option_option,
        reason = "not a proxy request, or a proxy request's match"
    )]
    fn proxied<'a>(
        &self,
        base_url: &str,
        segments: &'a [String],
    ) -> Option<Option<(&Repository, &'a [String])>> {
        let (default, rest) = if let Some(rest) = base_url.strip_prefix("https://") {
            (443, rest)
        } else {
            (80, base_url.strip_prefix("http://")?)
        };
        // A cache below a path prefix is reached by its own name, never as a proxy.
        if rest.contains('/') {
            return None;
        }
        let mut named = false;
        let mut best: Option<(&Repository, usize)> = None;
        for repository in &self.config.repositories {
            for upstream in &repository.upstream.0 {
                if !upstream.is_host(rest, default) {
                    continue;
                }
                named = true;
                let len = upstream.segments().len();
                if segments.starts_with(upstream.segments()) && best.is_none_or(|(_, l)| len > l) {
                    best = Some((repository, len));
                }
            }
        }
        named.then(|| best.map(|(repository, len)| (repository, &segments[len..])))
    }

    fn ttl(&self, repository: &Repository) -> Duration {
        repository.release_ttl.unwrap_or(self.config.release_ttl).0
    }
}

fn read_only() -> Error {
    Error::Unsupported("an apt cache is read-only: it serves GET and HEAD".to_owned())
}

impl cachedaddy_api::Protocol for Apt {
    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(read_only());
        }
        let (segments, directory) = path::normalise(&request.path)?;
        let (repository, rest) = self
            .find(&request.base_url, &segments)
            .ok_or(Error::NotFound)?;
        if rest.is_empty() || directory || !repository.allows(rest) {
            return Err(Error::NotFound);
        }
        let below = rest.join("/");
        let key = |path: &str| CacheKey::new(format!("{}/{path}", repository.path.as_str()));
        let mutable = Class::Mutable {
            ttl: self.ttl(repository),
        };
        let (class, expected_digest, after) = match kind(rest)? {
            Kind::Release { after } | Kind::Index { after } => (mutable, None, after),
            Kind::ByHash(digest) => (Class::Immutable, digest, Vec::new()),
            Kind::Package => (Class::Immutable, None, Vec::new()),
            Kind::Other => (mutable, None, Vec::new()),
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
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }
}

#[cfg(test)]
mod tests;
