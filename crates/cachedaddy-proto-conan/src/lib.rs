//! The conan protocol of cachedaddy (`type = "conan"`): a read-only pull-through cache of a Conan
//! 2 remote (`ConanCenter` by default) as the Conan client reads it, its REST API with revisions
//! (`conan remote add cache https://cache.example.org/conan`).
//!
//! - **`/v1/ping`** is answered by the cache: `X-Conan-Server-Capabilities: revisions`, the one
//!   capability a Conan 2 client needs. Uploads' capabilities (`checksum_deploy`) are never
//!   claimed.
//! - **Revision lists and `latest` pointers** of a recipe or of a package
//!   (`<recipe>/revisions`, `<recipe>/latest`, `.../packages/<id>/revisions`,
//!   `.../packages/<id>/latest`) and the **searches** (`/v2/conans/search?q=`, which version
//!   ranges resolve through, and a recipe's binaries with their settings, `<recipe>[/revisions/
//!   <rrev>]/search`) are mutable, fresh for `list_ttl`.
//! - **A revision's file list** (`.../files`) and its **`metadata/` files** are mutable, fresh for
//!   `files_ttl`: metadata may be added to a revision without making a new one.
//! - **A revision's other files** (`conanfile.py`, `conanmanifest.txt`, `conan_export.tgz`,
//!   `conan_sources.tgz`; `conaninfo.txt`, `conan_package.tgz`) are immutable: a revision is
//!   named by its content. Each is verified against the digests the remote's answer names
//!   (`X-Checksum-Sha256`, `X-Checksum-Sha1`, as Artifactory, which serves `ConanCenter`, sends).
//!   A revision's `conanmanifest.txt` is checked against its revision too ([`manifest`]), and a
//!   file it lists (`conanfile.py`, `conaninfo.txt`; not the archives, whose members it lists)
//!   against the MD5 it names the file by, on any remote: the one place MD5 is used, as a check
//!   of integrity where nothing stronger ties a file to its revision.
//! - **Logins**: `/v2/users/authenticate` hands the client back its own token, so a cache with
//!   client authentication works with `conan remote login`; nothing goes upstream.
//! - **Writes** (`conan upload`, `conan remove`: anything but `GET` and `HEAD`) are 405, never
//!   asked upstream; any other path is 404.

mod config;
mod describe;
mod manifest;
mod path;
mod query;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cachedaddy_api::{
    Algorithm, BoxFuture, Bytes, CacheKey, Checksum, ChecksumDocument, Class, Document, Error,
    Headers, Method, Plan, Request, Result, UpstreamRequest,
};

pub use config::ConanConfig;

use path::Target;

/// The capabilities the cache claims: revisions, which Conan 2 requires of every remote.
const CAPABILITIES: &str = "revisions";

/// The manifest a revision's files are listed in.
const MANIFEST: &str = "conanmanifest.txt";

