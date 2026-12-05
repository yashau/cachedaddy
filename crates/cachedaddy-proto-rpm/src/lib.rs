//! The RPM repository protocol of cachedaddy (`type = "rpm"`): a mirror by path of any number of
//! RPM (`rpm-md`) repository trees (Fedora, EPEL, Rocky Linux, `AlmaLinux`, `CentOS` Stream,
//! `openSUSE`, vendors' repositories such as Docker's), each under its own path below the cache,
//! for dnf, yum and zypper.
//!
//! - **`repodata/repomd.xml`** is mutable, fresh for `metadata_ttl` (2 minutes), then
//!   revalidated. It is served as upstream wrote it: the cache never rewrites it, so a detached
//!   signature still matches and the client verifies it (dnf's `repo_gpgcheck`).
//! - **`repodata/repomd.xml.asc`**, the detached signature of `repomd.xml`, is planned from the
//!   `repomd.xml` the cache serves ([`Class::Dependent`]) and stored under that document's
//!   SHA-256: a signature is only ever served beside the `repomd.xml` it was fetched with, never
//!   an older or newer one, also when upstream fails and the last good copies are served.
//! - **`repodata/<checksum>-<name>`** files (`createrepo_c`'s `--unique-md-filenames`, the
//!   default: `primary`, `filelists`, `other`, `comps`, `updateinfo`, `modules`, their `.zck`
//!   forms) are immutable. Every `repodata/` file but `repomd.xml`, its signature and key is
//!   verified against the checksum `repomd.xml` gives it, when `repomd.xml` lists it.
//! - **`repodata/` files by a plain name** (a repository made without unique names) are mutable
//!   like `repomd.xml`, and fresh only while they were fetched at or after it, so the cache never
//!   serves one older than the `repomd.xml` it serves.
//! - **`.rpm` and `.drpm`** packages are immutable: a repository never publishes two contents
//!   under one name, version, release and architecture. They are not verified by the cache: their
//!   checksums are in `primary.xml`, tens of megabytes compressed and hundreds uncompressed, which
//!   would have to be read for every package. dnf checks each package against `primary.xml`'s
//!   checksum, and its signature (`gpgcheck`), itself.
//! - Anything outside a configured repository, or outside its `paths`, is 404 without asking
//!   upstream. Only GET and HEAD; a write is 405.
//!
//! A request whose host is one of the upstreams' hosts (a client whose `proxy=` is the cache, or
//! a name pointed at the cache) is matched by the upstream's own path instead.

mod config;
mod describe;
mod repomd;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Checksum, ChecksumDocument, Class, Digest, Document, Error, Headers,
    Method, Plan, Request, Result, UpstreamRequest,
};
use cachedaddy_mirror::path;
use sha2::{Digest as _, Sha256};

pub use config::{Repository, RpmConfig};

/// The factory, registered as `type = "rpm"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = RpmConfig;
    const TYPE: &'static str = "rpm";

    fn build(&self, config: RpmConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Rpm::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `rpm` cache.
#[derive(Debug)]
pub struct Rpm {
    config: RpmConfig,
}

/// The metadata directory of every repository.
const REPODATA: &str = "repodata";
/// Its index.
const REPOMD: &str = "repomd.xml";
/// The index's detached signature (ASCII-armoured `OpenPGP`).
const SIGNATURE: &str = "repomd.xml.asc";
/// The public key some repositories publish beside it (openSUSE's).
const KEY: &str = "repomd.xml.key";

/// What a path below a repository is.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    /// `repodata/repomd.xml`.
    Index,
    /// `repodata/repomd.xml.asc`.
    Signature,
    /// A `repodata/` file named by its checksum.
    Named,
    /// Any other `repodata/` file but the key: bound to `repomd.xml`.
    Metadata,
    /// A package, with its name.
    Package(String),
    /// Anything else the allowlist admits (`repomd.xml.key`, a key file): mutable, on its own.
    Other,
}

/// The lengths, in hex, of the checksums a unique metadata file name starts with: MD5, SHA-1,
/// SHA-224, SHA-256, SHA-384, SHA-512 (`createrepo_c`'s `--checksum` choices).
const CHECKSUM_LENGTHS: [usize; 6] = [32, 40, 56, 64, 96, 128];

