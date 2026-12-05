//! The Ansible Galaxy protocol of cachedaddy (`type = "galaxy"`): a read-only cache of the v3
//! API of any number of Galaxy servers (galaxy.ansible.com, or a private Galaxy NG), each under
//! its own path below the cache, for `ansible-galaxy collection install` and `download`.
//!
//! - **The API root** (`api/`), **a collection**, and **the pages of collections and of a
//!   collection's versions** are mutable, fresh for `index_ttl` (5 minutes), then revalidated.
//!   The root offers `v3` alone.
//! - **A version's document** (`.../versions/<version>/`: its dependencies, its artefact's name
//!   and sha256) is immutable: a version is published once.
//! - **An artefact** (`.../collections/artifacts/<ns>-<name>-<version>.tar.gz`) is immutable,
//!   verified against the sha256 its version's document names, which the cache reads through
//!   itself (the entry clients read too).
//! - Every document's links (paging links, `href`s, `download_url`) are pointed at the cache as
//!   the client reached it, when they name a path the cache serves.
//! - Anything else (roles, the `v1` API, search, uploads) is 404 without asking upstream. Only
//!   GET and HEAD; a write is 405.
//! - A minimum release age and a denylist: a page of a collection's versions is served without
//!   the versions held, a held version's document and artefact are refused (`aged`).

mod aged;
mod config;
mod describe;
mod json;
mod layout;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Artefact, BoxFuture, Bytes, CacheKey, Checksum, ChecksumDocument, Class, Document, Error,
    Headers, Listing, Method, Plan, Releases, Request, Result, Source, Sourced, UpstreamRequest,
    links,
};
use cachedaddy_mirror::path;

pub use config::{GalaxyConfig, Repository};
use layout::{Kind, Located};

/// The storage hosts a well-known Galaxy server redirects its artefacts to: galaxy.ansible.com
/// answers an artefact's URL with a redirect, on its own host, to a presigned URL of its S3
/// bucket. Another server's go in the cache's `fetch.redirect_hosts`.
const REDIRECT_HOSTS: &[(&str, &[&str])] = &[(
    "galaxy.ansible.com",
    &["ansible-galaxy-ng.s3.dualstack.us-east-1.amazonaws.com"],
)];

/// The factory, registered as `type = "galaxy"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = GalaxyConfig;
    const TYPE: &'static str = "galaxy";

    fn build(&self, config: GalaxyConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Galaxy::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `galaxy` cache.
#[derive(Debug)]
pub struct Galaxy {
    config: GalaxyConfig,
    /// [`REDIRECT_HOSTS`], as the core takes them.
    redirect_hosts: Vec<(String, Vec<String>)>,
}

/// A request's repository and place in the layout.
struct Found<'a> {
    repository: &'a Repository,
    /// The request's segments above the server's root: the repository's path, or for a proxy
    /// request, the upstream's.
    above: Vec<String>,
    /// The segments below the server's root.
    rest: Vec<String>,
    located: Located,
}

impl Galaxy {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: GalaxyConfig) -> Self {
        let redirect_hosts = REDIRECT_HOSTS
            .iter()
            .map(|(host, to)| {
                (
                    (*host).to_owned(),
                    to.iter().map(|&h| h.to_owned()).collect(),
                )
            })
            .collect();
        Self {
            config,
            redirect_hosts,
        }
    }

    /// The repository of a request's path, and where the path below it is.
    fn find(&self, request: &Request) -> Result<Found<'_>> {
        let (segments, directory) = path::normalise(&request.path)?;
        let (repository, rest) =
            cachedaddy_mirror::find(&self.config.repositories, &request.base_url, &segments)
                .ok_or(Error::NotFound)?;
        let located = layout::locate(rest, directory).ok_or(Error::NotFound)?;
        Ok(Found {
            repository,
            above: segments[..segments.len() - rest.len()].to_vec(),
            rest: rest.to_vec(),
            located,
        })
    }

    /// The request's place when it asks for an artefact.
    fn artifact(&self, request: &Request) -> Option<Found<'_>> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return None;
        }
        self.find(request)
            .ok()
            .filter(|found| found.located.kind == Kind::Artifact)
    }
}