/// The factory, registered as `type = "conan"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = ConanConfig;
    const TYPE: &'static str = "conan";

    fn build(&self, config: ConanConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Conan::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `conan` cache.
#[derive(Debug)]
pub struct Conan {
    config: ConanConfig,
}

/// Whether the plan's key is one file of a revision (no query, below `files/`).
fn is_file(key: &str) -> bool {
    path::target(key).is_ok_and(|target| target.file().is_some())
}

/// Whether a revision's `file` is one its manifest may list by MD5: neither the manifest
/// itself, nor a `metadata/` file (added after the revision was made), nor one of the archives
/// (`conan_export`, `conan_sources`, `conan_package`, `.tgz` or another compression), whose
/// members the manifest lists instead of them.
fn in_manifest(file: &str) -> bool {
    let stem = file.split('.').next().unwrap_or_default();
    file != MANIFEST
        && !file.starts_with("metadata/")
        && !matches!(stem, "conan_export" | "conan_sources" | "conan_package")
}

/// For a file of a revision its manifest may list ([`in_manifest`]): the revision's manifest's
/// path (a sibling of the file), and the file's name in it.
fn listed_in(path: &str) -> Option<(String, &str)> {
    let target = path::target(path).ok()?;
    let (_, file) = target.file()?;
    if !in_manifest(file) {
        return None;
    }
    // `.../files/`, and the file below it.
    let (files, file) = path.split_at_checked(path.len().checked_sub(file.len())?)?;
    files
        .ends_with("/files/")
        .then(|| (format!("{files}{MANIFEST}"), file))
}

impl Conan {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: ConanConfig) -> Self {
        Self { config }
    }

    /// The plan of `key` (a path and its query, below the cache and the remote alike).
    fn plan(&self, key: String, class: Class, rewrite: bool, group: Option<&str>) -> Plan {
        Plan {
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url: format!("{}{key}", self.config.upstream),
                headers: Headers::new(),
            }],
            key: CacheKey::new(key),
            class,
            expected_digest: None,
            rewrite,
            group: group.map(str::to_owned),
            fresh_after: Vec::new(),
            stats_type: None,
        }
    }

    fn synthesised(path: &str) -> Plan {
        Plan {
            key: CacheKey::new(path),
            class: Class::Synthesised,
            upstreams: Vec::new(),
            expected_digest: None,
            rewrite: false,
            group: None,
            fresh_after: Vec::new(),
            stats_type: None,
        }
    }

    const fn list(&self) -> Class {
        Class::Mutable {
            ttl: self.config.list_ttl.0,
        }
    }

    const fn files(&self) -> Class {
        Class::Mutable {
            ttl: self.config.files_ttl.0,
        }
    }
}

/// The token in a `Basic` credential: its password, or its user name when it has none.
fn basic_token(authorization: &str) -> Option<String> {
    let (scheme, encoded) = authorization.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(STANDARD.decode(encoded.trim()).ok()?).ok()?;
    let token = match decoded.split_once(':') {
        Some((_, password)) if !password.is_empty() => password,
        Some((user, _)) => user,
        None => decoded.as_str(),
    };
    (!token.is_empty()).then(|| token.to_owned())
}

