//! The Hugging Face Hub protocol of cachedaddy (`type = "huggingface"`): a read-only
//! pull-through cache of the Hub's file downloads and the API documents its clients read on the
//! way. `huggingface_hub` (and so the `hf` CLI, `transformers` and `sentence-transformers`) use
//! it with `HF_ENDPOINT=<cache>`. Git and Git LFS clones of Hub repositories go through a `git`
//! cache instead.
//!
//! The cache's own layout, below its prefix, is the Hub's:
//!
//! | Path | What | Class |
//! |---|---|---|
//! | `/<repo>/resolve/<commit>/<file>` | a file at a commit | immutable, verified by its LFS SHA-256 |
//! | `/<repo>/resolve/<branch or tag>/<file>` | the same, at the commit the revision names | planned from `/api/<kind>s/<repo>/revision/<rev>`, then as above |
//! | `/api/<kind>s/<repo>[/revision/<rev>]`, `/api/<kind>s/<repo>/refs` | repository information | mutable, `metadata_ttl` (1 minute) |
//! | `/api/<kind>s/<repo>/tree/<rev>[/<path>]` | a page of a file listing | mutable, `metadata_ttl`, rewritten |
//!
//! `<repo>` is `<namespace>/<name>` (or one name for the oldest models), after `datasets/`,
//! `spaces/` or `kernels/` for those kinds; `<kind>s` is `models`, `datasets`, `spaces` or
//! `kernels`. Everything else is 404, and only `GET` and `HEAD` are served.
//!
//! **A file.** The Hub answers a file's URL with its commit (`X-Repo-Commit`), its `ETag` and size
//! (`X-Linked-Etag`, `X-Linked-Size`: the SHA-256 for a file in LFS, the git blob's SHA-1
//! otherwise) and, for a file in LFS, a redirect to its storage CDN; `huggingface_hub` reads them
//! from a `HEAD` and needs the commit and an `ETag` to download at all. The core follows the
//! redirect and carries those three fields from the Hub's answer onto the CDN's
//! ([`Protocol::redirect_fields`]), so they are stored with the file and served exactly as the
//! Hub sent them; the SHA-256 is checked as the file streams in. A file is kept by its commit
//! and path: the same file at a branch is planned from the revision's document (one small API
//! answer, cached for `metadata_ttl`), so every client of the branch gets the commit's copy.
//! The Hub's Xet fields (`X-Xet-Hash`, its `Link`s) are never served, so clients download with a
//! plain `GET` through the cache, and an upstream 404's `X-Error-Code` and `X-Repo-Commit` are
//! kept, which clients read to tell a missing file from a missing revision.
//!
//! **Credentials.** The cache fetches as itself: anonymously, or with the token in its
//! `fetch.headers`, which goes to the Hub alone, never to the CDN. A client's own token is never
//! sent upstream (the core strips it), so nothing one client's token can read is ever served to
//! another: what the cache holds is what its own identity reads. A private or gated repository
//! the cache's identity cannot read is answered with the Hub's 401 or 403.

mod config;
mod describe;
mod path;
mod tree;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, Budget, CacheKey, Checksum, Class, Document, Error, Headers, Method, Plan, Protocol,
    Refusal, Request, Result, UpstreamRequest,
};
use serde::Deserialize;

pub use config::HuggingFaceConfig;

use crate::path::{File, Path, Repo, is_commit};

/// The factory, registered as `type = "huggingface"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn Protocol;
    type Config = HuggingFaceConfig;
    const TYPE: &'static str = "huggingface";

    fn build(&self, config: HuggingFaceConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(HuggingFace::new(config)) as Arc<Self::Plugin>) })
    }
}

/// The Hub's host, whose storage hosts [`STORAGE_HOSTS`] are.
pub const HUB: &str = "huggingface.co";

/// The hosts the Hub redirects a file in LFS to: its CDN and Xet storage bridges, all below
/// `hf.co` (`us.aws.cdn.hf.co`, `cas-bridge.xethub.hf.co`, `cdn-lfs.hf.co`), and the older
/// `cdn-lfs.huggingface.co`.
pub const STORAGE_HOSTS: [&str; 2] = ["*.hf.co", "*.huggingface.co"];

/// The fields the Hub names a file by on its redirect to the CDN.
const FILE_FIELDS: [&str; 3] = ["x-repo-commit", "x-linked-etag", "x-linked-size"];

