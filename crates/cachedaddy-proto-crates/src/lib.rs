//! The cargo registry protocol of cachedaddy (`type = "crates"`, R7): a read-only pull-through
//! cache of a sparse registry (crates.io's `index.crates.io` and `static.crates.io` by default,
//! or any registry speaking the sparse protocol).
//!
//! - **`config.json`** (`/index/config.json`) is fetched from the index and rewritten so its `dl`
//!   names the cache, through the alias the client used, with cargo's `{sha256-checksum}` marker
//!   in the path: every crate request then names the digest it must have. Its `api` names the
//!   cache too (or is dropped, with `online = "refuse"`), and `auth-required` is the cache's own.
//!   Mutable, fresh for `index_ttl` (a minute).
//! - **Index files** (`/index/se/rd/serde`, `/index/3/a/abc`, `/index/1/a`) are mutable, fresh
//!   for `index_ttl`, then revalidated with the index's `ETag`; cargo's own `If-None-Match` is
//!   answered 304 by the cache. They are compressible text. The index is also served at the
//!   cache's root, so `sparse+https://<cache>/` works as well as `.../index/`.
//! - **Crate files** (`/crates/<name>/<version>/<sha256>/download`) are immutable (a registry
//!   never lets a version be published twice) and verified against the SHA-256 the path names,
//!   the `cksum` cargo read from the index. The checksum is part of the key, so a request naming
//!   a wrong one fails alone. `/crates/<name>/<version>/download` (cargo's default shape, and a
//!   common mirror's `dl`) is an entry of its own, unverified by the cache; every entry of one
//!   crate shares its blob.
//! - **The web API** (`/api/v1/...`): `cargo search` is forwarded uncached, or refused with
//!   `online = "refuse"`; every other call needs the user's token, which the cache never sends
//!   upstream: writes (publish, unyank, owner changes) are 405, other reads 404, each worded as
//!   the API's `{"errors": [{"detail": ...}]}`, which cargo prints. Without asking upstream
//!   (R43).

mod aged;
mod config;
mod describe;
mod path;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Artefact, BoxFuture, Bytes, CacheKey, Class, Document, Error, Headers, Listing, Method,
    Plan, Releases, Request, Result, Source, Sourced, UpstreamRequest,
};

pub use config::{Base, CratesConfig, Download, Online};

use path::Target;