impl cachedaddy_api::Protocol for Conan {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "this Conan remote is a read-only cache: `conan upload` and `conan remove` go to \
                 the remote itself"
                    .to_owned(),
            ));
        }
        let target = path::target(&request.path)?;
        let group = target.reference().map(|reference| reference.name);
        // The query is dropped, but the searches' own parameters.
        let with_query = |kept: &[&str]| match query::canonical(request.query.as_deref(), kept) {
            Some(query) => format!("{}?{query}", request.path),
            None => request.path.clone(),
        };
        Ok(match target {
            Target::Ping | Target::Authenticate | Target::CheckCredentials => {
                Self::synthesised(&request.path)
            }
            Target::Search => self.plan(with_query(&["q", "ignorecase"]), self.list(), false, None),
            Target::Packages(..) => {
                self.plan(with_query(&["list_only"]), self.list(), false, group)
            }
            Target::RecipeLatest(_)
            | Target::RecipeRevisions(_)
            | Target::PackageLatest(..)
            | Target::PackageRevisions(..) => {
                self.plan(request.path.clone(), self.list(), false, group)
            }
            Target::RecipeFiles(_, _, None) | Target::PackageFiles(.., None) => {
                self.plan(request.path.clone(), self.files(), false, group)
            }
            Target::RecipeFiles(_, revision, Some(file))
            | Target::PackageFiles(_, _, _, revision, Some(file)) => {
                if file.starts_with("metadata/") {
                    self.plan(request.path.clone(), self.files(), false, group)
                } else {
                    // A manifest passes through `rewrite`, which checks it and changes nothing.
                    let checked = file == MANIFEST && manifest::names_manifest(revision);
                    self.plan(request.path.clone(), Class::Immutable, checked, group)
                }
            }
        })
    }

    fn synthesise(&self, request: &Request) -> Result<Document> {
        let mut headers = Headers::new();
        let body = match path::target(&request.path)? {
            Target::Ping => {
                headers.append("x-conan-server-capabilities", CAPABILITIES);
                Bytes::new()
            }
            // The client's own token, which it then sends as `Bearer`: the cache issues none of
            // its own, and reaching here a credential was already accepted when the cache has
            // client authentication.
            Target::Authenticate => {
                let token = request
                    .headers
                    .get("authorization")
                    .and_then(basic_token)
                    .ok_or_else(|| {
                        Error::Unauthenticated(
                            "log in with a user name and a token (`conan remote login`)".to_owned(),
                        )
                    })?;
                headers.append("cache-control", "no-store");
                Bytes::from(token)
            }
            Target::CheckCredentials => {
                headers.append("cache-control", "no-store");
                Bytes::new()
            }
            _ => return Err(Error::NotFound),
        };
        headers.append("content-type", "text/plain; charset=utf-8");
        Ok(Document { headers, body })
    }

    /// A revision's manifest, served unchanged once its files are seen to sum to the revision
    /// it is served under.
    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        match path::target(&request.path)?.file() {
            Some((revision, MANIFEST)) => manifest::check(revision, &document.body)
                .map(|()| document)
                .map_err(|why| Error::Invalid(format!("the remote's {MANIFEST}: {why}"))),
            _ => Err(Error::Invalid("only a manifest is checked".to_owned())),
        }
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// The JSON documents; never a file, which Conan writes to disk as it comes and checks
    /// against its `Content-Length` unless it is gzip-coded.
    fn compressible(&self, plan: &Plan) -> bool {
        !matches!(plan.class, Class::Synthesised) && !is_file(plan.key.as_str())
    }

    /// `X-Checksum-Sha256` and `X-Checksum-Sha1` of a file, each only if it reads as a digest of
    /// its own algorithm.
    fn answer_checksums(&self, plan: &Plan, headers: &Headers) -> Vec<Checksum> {
        if !is_file(plan.key.as_str()) {
            return Vec::new();
        }
        [
            ("x-checksum-sha256", Algorithm::Sha256),
            ("x-checksum-sha1", Algorithm::Sha1),
        ]
        .into_iter()
        .filter_map(|(name, algorithm)| {
            Checksum::from_hex(headers.get(name)?.trim()).filter(|c| c.algorithm == algorithm)
        })
        .collect()
    }

    /// For a file its revision's manifest may list, MD5 beside the remote's SHA-256 and SHA-1:
    /// the manifest names it by nothing stronger.
    fn checksum_algorithms(&self, plan: &Plan) -> &'static [Algorithm] {
        if listed_in(plan.key.as_str()).is_some() {
            &[Algorithm::Sha1, Algorithm::Sha256, Algorithm::Md5]
        } else {
            &Algorithm::STRONG
        }
    }

    /// A file its revision's manifest may list is checked against the MD5 the manifest names it
    /// by, the manifest fetched through the cache (and so checked against the revision).
    fn checksum_documents(&self, request: &Request, _plan: &Plan) -> Vec<ChecksumDocument> {
        listed_in(&request.path)
            .map(|(manifest, _)| ChecksumDocument {
                path: manifest,
                headers: Headers::new(),
                fetch: true,
            })
            .into_iter()
            .collect()
    }

    fn document_checksums(
        &self,
        request: &Request,
        _source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        listed_in(&request.path)
            .and_then(|(_, file)| manifest::md5_of(&document.body, file))
            .and_then(Checksum::md5_from_hex)
            .into_iter()
            .collect()
    }

    /// A revision's file (not its metadata) is one version of its recipe, for a cache's
    /// denylist.
    fn artefact_version(&self, request: &Request, _plan: &Plan) -> Option<(String, String)> {
        let target = path::target(&request.path).ok()?;
        let (_, file) = target.file()?;
        if file.starts_with("metadata/") {
            return None;
        }
        let reference = target.reference()?;
        Some((reference.name.to_owned(), reference.version.to_owned()))
    }
}

#[cfg(test)]
mod tests;
