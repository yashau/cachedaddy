//! The pub protocol of cachedaddy (`type = "pub"`): a read-only pull-through cache of a hosted
//! pub repository (pub.dev by default) as `dart pub` and `flutter pub` read it, the hosted pub
//! repository spec v2 (dart-lang/pub, `doc/repository-spec-v2.md`).
//!
//! - **`/api/packages/<package>`** lists every version of a package, each with its archive's
//!   `archive_url` and `archive_sha256`. Mutable, fresh for `metadata_ttl`; each `archive_url`
//!   is rewritten to the cache's download path, `/packages/<package>/versions/<version>.tar.gz`,
//!   with `?sha256=<hex>` when the listing gives the archive's SHA-256. Every other byte stays.
//! - **`/api/packages/<package>/advisories`** (security advisories, OSV) is mutable, fresh for
//!   `metadata_ttl`, served as the repository wrote it.
//! - **`/api/packages/<package>/versions/<version>`**, the deprecated one-version document, is
//!   mutable and rewritten as the listing is.
//! - **Archives** (`/packages/<package>/versions/<version>.tar.gz`) are immutable and fetched
//!   from the repository's own download path (which pub.dev redirects to the archive): verified
//!   against the `sha256` their URL names, which is the listing's, keyed with it, so a changed
//!   archive is a new object; without one (older clients ask for the plain path), against the
//!   listing's `archive_sha256`, read beside the fetch.
//! - **A minimum release age** (`min_age`) dates each version by its `published` time, which
//!   pub.dev sends and the spec does not name: listings are served without the held versions
//!   (`latest` moved to the newest one left), and a held version's document and archive are
//!   refused with 404. A version without `published` is never held.
//! - **Writes** (publishing: anything but `GET` and `HEAD`) are 405, without asking upstream;
//!   any other path is 404. Errors the cache answers itself are the spec's JSON error object.

mod aged;
mod config;
mod describe;
mod listing;
mod path;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Artefact, BoxFuture, Bytes, CacheKey, Checksum, ChecksumDocument, Class, Digest,
    Document, Error, Headers, Listing, Method, Plan, Releases, Request, Result, Source, Sourced,
    UpstreamRequest,
};

pub use config::PubConfig;

use path::Target;

/// The media type of the repository's API (the spec's *Forward Compatibility*): sent as `Accept`
/// to the repository, and the type of the errors the cache answers.
const API_TYPE: &str = "application/vnd.pub.v2+json";

/// Where publishing starts (the spec's *Publishing Packages*).
const PUBLISH: &str = "/api/packages/versions/new";

/// The factory, registered as `type = "pub"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = PubConfig;
    const TYPE: &'static str = "pub";

    fn build(&self, config: PubConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Pub::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `pub` cache.
#[derive(Debug)]
pub struct Pub {
    config: PubConfig,
}

/// A write: answered 405.
fn read_only() -> Error {
    Error::Unsupported(
        "this pub repository is a read-only cache: `dart pub publish` goes to the repository \
         itself"
            .to_owned(),
    )
}

impl Pub {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: PubConfig) -> Self {
        Self { config }
    }

    /// A document of the repository's API, asked for in the spec's version 2.
    fn document(&self, path: &str, name: &str, rewrite: bool) -> Plan {
        let mut headers = Headers::new();
        headers.append("accept", API_TYPE);
        Plan {
            key: CacheKey::new(path),
            class: Class::Mutable {
                ttl: self.config.metadata_ttl.0,
            },
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url: format!("{}{path}", self.config.upstream),
                headers,
            }],
            expected_digest: None,
            rewrite,
            group: Some(name.to_owned()),
            fresh_after: Vec::new(),
            stats_type: None,
        }
    }

    /// A version's archive, from the repository's download path.
    fn archive(&self, archive: &path::Archive<'_>) -> Result<Plan> {
        let path = format!(
            "/packages/{}/versions/{}.tar.gz",
            archive.name,
            path::encoded(&archive.version)
        );
        let (key, expected_digest) = match &archive.sha256 {
            Some(hex) => (
                format!("{path}?sha256={hex}"),
                Some(hex.parse::<Digest>().map_err(|_| Error::NotFound)?),
            ),
            None => (path.clone(), None),
        };
        Ok(Plan {
            key: CacheKey::new(key),
            class: Class::Immutable,
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url: format!("{}{path}", self.config.upstream),
                headers: Headers::new(),
            }],
            expected_digest,
            rewrite: false,
            group: Some(archive.name.to_owned()),
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }
}