/// The fields stored and served besides the core's: a file's, the reason of a 404
/// (`X-Error-Code`, `X-Error-Message`), and a listing's next page (`Link`).
const STORED_FIELDS: [&str; 6] = [
    "x-repo-commit",
    "x-linked-etag",
    "x-linked-size",
    "x-error-code",
    "x-error-message",
    "link",
];

/// One `huggingface` cache.
#[derive(Debug)]
pub struct HuggingFace {
    config: HuggingFaceConfig,
    /// [`STORAGE_HOSTS`] for the Hub itself; none for another upstream (`fetch.redirect_hosts`).
    storage_hosts: Vec<String>,
}

/// The part of a revision's document the cache reads.
#[derive(Deserialize)]
struct Revision {
    sha: Option<String>,
}

impl HuggingFace {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: HuggingFaceConfig) -> Self {
        let storage_hosts = if config.host() == HUB {
            STORAGE_HOSTS.iter().map(|&host| host.to_owned()).collect()
        } else {
            Vec::new()
        };
        Self {
            config,
            storage_hosts,
        }
    }

    fn get(&self, path: &str, query: Option<&str>) -> UpstreamRequest {
        let mut url = format!("{}{path}", self.config.upstream);
        if let Some(query) = query {
            url.push('?');
            url.push_str(query);
        }
        UpstreamRequest {
            method: Method::Get,
            url,
            headers: Headers::new(),
        }
    }

    /// The plan for `file` at `revision`, as it is kept: immutable at a commit, mutable at a
    /// branch or tag (when the commit it names is out of reach).
    fn file_plan(&self, file: &File, revision: &str) -> Plan {
        let path = file.path_at(revision);
        let class = if is_commit(revision) {
            Class::Immutable
        } else {
            Class::Mutable {
                ttl: self.config.metadata_ttl.0,
            }
        };
        Plan {
            key: CacheKey::new(path.clone()),
            class,
            upstreams: vec![self.get(&path, None)],
            expected_digest: None,
            rewrite: false,
            group: Some(file.repo.group()),
            fresh_after: Vec::new(),
            stats_type: None,
        }
    }

    fn api_plan(&self, request: &Request, repo: &Repo, document: &path::Document) -> Plan {
        let mut key = request.path.clone();
        if let Some(query) = &request.query {
            key.push('?');
            key.push_str(query);
        }
        Plan {
            key: CacheKey::new(key),
            class: Class::Mutable {
                ttl: self.config.metadata_ttl.0,
            },
            upstreams: vec![self.get(&request.path, request.query.as_deref())],
            expected_digest: None,
            rewrite: *document == path::Document::Tree,
            group: Some(repo.group()),
            fresh_after: Vec::new(),
            stats_type: None,
        }
    }

    /// The file `request` asks for; [`Error::NotFound`] for anything else.
    fn file(request: &Request) -> Result<File> {
        match path::parse(&request.path) {
            Some(Path::File(file)) => Ok(file),
            _ => Err(Error::NotFound),
        }
    }
}

/// Whether `plan` fetches a file (not an API document).
fn is_file(plan: &Plan) -> bool {
    !plan.key.as_str().starts_with("/api/")
}

