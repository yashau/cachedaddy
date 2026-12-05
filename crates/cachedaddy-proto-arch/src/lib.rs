//! The Arch Linux pacman repository protocol of cachedaddy (`type = "arch"`): a mirror by path of
//! any number of pacman repository trees (an Arch Linux mirror's, Arch Linux ARM's, a
//! derivative's or a vendor's), each under its own path below the cache, for pacman.
//!
//! - **Sync databases**, `<repo>.db` and `<repo>.files` (and the `.tar.*` names they link to), are
//!   mutable, fresh for `database_ttl` (2 minutes), then revalidated. They are served as upstream
//!   wrote them: a database signature still matches and pacman verifies it.
//! - **A database's detached signature**, `<repo>.db.sig` or `<repo>.files.sig`, is planned from
//!   the database the cache serves ([`Class::Dependent`]) and stored under that database's
//!   SHA-256: a signature is only ever served beside the database it was fetched with, never an
//!   older or newer one, also when upstream fails and the last good copies are served. Most
//!   repositories sign no database, so the signature is a 404, remembered for `negative_ttl`.
//! - **Packages**, `<name>-<version>-<release>-<arch>.pkg.tar.<ext>`, and their `.sig` files are
//!   immutable: a repository never publishes two contents under one file name (a rebuild bumps
//!   the release). A package is verified against the `%SHA256SUM%` its repository's database gives
//!   it, read from the `<repo>.db` beside it when the cache holds that database (pacman reads it
//!   before any package, so it nearly always does); else it is kept unverified, as pacman checks
//!   each package's checksum and signature itself.
//! - Anything outside a configured repository, or outside its `paths`, is 404 without asking
//!   upstream. Only GET and HEAD; a write is 405.
//!
//! A request whose host is one of the upstreams' hosts (a client whose `http_proxy` is the cache,
//! or a name pointed at the cache) is matched by the upstream's own path instead.

mod config;
pub mod db;
mod describe;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Checksum, ChecksumDocument, Class, Digest, Document, Error, Headers,
    Method, Plan, Request, Result, UpstreamRequest,
};
use cachedaddy_mirror::path;
use sha2::{Digest as _, Sha256};

pub use config::{ArchConfig, Repository};

/// The factory, registered as `type = "arch"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = ArchConfig;
    const TYPE: &'static str = "arch";

    fn build(&self, config: ArchConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Arch::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `arch` cache.
#[derive(Debug)]
pub struct Arch {
    config: ArchConfig,
}

/// A detached signature's suffix.
const SIG: &str = ".sig";

/// What a path below a repository is.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    /// A sync database.
    Database,
    /// A sync database's detached signature.
    Signature,
    /// A package, with its name.
    Package(String),
    /// A package's detached signature, with the package's name.
    PackageSignature(String),
    /// Anything else the allowlist admits: mutable, on its own.
    Other,
}

/// Whether a file name is a sync database: `<repo>.db`, `<repo>.files`, or the archive either
/// links to on a mirror, `<repo>.db.tar.<ext>` (`repo-add`'s compressions).
fn database(file: &str) -> bool {
    let named = |ext: &str| {
        file.strip_suffix(ext).is_some_and(|repo| !repo.is_empty())
            || file
                .split_once(&format!("{ext}.tar"))
                .is_some_and(|(repo, rest)| {
                    !repo.is_empty() && (rest.is_empty() || rest.starts_with('.'))
                })
    };
    named(".db") || named(".files")
}

/// A package's name from its file name, `<name>-<version>-<release>-<arch>.pkg.tar[.<ext>]`
/// (`makepkg`'s `PKGEXT`): the last three `-` separated fields are the version, release and
/// architecture, which never hold a `-`.
fn package_name(file: &str) -> Option<String> {
    let (stem, rest) = file.split_once(".pkg.tar")?;
    if !(rest.is_empty() || rest.starts_with('.')) {
        return None;
    }
    let mut fields = stem.rsplitn(4, '-');
    let (_arch, _release, _version) = (fields.next()?, fields.next()?, fields.next()?);
    let name = fields.next()?;
    (!name.is_empty()).then(|| name.to_owned())
}

fn kind(rest: &[String]) -> Kind {
    let base = rest[rest.len() - 1].as_str();
    if let Some(signed) = base.strip_suffix(SIG) {
        if database(signed) {
            return Kind::Signature;
        }
        return package_name(signed).map_or(Kind::Other, Kind::PackageSignature);
    }
    if database(base) {
        return Kind::Database;
    }
    package_name(base).map_or(Kind::Other, Kind::Package)
}

/// A request's place: its repository, the segments below it, and what it is.
struct Target<'a> {
    repository: &'a Repository,
    rest: Vec<String>,
    kind: Kind,
    /// All of the request path's segments, in normal form.
    segments: Vec<String>,
}