/// The factory, registered as `type = "crates"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = CratesConfig;
    const TYPE: &'static str = "crates";
    // cargo allows two connections per host: over HTTP/1.1 a resolution's requests queue
    // behind them, over HTTP/2 they share one connection (the docs, *crates*).
    const HTTP_VERSION: Option<cachedaddy_api::HttpVersion> =
        Some(cachedaddy_api::HttpVersion::Http2);

    fn build(&self, config: CratesConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Crates::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `crates` cache.
#[derive(Debug)]
pub struct Crates {
    config: CratesConfig,
}

/// The search endpoint, `cargo search`'s only call.
const SEARCH: &str = "/api/v1/crates";

impl Crates {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: CratesConfig) -> Self {
        Self { config }
    }

    const fn index(&self) -> Class {
        Class::Mutable {
            ttl: self.config.index_ttl.0,
        }
    }

    /// The request for a file of the index, sent as cargo sends it: `Accept: text/plain` and
    /// `cargo-protocol: version=1` (cargo's `http_remote.rs`), so a registry that tells sparse
    /// clients apart by it answers the cache as it answers cargo.
    fn index_request(&self, below: &str) -> UpstreamRequest {
        let mut headers = Headers::new();
        headers.append("accept", "text/plain");
        headers.append("cargo-protocol", "version=1");
        UpstreamRequest {
            method: Method::Get,
            url: format!("{}/{below}", self.config.index.as_str()),
            headers,
        }
    }

    /// The registry's web API: only `cargo search` goes upstream.
    fn api(&self, request: &Request, path: &str) -> Result<Plan> {
        let read = matches!(request.method, Method::Get | Method::Head);
        if !read {
            return Err(read_only());
        }
        let api = match &self.config.api {
            Some(api) if path == SEARCH && self.config.online == Online::PassThrough => api,
            _ => return Err(Error::NotFound),
        };
        let query = request.query.as_deref().filter(|query| !query.is_empty());
        let url = match query {
            Some(query) => format!("{}{path}?{query}", api.as_str()),
            None => format!("{}{path}", api.as_str()),
        };
        let mut headers = Headers::new();
        if let Some(accept) = request.headers.get("accept") {
            headers.append("accept", accept);
        }
        Ok(Plan {
            key: CacheKey::new(path),
            class: Class::PassThrough,
            upstreams: vec![UpstreamRequest {
                method: request.method,
                url,
                headers,
            }],
            expected_digest: None,
            rewrite: false,
            group: None,
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    /// The cache's own `dl`: below `base_url`, the checksum in the path, so every crate request
    /// names the digest the cache verifies.
    fn dl(base_url: &str) -> String {
        format!("{base_url}/crates/{{crate}}/{{version}}/{{sha256-checksum}}/download")
    }
}

/// A write: answered 405, worded as the API's errors so cargo prints the reason.
fn read_only() -> Error {
    Error::Unsupported(
        "this crates cache is read-only: publish, yank, owner and other API calls go to the \
         registry itself (`--registry crates-io`)"
            .to_owned(),
    )
}

impl cachedaddy_api::Protocol for Crates {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base, self.config.auth_required)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        let read = matches!(request.method, Method::Get | Method::Head);
        // Index and crate paths take no query: cargo sends none, and it would change nothing
        // the registry answers.
        Ok(match path::target(&request.path)? {
            Target::Api(path) => return self.api(request, path),
            _ if !read => return Err(read_only()),
            Target::Config => Plan {
                key: CacheKey::new("/index/config.json"),
                class: self.index(),
                upstreams: vec![self.index_request("config.json")],
                expected_digest: None,
                rewrite: true,
                group: None,
                fresh_after: Vec::new(),
                stats_type: None,
            },
            Target::Index(below, name) => Plan {
                key: CacheKey::new(format!("/index/{below}")),
                class: self.index(),
                upstreams: vec![self.index_request(below)],
                expected_digest: None,
                rewrite: false,
                group: Some(name.to_owned()),
                fresh_after: Vec::new(),
                stats_type: None,
            },
            Target::Crate {
                name,
                version,
                checksum,
            } => {
                let download = &self.config.download;
                if download.needs_checksum() && checksum.is_none() {
                    // The upstream's own `dl` needs the checksum, and this shape has none.
                    return Err(Error::NotFound);
                }
                let sha = checksum.map_or_default(|digest| digest.to_string());
                // The checksum is part of the key: a request naming a wrong one is a fetch of
                // its own, which fails alone, and never fails the fetch of a client naming the
                // right one. Both are one blob, stored by content.
                let key = if sha.is_empty() {
                    format!("/crates/{name}/{version}")
                } else {
                    format!("/crates/{name}/{version}/{sha}")
                };
                Plan {
                    key: CacheKey::new(key),
                    class: Class::Immutable,
                    upstreams: vec![UpstreamRequest {
                        method: Method::Get,
                        url: download.url(name, &version, &sha),
                        headers: Headers::new(),
                    }],
                    expected_digest: checksum,
                    rewrite: false,
                    group: Some(name.to_ascii_lowercase()),
                    fresh_after: Vec::new(),
                    stats_type: None,
                }
            }
        })
    }

    /// `config.json`: `dl` names the cache, `api` the cache (or is dropped), `auth-required`
    /// is the cache's. Every other key is kept.
    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        if path::target(&request.path)? != Target::Config {
            return Err(Error::Invalid("only config.json is rewritten".to_owned()));
        }
        let mut config: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&document.body).map_err(|error| {
                Error::Invalid(format!(
                    "the index's config.json is not a JSON object: {error}"
                ))
            })?;
        if !config.get("dl").is_some_and(serde_json::Value::is_string) {
            return Err(Error::Invalid(
                "the index's config.json has no `dl`".to_owned(),
            ));
        }
        let base = request.base_url.as_str();
        config.insert("dl".to_owned(), Self::dl(base).into());
        let api = self.config.api.is_some() && self.config.online == Online::PassThrough;
        if api {
            config.insert("api".to_owned(), base.into());
        } else {
            config.remove("api");
        }
        if self.config.auth_required {
            config.insert("auth-required".to_owned(), true.into());
        } else {
            config.remove("auth-required");
        }
        let body = serde_json::to_vec(&config).map_err(|error| Error::Other(Box::new(error)))?;
        let mut headers = Headers::new();
        headers.append("content-type", "application/json");
        for (name, value) in document.headers.iter() {
            if name != "content-type" {
                headers.append(name, value);
            }
        }
        Ok(Document {
            headers,
            body: Bytes::from(body),
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// An index file is a listing of its crate's versions, dated by each line's `pubtime`; a
    /// crate file is an artefact of one version, dated by its index file.
    fn aged(&self, request: &Request, _plan: &Plan) -> Option<Aged> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return None;
        }
        match path::target(&request.path).ok()? {
            Target::Index(_, name) => Some(Aged::Listing(Listing {
                package: name.to_ascii_lowercase(),
                source: None,
                view: String::new(),
            })),
            Target::Crate { name, version, .. } => {
                let lower = name.to_ascii_lowercase();
                Some(Aged::Artefact(Artefact {
                    listing: Source::path(format!("/index/{}/{lower}", path::prefix(&lower))),
                    package: lower,
                    version,
                    released: None,
                }))
            }
            Target::Config | Target::Api(_) => None,
        }
    }

    fn release_times(
        &self,
        _request: &Request,
        document: &Document,
        _sources: &[Sourced],
        _cutoff: SystemTime,
    ) -> Result<Releases> {
        Ok(Releases {
            versions: aged::release_times(&document.body)?,
            more: Vec::new(),
        })
    }

    fn withhold(
        &self,
        _request: &Request,
        document: Document,
        _sources: &[Sourced],
        held: &[String],
    ) -> Result<Document> {
        if held.is_empty() {
            return Ok(document);
        }
        Ok(Document {
            body: Bytes::from(aged::withhold(&document.body, held)?),
            headers: document.headers,
        })
    }

    /// Crate names in lowercase, as index files name them.
    fn package_name(&self, name: &str) -> String {
        name.to_ascii_lowercase()
    }

    /// `config.json` and the index files, plain text and JSON lines. Never a crate file, which
    /// cargo checks against its `cksum`.
    fn compressible(&self, plan: &Plan) -> bool {
        matches!(plan.class, Class::Mutable { .. })
    }

    /// An error on the web API is worded as the API words its own (the Cargo book's *Web API*),
    /// `{"errors": [{"detail": ...}]}`, which cargo prints. The index and crate files keep the
    /// core's text, which cargo prints as the body of a failed download.
    fn error_document(&self, path: &str, _status: u16, message: &str) -> Option<Document> {
        if !path.starts_with("/api/") {
            return None;
        }
        let mut headers = Headers::new();
        headers.append("content-type", "application/json");
        Some(Document {
            headers,
            body: Bytes::from(serde_json::json!({ "errors": [{ "detail": message }] }).to_string()),
        })
    }
}

#[cfg(test)]
mod tests;
