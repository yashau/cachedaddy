//! The `RubyGems` protocol of cachedaddy (`type = "rubygems"`): a read-only pull-through cache of
//! a gem server (RubyGems.org by default) as Bundler and `RubyGems` read it, the compact index
//! first (the `RubyGems` guides: *Compact Index API*).
//!
//! - **`/versions`** lists every gem's versions with the MD5 of its info file. It is appended to
//!   between monthly rewrites, and clients keep a copy and ask for what was added with
//!   `Range: bytes=<size - 1>-` and `If-None-Match`: the cache serves it whole from its own copy,
//!   by range, with upstream's `ETag` (the file's MD5, which Bundler 2.4 checks the file
//!   against) and `Repr-Digest` (the whole file's SHA-256, which Bundler 2.5 and later check
//!   the appended file against, refetching it whole without one). Never coded, since a range
//!   of one coding is no range of another. Mutable, fresh for `full_index_ttl` (5 minutes), and
//!   revalidated the same way (`append_only`): only what follows the copy is fetched, checked
//!   against the whole file's digest, and a rewrite fetched whole.
//! - **`/info/<gem>`** lists one gem's versions with their dependencies and the SHA-256 of each
//!   `.gem` (`checksum:`), and in RubyGems.org's format their release times (`created_at:`).
//!   Served as `/versions` is, fresh for `index_ttl` (a minute).
//! - **`/names`** and the Marshal indexes (`/specs.4.8.gz`, `/latest_specs.4.8.gz`,
//!   `/prerelease_specs.4.8.gz`, read by `RubyGems` without a compact index and by `gem sources
//!   --add`) are mutable, fresh for `full_index_ttl`.
//! - **Gems** (`/gems/<name>-<version>[-<platform>].gem`) are immutable and verified against the
//!   `checksum` their gem's info file gives, fetched through the cache. Gem specifications
//!   (`/quick/Marshal.4.8/<file>.gemspec.rz`) are immutable, and unverified: nothing publishes
//!   their digest.
//! - **Writes** (`gem push`, `gem yank`, owner changes: anything but `GET` and `HEAD`) are 405,
//!   without asking upstream; any other path is 404.
//!
//! With a minimum release age, each `/info/<gem>` is served without the lines of the versions
//! still held (dated by their `created_at`), every other byte kept, with an `ETag` that is its
//! own MD5 and a `Repr-Digest` of its own; a held version's gem and gemspec are 404. `/versions`
//! is served as upstream wrote it: its MD5 for a gem with a held version then differs from the
//! info file a client gets, so the client asks for that info file again on each run, and the
//! cache answers 304.

mod config;
mod describe;
mod index;
mod path;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Artefact, BoxFuture, Bytes, CacheKey, Checksum, ChecksumDocument, Class, Document, Error,
    Headers, Listing, Method, Plan, Releases, Request, Result, Source, Sourced, UpstreamRequest,
};

pub use config::RubyGemsConfig;

use path::Target;

/// The factory, registered as `type = "rubygems"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = RubyGemsConfig;
    const TYPE: &'static str = "rubygems";

    fn build(&self, config: RubyGemsConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(RubyGems::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `rubygems` cache.
#[derive(Debug)]
pub struct RubyGems {
    config: RubyGemsConfig,
}

/// The upstream fields kept with an entry and served with it: the compact index's digests of
/// the whole file (RFC 9530's `Repr-Digest`, and the older `Digest`, which RubyGems.org still
/// sends), so a client that appended a range to its copy can check the result.
const DIGEST_FIELDS: [&str; 2] = ["repr-digest", "digest"];

impl RubyGems {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: RubyGemsConfig) -> Self {
        Self { config }
    }

    fn upstream(&self, path: &str) -> UpstreamRequest {
        UpstreamRequest {
            method: Method::Get,
            url: format!("{}{path}", self.config.upstream),
            headers: Headers::new(),
        }
    }

    fn plan(&self, path: &str, class: Class, group: Option<&str>) -> Plan {
        Plan {
            key: CacheKey::new(path),
            class,
            upstreams: vec![self.upstream(path)],
            expected_digest: None,
            rewrite: false,
            group: group.map(str::to_owned),
            fresh_after: Vec::new(),
            stats_type: None,
        }
    }
}

/// A write: answered 405.
fn read_only() -> Error {
    Error::Unsupported(
        "this gem server is a read-only cache: push, yank and owner changes go to the gem server \
         itself (`gem push --host`)"
            .to_owned(),
    )
}

/// The gem and version a gem's or gemspec's file name most likely names.
fn artefact(file: &str) -> Option<path::Split<'_>> {
    path::splits(file).into_iter().next()
}