impl Protocol for HuggingFace {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "this Hugging Face Hub cache is read-only".to_owned(),
            ));
        }
        match path::parse(&request.path).ok_or(Error::NotFound)? {
            // A file's URL takes no query (a browser's `?download=true` changes only how it is
            // named): it is dropped.
            Path::File(file) if is_commit(&file.revision) => {
                Ok(self.file_plan(&file, &file.revision))
            }
            Path::File(file) => Ok(Plan {
                key: CacheKey::new(file.path_at(&file.revision)),
                class: Class::Dependent,
                upstreams: Vec::new(),
                expected_digest: None,
                rewrite: false,
                group: Some(file.repo.group()),
                fresh_after: Vec::new(),
                stats_type: None,
            }),
            Path::Api { repo, document } => {
                if !request.query.as_deref().is_none_or(path::query_ok) {
                    return Err(Error::NotFound);
                }
                Ok(self.api_plan(request, &repo, &document))
            }
        }
    }

    /// A file at a branch or tag depends on the revision's document, which names its commit.
    fn dependency(&self, request: &Request) -> Result<String> {
        Ok(Self::file(request)?.revision_document())
    }

    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        let file = Self::file(request)?;
        let revision: Revision = serde_json::from_slice(&dependency.body)
            .map_err(|e| Error::Invalid(format!("not a revision's JSON: {e}")))?;
        let commit = revision
            .sha
            .filter(|sha| is_commit(sha))
            .ok_or_else(|| Error::Invalid("it names no commit (`sha`)".to_owned()))?;
        Ok(self.file_plan(&file, &commit))
    }

    /// Without the revision's document (too large, refused, or upstream has no such revision
    /// or repository), the file is fetched at its branch or tag and kept for `metadata_ttl`:
    /// the Hub's own answer, a 404 with its `X-Error-Code` included, reaches the client.
    fn unresolved(&self, request: &Request) -> Option<Plan> {
        let file = Self::file(request).ok()?;
        Some(self.file_plan(&file, &file.revision))
    }

    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        if !matches!(
            path::parse(&request.path),
            Some(Path::Api {
                document: path::Document::Tree,
                ..
            })
        ) {
            return Err(Error::Invalid(
                "only a file listing is rewritten".to_owned(),
            ));
        }
        let body = tree::without_xet(&document.body)
            .map_err(|why| Error::Invalid(format!("the file listing is {why}")))?;
        let mut headers = Headers::new();
        headers.append(
            "content-type",
            document
                .headers
                .get("content-type")
                .unwrap_or("application/json; charset=utf-8"),
        );
        if let Some(link) = document.headers.get("link") {
            headers.append(
                "link",
                tree::link(link, &self.config.upstream, &request.base_url),
            );
        }
        Ok(Document {
            headers,
            body: body.into(),
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    fn redirect_hosts(&self, _upstream: &UpstreamRequest) -> &[String] {
        &self.storage_hosts
    }

    fn redirect_fields(&self, _upstream: &UpstreamRequest) -> &'static [&'static str] {
        &FILE_FIELDS
    }

    fn stored_fields(&self) -> &'static [&'static str] {
        &STORED_FIELDS
    }

    /// A file in LFS is checked against the SHA-256 its `X-Linked-Etag` names; a file in git
    /// names its git blob's SHA-1 there (or nothing), which is not a digest of its bytes alone.
    fn answer_checksums(&self, plan: &Plan, headers: &Headers) -> Vec<Checksum> {
        if !is_file(plan) {
            return Vec::new();
        }
        headers
            .get("x-linked-etag")
            .map(|etag| etag.trim().trim_start_matches("W/").trim_matches('"'))
            .filter(|etag| etag.len() == 64)
            .and_then(Checksum::from_hex)
            .into_iter()
            .collect()
    }

    /// The Hub answers 401 for a private, gated or missing repository the cache's identity
    /// cannot read (403 for a token without access): the client gets the same status, which
    /// `huggingface_hub` reports as a repository it cannot access, remembered for the negative
    /// TTL like a 404.
    /// The Hub's anonymous limits per address, over fixed 5-minute windows: 3,000 requests to
    /// its resolvers (every URL with a `/resolve/` segment) and 500 to its API
    /// (<https://huggingface.co/docs/hub/rate-limits>). Only on huggingface.co itself; the core
    /// drops them when the cache's `fetch.headers` (a token) go to it.
    fn upstream_budget(&self, upstream: &UpstreamRequest) -> Option<Budget> {
        let path = Budget::path_on(&upstream.url, config::DEFAULT_UPSTREAM)?;
        let window = Duration::from_mins(5);
        if path.contains("/resolve/") {
            Some(Budget::per("huggingface-resolvers", 3000, window))
        } else if path.starts_with("/api/") {
            Some(Budget::per("huggingface-api", 500, window))
        } else {
            None
        }
    }

    fn upstream_refused(&self, _plan: &Plan, status: u16) -> Option<Refusal> {
        Some(Refusal {
            status,
            message: format!(
                "the Hub refused this cache ({status}): the repository is private, gated or \
                 does not exist, and the cache reads it only with its own credentials, never a \
                 client's"
            ),
        })
    }

    /// Metadata is JSON; a file may be an archive or weights already compressed.
    fn compressible(&self, plan: &Plan) -> bool {
        !is_file(plan)
    }
}

#[cfg(test)]
mod tests;