impl Arch {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: ArchConfig) -> Self {
        Self { config }
    }

    fn ttl(&self, repository: &Repository) -> Duration {
        repository
            .database_ttl
            .unwrap_or(self.config.database_ttl)
            .0
    }

    fn target(&self, request: &Request) -> Result<Target<'_>> {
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
        let rest = rest.to_vec();
        let kind = kind(&rest);
        Ok(Target {
            repository,
            rest,
            kind,
            segments,
        })
    }

    /// The plan for a target; for a database signature, keyed by the SHA-256 of the database it
    /// is served with.
    fn plan(&self, target: &Target<'_>, signed: Option<&Digest>) -> Plan {
        let repository = target.repository;
        let rest = &target.rest;
        let below = rest.join("/");
        let key = |path: &str| CacheKey::new(format!("{}/{path}", repository.path.as_str()));
        let mutable = Class::Mutable {
            ttl: self.ttl(repository),
        };
        let (class, key) = match (&target.kind, signed) {
            (Kind::Signature, None) => (Class::Dependent, key(&below)),
            (Kind::Signature, Some(signed)) => {
                let mut name = format!("{below}@sha256:");
                signed.push_hex(&mut name);
                (mutable, key(&name))
            }
            (Kind::Database | Kind::Other, _) => (mutable, key(&below)),
            (Kind::Package(_) | Kind::PackageSignature(_), _) => (Class::Immutable, key(&below)),
        };
        let name = repository.path.as_str().trim_start_matches('/');
        let group = match &target.kind {
            Kind::Package(package) | Kind::PackageSignature(package) => Some(if name.is_empty() {
                package.clone()
            } else {
                format!("{name}/{package}")
            }),
            _ => (!name.is_empty()).then(|| name.to_owned()),
        };
        let encoded: Vec<String> = rest.iter().map(|s| path::upstream(s)).collect();
        let encoded = encoded.join("/");
        Plan {
            key,
            class,
            upstreams: if class == Class::Dependent {
                Vec::new()
            } else {
                repository
                    .upstream
                    .0
                    .iter()
                    .map(|upstream| UpstreamRequest {
                        method: Method::Get,
                        url: format!("{}/{encoded}", upstream.as_str()),
                        headers: Headers::new(),
                    })
                    .collect()
            },
            expected_digest: None,
            rewrite: false,
            group,
            fresh_after: Vec::new(),
            stats_type: None,
        }
    }
}

fn read_only() -> Error {
    Error::Unsupported("an arch cache is read-only: it serves GET and HEAD".to_owned())
}

/// The path, below the cache's prefix, of a file `name` in the directory of the request's last
/// segment.
fn beside(segments: &[String], name: &str) -> String {
    let mut path = String::new();
    for segment in &segments[..segments.len() - 1] {
        path.push('/');
        path.push_str(segment);
    }
    path.push('/');
    path.push_str(name);
    path
}

impl cachedaddy_api::Protocol for Arch {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(&self.config, base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        let target = self.target(request)?;
        Ok(self.plan(&target, None))
    }

    /// A database signature's database, beside it.
    fn dependency(&self, request: &Request) -> Result<String> {
        let target = self.target(request)?;
        if target.kind != Kind::Signature {
            return Err(Error::NotFound);
        }
        let base = &target.segments[target.segments.len() - 1];
        let signed = base.strip_suffix(SIG).ok_or(Error::NotFound)?;
        Ok(beside(&target.segments, signed))
    }

    /// A database signature, keyed by the database the cache serves now: hashed here only when
    /// the cache holds the database in a coding.
    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        let digest = Digest::from_bytes(Sha256::digest(&dependency.body).into());
        self.resolve_digest(request, &digest)
    }

    /// A database signature is keyed by its database's digest alone.
    fn resolves_by_digest(&self, request: &Request) -> bool {
        let _ = request;
        true
    }

    /// A database signature, keyed by the digest of the database the cache serves now.
    fn resolve_digest(&self, request: &Request, dependency: &Digest) -> Result<Plan> {
        let target = self.target(request)?;
        if target.kind != Kind::Signature {
            return Err(Error::NotFound);
        }
        Ok(self.plan(&target, Some(dependency)))
    }

    /// For a package, the `<repo>.db` beside it, read only when the cache holds it. pacman asks
    /// for `<Server>/<repo>.db` and `<Server>/<file>`, so the database is in the package's own
    /// directory; its name is the repository's, which a path does not spell in one place
    /// (`<repo>/os/<arch>` on Arch Linux's mirrors, `<arch>/<repo>` on Arch Linux ARM's), so each
    /// directory above the package, nearest first, names a candidate, and the one cached is read.
    fn checksum_documents(&self, request: &Request, plan: &Plan) -> Vec<ChecksumDocument> {
        let _ = plan;
        let Ok(target) = self.target(request) else {
            return Vec::new();
        };
        if !matches!(target.kind, Kind::Package(_)) {
            return Vec::new();
        }
        let directories = &target.segments[..target.segments.len() - 1];
        let mut documents: Vec<ChecksumDocument> = Vec::new();
        for directory in directories.iter().rev() {
            let path = beside(&target.segments, &format!("{directory}.db"));
            if documents.iter().any(|document| document.path == path) {
                continue;
            }
            documents.push(ChecksumDocument {
                path,
                headers: Headers::new(),
                fetch: false,
            });
        }
        documents
    }

    /// The `%SHA256SUM%` the database gives the package's file name.
    fn document_checksums(
        &self,
        request: &Request,
        _source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        let Ok(target) = self.target(request) else {
            return Vec::new();
        };
        db::sha256(&document.body, &target.rest[target.rest.len() - 1])
            .into_iter()
            .collect()
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }
}

#[cfg(test)]
mod tests;
