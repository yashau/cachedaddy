//! The CPAN protocol of cachedaddy (`type = "cpan"`): a mirror by path of any number of CPAN
//! trees (CPAN itself, or a private one in the same layout), each under its own path below the
//! cache, for cpanm, cpm and every client that reads a CPAN mirror.
//!
//! - **Indexes** (the files of `modules/`, such as `02packages.details.txt.gz`, and of
//!   `authors/`, such as `01mailrc.txt.gz`) and each author directory's `CHECKSUMS` are mutable,
//!   fresh for `index_ttl` (5 minutes), then revalidated.
//! - **Distributions** (every other file below `authors/id/`) are immutable: PAUSE never accepts
//!   a file under a name it has had before. Each is verified against the SHA-256 its directory's
//!   `CHECKSUMS` names, which the cache fetches beside it (or reads from its own copy); a
//!   directory without one, or a `CHECKSUMS` that does not name the file yet, leaves it
//!   unverified.
//! - The documentation files PAUSE lets an author upload again under the same name (READMEs,
//!   `.txt`, `.json`, `.yml`, `.html`, `.pod`...) are mutable like the indexes, and not verified.
//! - Anything outside the layout (directory listings, `src/`, `ports/`) is 404 without asking
//!   upstream. Only GET and HEAD; a write is 405.
//!
//! A request whose host is one of the upstreams' hosts (a client whose `http_proxy` is the cache,
//! or a name pointed at the cache) is matched by the upstream's own path instead.

mod checksums;
mod config;
mod describe;
mod layout;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Checksum, ChecksumDocument, Class, Document, Error, Headers, Method, Plan,
    Request, Result, UpstreamRequest,
};
use cachedaddy_mirror::path;

pub use config::{CpanConfig, Repository};
use layout::{CHECKSUMS, Kind};

/// The factory, registered as `type = "cpan"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = CpanConfig;
    const TYPE: &'static str = "cpan";

    fn build(&self, config: CpanConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Cpan::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `cpan` cache.
#[derive(Debug)]
pub struct Cpan {
    config: CpanConfig,
}

impl Cpan {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: CpanConfig) -> Self {
        Self { config }
    }

    /// The repository of a request's path and what the path below it is.
    fn locate<'a>(
        &'a self,
        request: &Request,
        segments: &'a [String],
    ) -> Option<(&'a Repository, &'a [String], Kind)> {
        let (repository, rest) =
            cachedaddy_mirror::find(&self.config.repositories, &request.base_url, segments)?;
        let kind = layout::kind(rest)?;
        Some((repository, rest, kind))
    }
}

fn read_only() -> Error {
    Error::Unsupported("a cpan cache is read-only: it serves GET and HEAD".to_owned())
}

/// The file a request for a distribution's file names, when it is one: its path's segments (in
/// normal form) and the file's name.
fn distribution_file(cpan: &Cpan, request: &Request) -> Option<(Vec<String>, String)> {
    if !matches!(request.method, Method::Get | Method::Head) {
        return None;
    }
    let (segments, directory) = path::normalise(&request.path).ok()?;
    if directory {
        return None;
    }
    let (_, _, kind) = cpan.locate(request, &segments)?;
    if !matches!(kind, Kind::Distribution(_)) {
        return None;
    }
    let file = segments.last()?.clone();
    Some((segments, file))
}

impl cachedaddy_api::Protocol for Cpan {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(&self.config, base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(read_only());
        }
        let (segments, directory) = path::normalise(&request.path)?;
        if directory {
            return Err(Error::NotFound);
        }
        let (repository, rest, kind) = self.locate(request, &segments).ok_or(Error::NotFound)?;
        let ttl = repository.index_ttl.unwrap_or(self.config.index_ttl).0;
        let name = repository.path.as_str().trim_start_matches('/');
        let grouped = |dist: String| {
            Some(if name.is_empty() {
                dist
            } else {
                format!("{name}/{dist}")
            })
        };
        let (class, group) = match kind {
            Kind::Index | Kind::Checksums => (
                Class::Mutable { ttl },
                (!name.is_empty()).then(|| name.to_owned()),
            ),
            Kind::Document(dist) => (Class::Mutable { ttl }, grouped(dist)),
            Kind::Distribution(dist) => (Class::Immutable, grouped(dist)),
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

    /// A distribution's file is checked against its directory's `CHECKSUMS`, fetched through the
    /// cache like a client's request for it.
    fn checksum_documents(&self, request: &Request, _plan: &Plan) -> Vec<ChecksumDocument> {
        let Some((segments, _)) = distribution_file(self, request) else {
            return Vec::new();
        };
        let directory = &segments[..segments.len() - 1];
        vec![ChecksumDocument {
            path: format!("/{}/{CHECKSUMS}", directory.join("/")),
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
        distribution_file(self, request)
            .and_then(|(_, file)| checksums::sha256(&document.body, &file))
            .into_iter()
            .collect()
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }
}

#[cfg(test)]
mod tests;