impl cachedaddy_api::Protocol for Pub {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        // `dart pub publish` starts with a GET of `/api/packages/versions/new`: refused with a
        // message it prints, as every write is.
        if !matches!(request.method, Method::Get | Method::Head) || request.path == PUBLISH {
            return Err(read_only());
        }
        let target = path::target(&request.path, request.query.as_deref())?;
        // The query is dropped but for an archive's digest: the API takes none.
        Ok(match target {
            Target::Listing(name) => self.document(&request.path, name, true),
            Target::Advisories(name) => self.document(&request.path, name, false),
            Target::Version(version) => {
                let path = format!(
                    "/api/packages/{}/versions/{}",
                    version.name,
                    path::encoded(&version.version)
                );
                self.document(&path, version.name, true)
            }
            Target::Archive(archive) => self.archive(&archive)?,
        })
    }

    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let base = request.base_url.as_str();
        let body = match path::target(&request.path, None)? {
            Target::Listing(name) => listing::rewrite(&document.body, base, name)?,
            Target::Version(version) => {
                listing::rewrite_version(&document.body, base, version.name)?
            }
            _ => return Err(Error::Invalid("only listings are rewritten".to_owned())),
        };
        Ok(Document {
            headers: document.headers,
            body: Bytes::from(body),
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// An archive asked for without its digest is verified against its listing's
    /// `archive_sha256`, fetched through the cache when it is not cached.
    fn checksum_documents(&self, request: &Request, _plan: &Plan) -> Vec<ChecksumDocument> {
        match path::target(&request.path, request.query.as_deref()) {
            Ok(Target::Archive(archive)) if archive.sha256.is_none() => vec![ChecksumDocument {
                path: archive.listing(),
                headers: Headers::new(),
                fetch: true,
            }],
            _ => Vec::new(),
        }
    }

    fn document_checksums(
        &self,
        request: &Request,
        _source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        match path::target(&request.path, None) {
            Ok(Target::Archive(archive)) => listing::checksum(&document.body, &archive.version)
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The spec's error object (*Rejecting Requests*), which `dart pub` prints the message of,
    /// coded as pub.dev codes the same status where it has one.
    fn error_document(&self, _path: &str, status: u16, message: &str) -> Option<Document> {
        let code = match status {
            400 => "InvalidInput",
            401 => "MissingAuthentication",
            403 => "InsufficientPermissions",
            404 => "NotFound",
            405 => "MethodNotAllowed",
            429 => "RateLimit",
            _ => "Error",
        };
        let body = serde_json::json!({ "error": { "code": code, "message": message } });
        let mut headers = Headers::new();
        headers.append("content-type", API_TYPE);
        Some(Document {
            headers,
            body: Bytes::from(body.to_string()),
        })
    }

    fn compressible(&self, plan: &Plan) -> bool {
        matches!(plan.class, Class::Mutable { .. })
    }

    /// A listing and a version document list versions; an archive is one version's artefact,
    /// dated by its package's listing.
    fn aged(&self, request: &Request, _plan: &Plan) -> Option<Aged> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return None;
        }
        let listing = |name: &str| {
            Some(Aged::Listing(Listing {
                package: name.to_owned(),
                source: None,
                view: String::new(),
            }))
        };
        match path::target(&request.path, request.query.as_deref()).ok()? {
            Target::Listing(name) => listing(name),
            Target::Version(version) => listing(version.name),
            Target::Archive(archive) => Some(Aged::Artefact(Artefact {
                package: archive.name.to_owned(),
                listing: Source::path(archive.listing()),
                version: archive.version,
                released: None,
            })),
            Target::Advisories(_) => None,
        }
    }

    /// Each version's `published` time; one without is let through: the field is pub.dev's own.
    fn release_times(
        &self,
        request: &Request,
        document: &Document,
        _sources: &[Sourced],
        _cutoff: SystemTime,
    ) -> Result<Releases> {
        let versions = match path::target(&request.path, None)? {
            Target::Version(_) => aged::version_times(&document.body)?,
            _ => aged::listing_times(&document.body)?,
        };
        Ok(Releases {
            versions,
            more: Vec::new(),
        })
    }

    /// A listing without its held versions; a held version's own document refused.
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
        match path::target(&request.path, None)? {
            // The version the document names, which is what was dated, whatever its path says.
            Target::Version(_)
                if aged::version_times(&document.body)?
                    .iter()
                    .any(|(version, _)| held.contains(version)) =>
            {
                Err(Error::NotFound)
            }
            Target::Listing(_) => Ok(Document {
                body: Bytes::from(aged::withhold_listing(&document.body, held)?),
                headers: document.headers,
            }),
            _ => Ok(document),
        }
    }

    /// An archive is one version of its package, for a cache's denylist.
    fn artefact_version(&self, request: &Request, _plan: &Plan) -> Option<(String, String)> {
        match path::target(&request.path, None).ok()? {
            Target::Archive(archive) => Some((archive.name.to_owned(), archive.version)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
