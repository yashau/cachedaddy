//! The Go module proxy protocol of cachedaddy (`type = "go"`, R6): a read-only pull-through
//! cache of a GOPROXY server (proxy.golang.org by default) and of the checksum databases the go
//! command verifies modules against (sum.golang.org), so a client sets `GOPROXY` to the cache
//! alone, with no `,direct`, and keeps `GOSUMDB` at its default.
//!
//! - **A version's files** (`$module/@v/$version.info`, `.mod` and `.zip`, the version a
//!   canonical semantic version: a release, a pre-release or a pseudo-version) are immutable.
//!   `.mod` and `.zip` of any other version are 404 without asking upstream: the go command asks
//!   for them by canonical version only, and proxy.golang.org answers 404 itself.
//! - **Lists and queries** (`@v/list`, `@latest`, and `.info` of a query such as a branch name or
//!   `v1.2`) are mutable, fresh for `metadata_ttl` (10 minutes).
//! - **A checksum database** under `/sumdb/<name>/`: `supported` is answered by the cache (200),
//!   so the go command verifies through it; tiles and lookups (of a canonical version) are
//!   immutable; `latest` is mutable. Every byte is the database's: the go command checks the
//!   signed tree heads and every record and proof itself.
//! - **Anything else** is 404 without asking upstream; a write is 405.
//!
//! The cache cannot check a module against `go.sum`: its `h1:` hash is over the zip's file list
//! (`dirhash.Hash1`), not the file's bytes. It verifies each body against the SHA-256 that
//! proxy.golang.org and sum.golang.org name in their `ETag` (`etag_sha256`); the go command's
//! own sumdb check is the guarantee.

mod aged;
mod config;
mod describe;
mod path;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Algorithm, Artefact, BoxFuture, CacheKey, Checksum, Class, Document, Error, Headers,
    Listing, Method, Plan, Released, Releases, Request, Result, Source, Sourced, UpstreamRequest,
};

pub use config::{GoConfig, SumDbs, Upstream, Upstreams};

use path::{Ext, SumDbPath, Target};