impl cachedaddy_api::Protocol for RubyGems {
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
        let full = Class::Mutable {
            ttl: self.config.full_index_ttl.0,
        };
        let path = request.path.as_str();
        // The query is dropped: no client sends one, and a gem server answers none.
        Ok(match path::target(path)? {
            Target::Versions | Target::Names | Target::Specs(_) => self.plan(path, full, None),
            Target::Info(name) => self.plan(path, index, Some(name)),
            Target::Gem(file) | Target::Gemspec(file) => self.plan(
                path,
                Class::Immutable,
                artefact(file).map(|split| split.name),
            ),
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    fn stored_fields(&self) -> &'static [&'static str] {
        &DIGEST_FIELDS
    }

    /// `/versions` and the info files are appended to between rewrites, as Bundler fetches them:
    /// a stale copy is revalidated by what follows it, checked against the whole file's
    /// `Repr-Digest`.
    fn append_only(&self, plan: &Plan) -> bool {
        let key = plan.key.as_str();
        key == "/versions" || key.starts_with("/info/")
    }

    /// A gem is verified against the `checksum` of its version in its gem's info file, fetched
    /// through the cache when it is not cached (Bundler reads it before any gem, so it usually
    /// is). Each way the file name splits is tried, the likeliest first and fetched; the others
    /// only when cached.
    fn checksum_documents(&self, request: &Request, _plan: &Plan) -> Vec<ChecksumDocument> {
        let Ok(Target::Gem(file)) = path::target(&request.path) else {
            return Vec::new();
        };
        path::splits(file)
            .into_iter()
            .enumerate()
            .map(|(rank, split)| ChecksumDocument {
                path: format!("/info/{}", split.name),
                headers: Headers::new(),
                fetch: rank == 0,
            })
            .collect()
    }

    fn document_checksums(
        &self,
        request: &Request,
        source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        let Ok(Target::Gem(file)) = path::target(&request.path) else {
            return Vec::new();
        };
        let Some(name) = source.path.strip_prefix("/info/") else {
            return Vec::new();
        };
        let Some(version) = file
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('-'))
        else {
            return Vec::new();
        };
        index::checksum(&document.body, version)
            .into_iter()
            .collect()
    }

    /// An info file is a listing of its gem's versions, dated by each line's `created_at`; a
    /// gem and its gemspec are an artefact of one version, dated by the info file.
    fn aged(&self, request: &Request, _plan: &Plan) -> Option<Aged> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return None;
        }
        match path::target(&request.path).ok()? {
            Target::Info(name) => Some(Aged::Listing(Listing {
                package: name.to_owned(),
                source: None,
                view: String::new(),
            })),
            Target::Gem(file) | Target::Gemspec(file) => {
                let split = artefact(file)?;
                Some(Aged::Artefact(Artefact {
                    package: split.name.to_owned(),
                    version: split.version.to_owned(),
                    released: None,
                    listing: Source::path(format!("/info/{}", split.name)),
                }))
            }
            Target::Versions | Target::Names | Target::Specs(_) => None,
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
            versions: index::release_times(&document.body)?,
            more: Vec::new(),
        })
    }

    /// The info file without the held versions' lines, and its digest fields made again: a
    /// client checks its copy against them.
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
        let body = index::withhold(&document.body, held)?;
        let mut headers = Headers::new();
        for (name, value) in document.headers.iter() {
            if !DIGEST_FIELDS.contains(&name) {
                headers.append(name, value);
            }
        }
        headers.append("repr-digest", index::repr_digest(&body));
        Ok(Document {
            headers,
            body: Bytes::from(body),
        })
    }

    /// An info file's MD5, as RubyGems.org's `ETag` is: Bundler 2.4 refuses an info file whose
    /// MD5 is not its `ETag`.
    fn written_etag(&self, plan: &Plan, body: &[u8]) -> Option<String> {
        plan.key
            .as_str()
            .starts_with("/info/")
            .then(|| index::etag(body))
    }

    /// The version without its platform or content address, so a denied version is denied on
    /// every platform it was published for.
    fn version_name(&self, version: &str) -> String {
        let version = version.trim();
        version
            .split_once('-')
            .map_or(version, |(number, _)| number)
            .to_owned()
    }
}

#[cfg(test)]
mod tests;
