//! The Hex protocol of cachedaddy (`type = "hex"`): a read-only pull-through cache of a Hex
//! repository (Hex.pm's by default) as Mix, rebar3 and `mix local.hex` read it
//! (hexpm/specifications: *Endpoints*, *Registry v2*, *Registry signing keys*).
//!
//! - **The registry** (`/names`, `/versions`, `/packages/<name>`, and the key lists
//!   `/keys/intermediate` and `/keys/signing`) is gzipped protobuf the repository signs: served
//!   byte for byte as upstream wrote it, never rewritten or coded, so clients verify it as they
//!   would from the repository itself. Each answer's `x-hex-freshness` (the repository's signed
//!   statement that the file is current, which clients check) is kept with the entry and
//!   renewed by each revalidation. Mutable: a package's file fresh for `package_ttl` (a
//!   minute), the others for `index_ttl` (five minutes).
//! - **Tarballs** (`/tarballs/<name>-<version>.tar`) are planned from their package's registry
//!   file (fetched through the cache when it is not cached; clients read it before any
//!   tarball, so it usually is): kept under the outer checksum (the SHA-256 of the tarball)
//!   their release gives there, and verified against it. A release replaced upstream within
//!   the repository's replace window gets a new checksum in the registry file, so once that
//!   file is revalidated the new tarball is fetched, never the old one served.
//! - **Documentation** (`/docs/<name>-<version>.tar.gz`) and the public key (`/public_key`) are
//!   mutable, fresh for `index_ttl`.
//! - **`/installs/`**, Hex's and rebar3's builds for `mix local.hex` and `mix local.rebar`, are
//!   fetched from `builds_upstream`: the lists (`hex.csv`, `rebar.csv`, `hex-1.x.csv`) mutable,
//!   a build named by its version immutable and verified against the SHA-512 its list gives.
//! - Organization repositories (`/repos/<organization>/...`) are private: 404, since client
//!   credentials never go upstream. Anything but `GET` and `HEAD` is 405; any other path 404.
//!
//! With a minimum release age, a tarball of a version still held is 404, dated by its release's
//! `published_at`. Registry files are signed, so they are served unfiltered: a client may
//! resolve a held version and then fail to download it.

mod config;
mod describe;
mod installs;
mod path;
mod registry;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Artefact, BoxFuture, CacheKey, Checksum, ChecksumDocument, Class, Digest, Document,
    Error, Headers, Method, Plan, Released, Releases, Request, Result, Source, Sourced,
    UpstreamRequest,
};

pub use config::HexConfig;

use path::{Release, Target};

/// The factory, registered as `type = "hex"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = HexConfig;
    const TYPE: &'static str = "hex";

    fn build(&self, config: HexConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Hex::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `hex` cache.
#[derive(Debug)]
pub struct Hex {
    config: HexConfig,
}

/// The upstream field kept with an entry and served with it: a repository's signed statement
/// that a registry file is current until a time (*Registry signing keys*, *Freshness header*),
/// which a client that verifies with root keys refuses a registry file without.
const FRESHNESS: [&str; 1] = ["x-hex-freshness"];

impl Hex {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: HexConfig) -> Self {
        Self { config }
    }

    fn plan(key: String, url: String, class: Class, group: Option<&str>) -> Plan {
        Plan {
            key: CacheKey::new(key),
            class,
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url,
                headers: Headers::new(),
            }],
            expected_digest: None,
            rewrite: false,
            group: group.map(str::to_owned),
            fresh_after: Vec::new(),
            stats_type: None,
        }
    }

    /// A file of the repository, under its own path.
    fn repository(&self, path: &str, class: Class, group: Option<&str>) -> Plan {
        let url = format!("{}{path}", self.config.upstream);
        Self::plan(path.to_owned(), url, class, group)
    }

    /// A release's tarball, kept under its outer checksum when the registry file gives one (and
    /// verified against it), so a replaced release is a new entry. Keyed by the decoded version,
    /// so `+` and `%2B` are one entry.
    fn tarball(&self, release: &Release<'_>, outer_checksum: Option<[u8; 32]>) -> Plan {
        let mut key = format!("/tarballs/{}-{}.tar", release.name, release.version);
        let expected_digest = outer_checksum.map(Digest::from_bytes);
        if let Some(digest) = &expected_digest {
            key = format!("{key}@sha256:{digest}");
        }
        Plan {
            expected_digest,
            ..Self::plan(
                key,
                format!(
                    "{}/tarballs/{}.tar",
                    self.config.upstream,
                    path::upstream_file(release.name, &release.version)
                ),
                Class::Immutable,
                Some(release.name),
            )
        }
    }

    /// A file of the builds host, under its own path.
    fn builds(&self, path: &str, class: Class) -> Plan {
        let url = format!("{}{path}", self.config.builds_upstream);
        Self::plan(path.to_owned(), url, class, None)
    }
}