fn named_by_checksum(name: &str) -> bool {
    name.split_once('-').is_some_and(|(prefix, rest)| {
        !rest.is_empty()
            && CHECKSUM_LENGTHS.contains(&prefix.len())
            && prefix.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// A package's name from its file name: `<name>-<version>-<release>.<arch>.rpm`, and for a delta
/// `<name>-<old version>-<old release>_<version>-<release>.<arch>.drpm`.
fn package_name(file: &str) -> Option<String> {
    let (stem, fields) = if let Some(stem) = file.strip_suffix(".rpm") {
        (stem, 3)
    } else {
        (file.strip_suffix(".drpm")?, 4)
    };
    let (nevr, _arch) = stem.rsplit_once('.')?;
    let name = nevr.rsplitn(fields, '-').nth(fields - 1)?;
    (!name.is_empty()).then(|| name.to_owned())
}

fn kind(rest: &[String]) -> Kind {
    let n = rest.len();
    let base = rest[n - 1].as_str();
    if n >= 2 && rest[n - 2] == REPODATA {
        return match base {
            REPOMD => Kind::Index,
            SIGNATURE => Kind::Signature,
            KEY => Kind::Other,
            name if named_by_checksum(name) => Kind::Named,
            _ => Kind::Metadata,
        };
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

impl Rpm {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: RpmConfig) -> Self {
        Self { config }
    }

    fn ttl(&self, repository: &Repository) -> Duration {
        repository
            .metadata_ttl
            .unwrap_or(self.config.metadata_ttl)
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

    /// The plan for a target; for a signature, keyed by the SHA-256 of the `repomd.xml` it is
    /// served with.
    fn plan(&self, target: &Target<'_>, signed: Option<&Digest>) -> Plan {
        let repository = target.repository;
        let rest = &target.rest;
        let below = rest.join("/");
        let key = |path: &str| CacheKey::new(format!("{}/{path}", repository.path.as_str()));
        let mutable = Class::Mutable {
            ttl: self.ttl(repository),
        };
        let index = || {
            let mut index = rest[..rest.len() - 1].to_vec();
            index.push(REPOMD.to_owned());
            key(&index.join("/"))
        };
        let (class, key, fresh_after) = match (&target.kind, signed) {
            (Kind::Signature, None) => (Class::Dependent, key(&below), Vec::new()),
            (Kind::Signature, Some(signed)) => {
                let mut name = format!("{below}@sha256:");
                signed.push_hex(&mut name);
                (mutable, key(&name), Vec::new())
            }
            (Kind::Index | Kind::Other, _) => (mutable, key(&below), Vec::new()),
            (Kind::Metadata, _) => (mutable, key(&below), vec![index()]),
            (Kind::Named | Kind::Package(_), _) => (Class::Immutable, key(&below), Vec::new()),
        };
        let name = repository.path.as_str().trim_start_matches('/');
        let group = match &target.kind {
            Kind::Package(package) => Some(if name.is_empty() {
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
            fresh_after,
            stats_type: None,
        }
    }
}

fn read_only() -> Error {
    Error::Unsupported("an rpm cache is read-only: it serves GET and HEAD".to_owned())
}

/// The path of the `repomd.xml` beside a `repodata/` file, below the cache's prefix.
fn index_path(segments: &[String]) -> String {
    let mut path = String::new();
    for segment in &segments[..segments.len() - 1] {
        path.push('/');
        path.push_str(segment);
    }
    path.push('/');
    path.push_str(REPOMD);
    path
}

impl cachedaddy_api::Protocol for Rpm {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(&self.config, base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        let target = self.target(request)?;
        Ok(self.plan(&target, None))
    }

    /// A signature's `repomd.xml`, beside it.
    fn dependency(&self, request: &Request) -> Result<String> {
        let target = self.target(request)?;
        if target.kind != Kind::Signature {
            return Err(Error::NotFound);
        }
        Ok(index_path(&target.segments))
    }

    /// A signature, keyed by the `repomd.xml` the cache serves now: hashed here only when the
    /// cache holds the index in a coding.
    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        let digest = Digest::from_bytes(Sha256::digest(&dependency.body).into());
        self.resolve_digest(request, &digest)
    }

    /// A signature is keyed by its index's digest alone.
    fn resolves_by_digest(&self, request: &Request) -> bool {
        let _ = request;
        true
    }

    /// A signature, keyed by the digest of the `repomd.xml` the cache serves now.
    fn resolve_digest(&self, request: &Request, dependency: &Digest) -> Result<Plan> {
        let target = self.target(request)?;
        if target.kind != Kind::Signature {
            return Err(Error::NotFound);
        }
        Ok(self.plan(&target, Some(dependency)))
    }

    /// For every `repodata/` file but the index, its signature and key: the `repomd.xml` beside
    /// it, fetched if it is not cached (a client reads it first, so it nearly always is).
    fn checksum_documents(&self, request: &Request, plan: &Plan) -> Vec<ChecksumDocument> {
        let _ = plan;
        let Ok(target) = self.target(request) else {
            return Vec::new();
        };
        if !matches!(target.kind, Kind::Named | Kind::Metadata) {
            return Vec::new();
        }
        vec![ChecksumDocument {
            path: index_path(&target.segments),
            headers: Headers::new(),
            fetch: true,
        }]
    }

    /// The checksum `repomd.xml` gives the file, by its `location href` (`repodata/<name>`).
    fn document_checksums(
        &self,
        request: &Request,
        _source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        let Ok(target) = self.target(request) else {
            return Vec::new();
        };
        let href = format!("{REPODATA}/{}", target.rest[target.rest.len() - 1]);
        repomd::checksum(&document.body, &href)
            .into_iter()
            .collect()
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }
}

#[cfg(test)]
mod tests;