/// The factory, registered as `type = "go"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = GoConfig;
    const TYPE: &'static str = "go";

    fn build(&self, config: GoConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Go::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `go` cache.
#[derive(Debug)]
pub struct Go {
    config: GoConfig,
    /// [`STORAGE_HOSTS`], owned, for [`cachedaddy_api::Protocol::redirect_hosts`].
    storage_hosts: Vec<String>,
}

/// proxy.golang.org answers some `.zip` requests (the go command's toolchains,
/// `golang.org/toolchain`) with a 302 to a signed URL on Google Cloud Storage.
const PROXY_GOLANG_ORG: &str = "https://proxy.golang.org/";
const STORAGE_HOSTS: [&str; 1] = ["storage.googleapis.com"];

impl Go {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: GoConfig) -> Self {
        Self {
            config,
            storage_hosts: STORAGE_HOSTS.iter().map(|&host| host.to_owned()).collect(),
        }
    }

    fn parse(&self, path: &str) -> Result<Target> {
        path::parse(path, self.config.sumdb.0.keys().map(String::as_str))
    }

    fn metadata(&self) -> Class {
        Class::Mutable {
            ttl: self.config.metadata_ttl.0,
        }
    }

    fn upstreams(bases: &Upstreams, path: &str) -> Vec<UpstreamRequest> {
        bases
            .0
            .iter()
            .map(|base| UpstreamRequest {
                method: Method::Get,
                url: format!("{}{path}", base.as_str()),
                headers: Headers::new(),
            })
            .collect()
    }

    fn plan(&self, target: Target) -> Result<Plan> {
        let (key, upstream, class, group) = match target {
            Target::List(module) => (
                format!("/{}/@v/list", module.escaped),
                format!("/{}/@v/list", path::encode(&module.escaped)),
                self.metadata(),
                module.path,
            ),
            Target::Latest(module) => (
                format!("/{}/@latest", module.escaped),
                format!("/{}/@latest", path::encode(&module.escaped)),
                self.metadata(),
                module.path,
            ),
            Target::File {
                module,
                version,
                ext,
            } => {
                let class = match (version.canonical(), ext) {
                    (true, _) => Class::Immutable,
                    // A query: the go command resolves `@branch`, `@v1.2` or `@<commit>` with
                    // `.info` alone, and the answer moves with the repository.
                    (false, Ext::Info) => self.metadata(),
                    (false, Ext::Mod | Ext::Zip) => return Err(Error::NotFound),
                };
                let ext = ext.as_str();
                (
                    format!("/{}/@v/{}.{ext}", module.escaped, version.escaped),
                    format!(
                        "/{}/@v/{}.{ext}",
                        path::encode(&module.escaped),
                        path::encode(&version.escaped)
                    ),
                    class,
                    module.path,
                )
            }
            Target::SumDb { name, path } => return self.sumdb_plan(&name, path),
        };
        Ok(Plan {
            key: CacheKey::new(key),
            class,
            upstreams: Self::upstreams(&self.config.upstream, &upstream),
            expected_digest: None,
            rewrite: false,
            group: Some(group),
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    fn sumdb_plan(&self, name: &str, path: SumDbPath) -> Result<Plan> {
        let (tail, upstream, class, group) = match path {
            SumDbPath::Supported => (
                "supported".to_owned(),
                String::new(),
                Class::Synthesised,
                None,
            ),
            SumDbPath::Latest => (
                "latest".to_owned(),
                "/latest".to_owned(),
                self.metadata(),
                None,
            ),
            SumDbPath::Lookup { module, version } => {
                // The database keeps one record per canonical version (sum.golang.org answers
                // any other 400), and a record never changes.
                if !version.canonical() {
                    return Err(Error::NotFound);
                }
                (
                    format!("lookup/{}@{}", module.escaped, version.escaped),
                    format!(
                        "/lookup/{}@{}",
                        path::encode(&module.escaped),
                        path::encode(&version.escaped)
                    ),
                    Class::Immutable,
                    Some(module.path),
                )
            }
            SumDbPath::Tile(tile) => (tile.clone(), format!("/{tile}"), Class::Immutable, None),
        };
        let upstreams = if class == Class::Synthesised {
            Vec::new()
        } else {
            Self::upstreams(&self.config.sumdb.0[name], &upstream)
        };
        Ok(Plan {
            key: CacheKey::new(format!("/sumdb/{name}/{tail}")),
            class,
            upstreams,
            expected_digest: None,
            rewrite: false,
            group: group.or_else(|| Some(format!("sumdb/{name}"))),
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }
}

impl cachedaddy_api::Protocol for Go {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "this Go module cache is read-only".to_owned(),
            ));
        }
        // The protocol's requests have no query (`go help goproxy`): it is left out of the key
        // and of the upstream request.
        self.plan(self.parse(&request.path)?)
    }

    fn synthesise(&self, request: &Request) -> Result<Document> {
        match self.parse(&request.path)? {
            Target::SumDb {
                path: SumDbPath::Supported,
                ..
            } => {
                // Any 200 says "proxied here"; the go command reads no body.
                let mut headers = Headers::new();
                headers.append("content-type", "text/plain; charset=utf-8");
                Ok(Document {
                    headers,
                    body: bytes::Bytes::new(),
                })
            }
            _ => Err(Error::NotFound),
        }
    }

    /// The storage proxy.golang.org redirects its large files to, for a request to it; another
    /// upstream's go in the cache's `fetch.redirect_hosts`.
    fn redirect_hosts(&self, upstream: &UpstreamRequest) -> &[String] {
        if upstream.url.starts_with(PROXY_GOLANG_ORG) {
            &self.storage_hosts
        } else {
            &[]
        }
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// Lists, info and `go.mod` files, lookups and `latest` are text; a module zip and a tile
    /// (hashes, or records already compact) never are.
    fn compressible(&self, plan: &Plan) -> bool {
        let key = plan.key.as_str();
        if let Some(after) = key.strip_prefix("/sumdb/") {
            // The key names a configured database, then its path.
            return !self.config.sumdb.0.keys().any(|name| {
                after
                    .strip_prefix(name.as_str())
                    .is_some_and(|tail| tail.starts_with("/tile/"))
            });
        }
        // The protocol's file names are case-sensitive: `.zip` is the one archive.
        key.rsplit_once('.').is_none_or(|(_, ext)| ext != "zip")
    }

    /// proxy.golang.org and sum.golang.org answer with `ETag: "<sha256 of the body>"`: such an
    /// `ETag` (strong, 64 hex digits, on a body sent without a content coding) is checked, when
    /// `etag_sha256` is on.
    fn answer_checksums(&self, _plan: &Plan, headers: &Headers) -> Vec<Checksum> {
        if !self.config.etag_sha256
            || headers
                .get("content-encoding")
                .is_some_and(|coding| !coding.trim().eq_ignore_ascii_case("identity"))
        {
            return Vec::new();
        }
        headers
            .get("etag")
            .and_then(|etag| etag.trim().strip_prefix('"')?.strip_suffix('"'))
            .filter(|hex| hex.len() == 64)
            .and_then(Checksum::from_hex)
            .filter(|checksum| checksum.algorithm == Algorithm::Sha256)
            .into_iter()
            .collect()
    }

    /// `@v/list`, `@latest` and a query's `.info` are listings; a canonical version's files
    /// (`.info`, `.mod`, `.zip`) are its artefacts, dated by its `.info` (or, for a
    /// pseudo-version, by its own name).
    fn aged(&self, request: &Request, _plan: &Plan) -> Option<Aged> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return None;
        }
        let listing = |module: path::Module| {
            Some(Aged::Listing(Listing {
                package: module.path,
                source: None,
                view: String::new(),
            }))
        };
        match self.parse(&request.path).ok()? {
            Target::File {
                module, version, ..
            } if version.canonical() => Some(Aged::Artefact(Artefact {
                listing: aged::info_source(&module.escaped, &version.version),
                released: aged::pseudo_time(&version.version),
                package: module.path,
                version: version.version,
            })),
            Target::List(module)
            | Target::Latest(module)
            | Target::File {
                module,
                ext: Ext::Info,
                ..
            } => listing(module),
            Target::File { .. } | Target::SumDb { .. } => None,
        }
    }

    fn release_times(
        &self,
        request: &Request,
        document: &Document,
        sources: &[Sourced],
        cutoff: SystemTime,
    ) -> Result<Releases> {
        match self.parse(&request.path)? {
            Target::List(module) => {
                let walk = aged::walk(&module.escaped, &aged::listed(document), sources, cutoff)?;
                Ok(Releases {
                    versions: walk.versions,
                    more: walk.more,
                })
            }
            Target::Latest(module) => {
                let latest = aged::info(document)?;
                if matches!(latest.1, Released::At(at) if at <= cutoff) {
                    return Ok(Releases {
                        versions: vec![latest],
                        more: Vec::new(),
                    });
                }
                // Held: the newest version left is found in the list, as the go command would.
                let list = format!("/{}/@v/list", module.escaped);
                let Some(found) = sources.iter().find(|s| s.source.path == list) else {
                    return Ok(Releases {
                        versions: Vec::new(),
                        more: vec![Source::path(list)],
                    });
                };
                let mut versions = vec![latest];
                let mut more = Vec::new();
                if let Some(list) = &found.document {
                    let walk = aged::walk(&module.escaped, &aged::listed(list), sources, cutoff)?;
                    let first = versions[0].0.clone();
                    versions.extend(
                        walk.versions
                            .into_iter()
                            .filter(|(version, _)| *version != first),
                    );
                    more = walk.more;
                }
                Ok(Releases { versions, more })
            }
            Target::File { .. } => Ok(Releases {
                versions: vec![aged::info(document)?],
                more: Vec::new(),
            }),
            Target::SumDb { .. } => Err(Error::Invalid(
                "a checksum database has no versions".to_owned(),
            )),
        }
    }

    /// The list without held versions; `@latest` retargeted to the newest version left (or 403
    /// when none is); a query's `.info` naming a held version, 403.
    fn withhold(
        &self,
        request: &Request,
        document: Document,
        sources: &[Sourced],
        held: &[String],
    ) -> Result<Document> {
        match self.parse(&request.path)? {
            Target::List(_) => Ok(Document {
                body: aged::withhold_list(&document, held).into(),
                headers: document.headers,
            }),
            Target::Latest(module) => {
                let (version, _) = aged::info(&document)?;
                if !held.contains(&version) {
                    return Ok(document);
                }
                let dated: Vec<(String, Released)> = sources
                    .iter()
                    .filter_map(|s| s.document.as_ref())
                    .filter_map(|d| aged::info(d).ok())
                    .collect();
                let newest = aged::newest_left(&module.escaped, &dated, held, sources)
                    .ok_or(Error::NotFound)?;
                Ok(Document {
                    body: newest.body.clone(),
                    headers: document.headers,
                })
            }
            Target::File { .. } => {
                let (version, _) = aged::info(&document)?;
                if held.contains(&version) {
                    Err(Error::NotFound)
                } else {
                    Ok(document)
                }
            }
            Target::SumDb { .. } => Err(Error::NotFound),
        }
    }

    /// 403: after a 404 or 410 the go command tries the next `GOPROXY` entry (`direct` in its
    /// default), which would fetch the held version from its origin; any other status stops it
    /// (the Go modules reference, *GOPROXY protocol*).
    fn withheld_status(&self, _request: &Request) -> u16 {
        403
    }

    /// With its leading `v`, as every Go version is written (`v1.2.3`): a denylist entry
    /// `example.com/m@1.2.3` names the same version.
    fn version_name(&self, version: &str) -> String {
        format!("v{}", version.trim().trim_start_matches('v'))
    }
}

#[cfg(test)]
mod tests;