/// A write: answered 405.
fn read_only() -> Error {
    Error::Unsupported(
        "this Hex repository is a read-only cache: publishing, retiring and owner changes go to \
         the Hex API itself"
            .to_owned(),
    )
}

/// The package resource that names a tarball's checksum and release time.
fn package_path(name: &str) -> String {
    format!("/packages/{name}")
}

impl cachedaddy_api::Protocol for Hex {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(read_only());
        }
        let index = Class::Mutable {
            ttl: self.config.index_ttl.0,
        };
        let path = request.path.as_str();
        // The query is dropped: no client sends one, and a repository answers none.
        Ok(match path::target(path)? {
            Target::Names | Target::Versions | Target::Keys | Target::PublicKey => {
                self.repository(path, index, None)
            }
            Target::Package(name) => self.repository(
                path,
                Class::Mutable {
                    ttl: self.config.package_ttl.0,
                },
                Some(name),
            ),
            // Planned from the package's registry file, which names its checksum: `resolve`
            // makes the plan that fetches it.
            Target::Tarball(release) => Plan {
                class: Class::Dependent,
                upstreams: Vec::new(),
                ..self.tarball(&release, None)
            },
            Target::Docs(release) => Self::plan(
                format!("/docs/{}-{}.tar.gz", release.name, release.version),
                format!(
                    "{}/docs/{}.tar.gz",
                    self.config.upstream,
                    path::upstream_file(release.name, &release.version)
                ),
                index,
                Some(release.name),
            ),
            Target::InstallsList | Target::InstallsOther => self.builds(path, index),
            Target::Build(_) => self.builds(path, Class::Immutable),
        })
    }

    /// A tarball's package registry file, which names its outer checksum.
    fn dependency(&self, request: &Request) -> Result<String> {
        match path::target(&request.path)? {
            Target::Tarball(release) => Ok(package_path(release.name)),
            _ => Err(Error::NotFound),
        }
    }

    /// The tarball of a release the registry file names, under its outer checksum. A release
    /// the file does not name is 404, as upstream's would be; a file of another package, or one
    /// that cannot be read, 502.
    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        let Target::Tarball(release) = path::target(&request.path)? else {
            return Err(Error::NotFound);
        };
        let (name, releases) =
            registry::package(&dependency.body).map_err(|why| Error::Invalid(why.0.to_owned()))?;
        if name != release.name {
            return Err(Error::Invalid(format!(
                "it is the file of package {name:?}"
            )));
        }
        let found = releases
            .into_iter()
            .find(|found| found.version == release.version)
            .ok_or(Error::NotFound)?;
        Ok(self.tarball(&release, found.outer_checksum))
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    fn stored_fields(&self) -> &'static [&'static str] {
        &FRESHNESS
    }

    /// A build of Hex or rebar3 is verified against the SHA-512 of its line in its list, fetched
    /// through the cache when it is not cached. (A tarball's digest is in its plan.)
    fn checksum_documents(&self, request: &Request, _plan: &Plan) -> Vec<ChecksumDocument> {
        let Ok(Target::Build(build)) = path::target(&request.path) else {
            return Vec::new();
        };
        vec![ChecksumDocument {
            path: build.list.to_owned(),
            headers: Headers::new(),
            fetch: true,
        }]
    }

    fn document_checksums(
        &self,
        request: &Request,
        _source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        match path::target(&request.path) {
            Ok(Target::Build(build)) => installs::checksum(&document.body, &build)
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    /// A tarball is an artefact of one version, dated by its package's registry file. The
    /// registry files are signed, so none is a listing the cache could filter.
    fn aged(&self, request: &Request, _plan: &Plan) -> Option<Aged> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return None;
        }
        let Ok(Target::Tarball(release)) = path::target(&request.path) else {
            return None;
        };
        Some(Aged::Artefact(Artefact {
            package: release.name.to_owned(),
            version: release.version,
            released: None,
            listing: Source::path(package_path(release.name)),
        }))
    }

    /// Each release of the package's registry file, dated by its `published_at`; one without
    /// it is held while a policy applies, since its age cannot be told.
    fn release_times(
        &self,
        _request: &Request,
        document: &Document,
        _sources: &[Sourced],
        _cutoff: SystemTime,
    ) -> Result<Releases> {
        let (_, releases) = registry::package(&document.body).map_err(|why| {
            Error::Invalid(format!(
                "cannot read the package's registry file: {}",
                why.0
            ))
        })?;
        Ok(Releases {
            versions: releases
                .into_iter()
                .map(|found| {
                    let time = found.published_at.map_or(Released::Unknown, Released::At);
                    (found.version, time)
                })
                .collect(),
            more: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests;