/// The path below the cache of the document of an artefact's version, which names its sha256
/// and dates it.
fn version_document(found: &Found<'_>) -> Option<String> {
    let (_, detail) = found.located.artifact.as_ref()?;
    let mut path = joined(&found.above, false);
    path.push_str(&joined(detail, true));
    Some(path)
}

/// A collection's name as the policies match it: `<namespace>.<name>`, in lowercase, as Galaxy
/// writes every name.
fn collection_name(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// A link of a document fetched for `request`, pointed at the cache: one on any of the
/// repository's upstreams (absolute, or a path on its host) whose path below the server's root
/// is one the cache serves. `None` leaves it as the server wrote it.
fn relink(request: &Request, found: &Found<'_>, link: &str) -> Option<String> {
    let below = found.repository.upstream.0.iter().find_map(|upstream| {
        if let Some(rest) = links::below(link, upstream.as_str()) {
            return Some(rest);
        }
        // A path on the server's host: below the upstream's own path.
        if !link.starts_with('/') || link.starts_with("//") {
            return None;
        }
        let mut rest = link;
        for segment in upstream.segments() {
            rest = rest.strip_prefix('/')?.strip_prefix(segment.as_str())?;
        }
        (rest.is_empty() || rest.starts_with(['/', '?'])).then_some(rest)
    })?;
    let path = below.split_once('?').map_or(below, |(path, _)| path);
    let (segments, directory) = path::normalise(if path.is_empty() { "/" } else { path }).ok()?;
    layout::locate(&segments, directory)?;
    let mut cache = request.base_url.clone();
    cache.push_str(&joined(&found.above, false));
    cache.push_str(below);
    Some(cache)
}

fn read_only() -> Error {
    Error::Unsupported("a galaxy cache is read-only: it serves GET and HEAD".to_owned())
}

/// `/<segments>`, with a trailing `/` for a directory.
fn joined(segments: &[String], directory: bool) -> String {
    let mut out = String::new();
    for segment in segments {
        out.push('/');
        out.push_str(segment);
    }
    if directory {
        out.push('/');
    }
    out
}

impl cachedaddy_api::Protocol for Galaxy {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(&self.config, base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(read_only());
        }
        let Found {
            repository,
            rest,
            located,
            ..
        } = self.find(request)?;
        let ttl = repository.index_ttl.unwrap_or(self.config.index_ttl).0;
        let class = match located.kind {
            Kind::Root | Kind::Listing | Kind::Collection => Class::Mutable { ttl },
            Kind::Version | Kind::Artifact => Class::Immutable,
        };
        let document = located.kind != Kind::Artifact;
        // Only a page is picked by its query; any other document is the same without one.
        let query = match (located.kind, request.query.as_deref()) {
            (Kind::Listing, Some(query)) if !query.is_empty() => format!("?{query}"),
            _ => String::new(),
        };
        let encoded: Vec<String> = rest.iter().map(|s| path::upstream(s)).collect();
        let below = format!("{}{query}", joined(&encoded, document));
        let name = repository.path.as_str().trim_start_matches('/');
        let group = located.collection.map(|collection| {
            if name.is_empty() {
                collection
            } else {
                format!("{name}/{collection}")
            }
        });
        Ok(Plan {
            key: CacheKey::new(format!(
                "{}{}{query}",
                repository.path.as_str(),
                joined(&located.key, document)
            )),
            class,
            upstreams: repository
                .upstream
                .0
                .iter()
                .map(|upstream| UpstreamRequest {
                    method: Method::Get,
                    url: format!("{}{below}", upstream.as_str()),
                    headers: Headers::new(),
                })
                .collect(),
            expected_digest: None,
            rewrite: document,
            group,
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    /// Points the document's links at the cache; the API root offers `v3` alone.
    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let found = self.find(request)?;
        let root = found.located.kind == Kind::Root;
        let body = json::rewrite(&document.body, root, &|link| relink(request, &found, link))?;
        Ok(Document {
            headers: document.headers,
            body: Bytes::from(body),
        })
    }

    /// An artefact is checked against the sha256 its version's document names, read through
    /// the cache like a client's request for it.
    fn checksum_documents(&self, request: &Request, _plan: &Plan) -> Vec<ChecksumDocument> {
        let Some(path) = self.artifact(request).as_ref().and_then(version_document) else {
            return Vec::new();
        };
        vec![ChecksumDocument {
            path,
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
        self.artifact(request)
            .and_then(|found| found.located.artifact)
            .and_then(|(file, _)| json::sha256(&document.body, &file))
            .into_iter()
            .collect()
    }

    fn redirect_hosts(&self, upstream: &UpstreamRequest) -> &[String] {
        let host = upstream
            .url
            .split_once("://")
            .and_then(|(_, rest)| rest.split(['/', ':', '?']).next());
        self.redirect_hosts
            .iter()
            .find(|(from, _)| host.is_some_and(|host| host.eq_ignore_ascii_case(from)))
            .map_or(&[], |(_, to)| to.as_slice())
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// The API's documents are JSON text; an artefact is a gzip archive already.
    fn compressible(&self, plan: &Plan) -> bool {
        plan.rewrite
    }

    /// Only an artefact; a document is rewritten whole.
    fn fetch_in_parts(&self, plan: &Plan) -> bool {
        matches!(plan.class, Class::Immutable) && !plan.rewrite
    }

    /// A page of a collection's versions and a version's document list versions; an artefact is
    /// one version's, dated by its version's document.
    fn aged(&self, request: &Request, _plan: &Plan) -> Option<Aged> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return None;
        }
        let found = self.find(request).ok()?;
        let package = collection_name(found.located.collection.as_deref()?);
        match found.located.kind {
            Kind::Listing | Kind::Version => Some(Aged::Listing(Listing {
                package,
                source: None,
                view: String::new(),
            })),
            Kind::Artifact => {
                let (file, _) = found.located.artifact.as_ref()?;
                let (_, _, version) = layout::artifact_name(file)?;
                Some(Aged::Artefact(Artefact {
                    package,
                    version: version.to_owned(),
                    released: None,
                    listing: Source::path(version_document(&found)?),
                }))
            }
            Kind::Root | Kind::Collection => None,
        }
    }

    /// Each version's `created_at`; a version without one it can read is held.
    fn release_times(
        &self,
        request: &Request,
        document: &Document,
        _sources: &[Sourced],
        _cutoff: SystemTime,
    ) -> Result<Releases> {
        let versions = match self.find(request)?.located.kind {
            Kind::Version | Kind::Artifact => aged::version_times(&document.body)?,
            _ => aged::page_times(&document.body)?,
        };
        Ok(Releases {
            versions,
            more: Vec::new(),
        })
    }

    /// A page without its held versions; a held version's own document refused.
    fn withhold(
        &self,
        request: &Request,
        document: Document,
        _sources: &[Sourced],
        held: &[String],
    ) -> Result<Document> {
        if held.is_empty() {
            return Ok(document);
        }
        match self.find(request)?.located.kind {
            // The version the document names, which is what was dated, whatever its path says.
            Kind::Version
                if aged::version_times(&document.body)?
                    .iter()
                    .any(|(version, _)| held.contains(version)) =>
            {
                Err(Error::NotFound)
            }
            Kind::Listing => Ok(Document {
                body: Bytes::from(aged::withhold_page(&document.body, held)?),
                headers: document.headers,
            }),
            _ => Ok(document),
        }
    }

    fn package_name(&self, name: &str) -> String {
        collection_name(name)
    }
}

#[cfg(test)]
mod tests;
