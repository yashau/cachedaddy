//! The Maven repository protocol of cachedaddy (`type = "maven"`, R5): a read-only pull-through
//! cache of one repository in the Maven 2 layout (Maven Central by default, or the Gradle plugin
//! portal, Google's repository, `JitPack`, a vendor's), each repository its own cache.
//!
//! - **Release files** (jars, poms, `.module` files, aars, sources and javadoc jars, their
//!   checksum files and `.asc` signatures) are immutable: a repository never lets a release be
//!   deployed twice.
//! - **`maven-metadata.xml`** at the group, artifact and SNAPSHOT version level, with its
//!   checksum files, is mutable, fresh for `metadata_ttl` (10 minutes), as are
//!   `archetype-catalog.xml` and `.meta/prefixes.txt` at the root.
//! - **SNAPSHOT files** (`<version>-SNAPSHOT` directories, timestamped or not) are mutable,
//!   fresh for `snapshot_ttl` (10 minutes).
//! - **Anything else** is 404 without asking upstream (`layout = "strict"`), or mutable like
//!   metadata (`layout = "permissive"`). Writes (`mvn deploy`'s `PUT`) are 405.
//!
//! Every file is stored as upstream sent it, with the repository's `x-checksum-*` fields, which
//! Maven Resolver and Gradle read instead of fetching the `.sha1`. An artefact is verified
//! against every digest the repository gives for it: its `x-checksum-sha1`, `-sha256` and
//! `-sha512` fields, and a release artefact the first of its `checksum_files` the repository
//! has (`.sha512` by default on Maven Central), fetched through the cache first.

mod config;
mod describe;
mod path;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    Algorithm, BoxFuture, CacheKey, Checksum, ChecksumDocument, Class, Document, Error, Headers,
    Method, Plan, Request, Result, UpstreamRequest,
};

pub use config::{ChecksumFile, Layout, MavenConfig, Upstream, Upstreams, Versions};

use path::{Kind, Path};

/// The upstream fields kept with each file and replayed: the checksums repositories name in
/// their answers. Maven Resolver reads `x-checksum-sha1` and `x-checksum-md5` ("Central
/// style") or Google Cloud Storage's `x-goog-meta-checksum-*`, Gradle `x-checksum-sha1`;
/// Artifactory also sends `x-checksum-sha256`.
const CHECKSUM_FIELDS: [&str; 6] = [
    "x-checksum-sha1",
    "x-checksum-md5",
    "x-checksum-sha256",
    "x-checksum-sha512",
    "x-goog-meta-checksum-sha1",
    "x-goog-meta-checksum-md5",
];

/// The factory, registered as `type = "maven"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = MavenConfig;
    const TYPE: &'static str = "maven";

    fn build(&self, config: MavenConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Maven::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `maven` cache.
#[derive(Debug)]
pub struct Maven {
    config: MavenConfig,
}

impl Maven {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: MavenConfig) -> Self {
        Self { config }
    }

    /// The class of a path, or 404 for one the settings do not serve.
    fn class(&self, kind: Kind) -> Result<Class> {
        let metadata = Class::Mutable {
            ttl: self.config.metadata_ttl.0,
        };
        let versions = self.config.versions;
        Ok(match kind {
            Kind::Release if versions == Versions::Snapshot => return Err(Error::NotFound),
            Kind::Snapshot | Kind::Metadata { snapshot: true } if versions == Versions::Release => {
                return Err(Error::NotFound);
            }
            Kind::Release => Class::Immutable,
            Kind::Snapshot => Class::Mutable {
                ttl: self.config.snapshot_ttl.0,
            },
            Kind::Metadata { .. } | Kind::Index => metadata,
            Kind::Listing | Kind::Other => match self.config.layout {
                Layout::Strict => return Err(Error::NotFound),
                Layout::Permissive => metadata,
            },
        })
    }

    fn upstreams(&self, path: &str) -> Vec<UpstreamRequest> {
        self.config
            .upstream
            .0
            .iter()
            .map(|upstream| UpstreamRequest {
                method: Method::Get,
                url: format!("{}{path}", upstream.as_str()),
                headers: Headers::new(),
            })
            .collect()
    }
}

/// Reads a checksum file: the hex digest alone (what Maven and Gradle write), followed by
/// whitespace and a file name (`sha256sum`'s form), or after `=` (BSD's `SHA256 (file) = hex`).
fn read_checksum(document: &[u8]) -> Option<Checksum> {
    let text = std::str::from_utf8(document).ok()?.trim();
    let hex = match text.rsplit_once('=') {
        Some((_, hex)) => hex.trim(),
        None => text.split_whitespace().next()?,
    };
    Checksum::from_hex(hex)
}

impl cachedaddy_api::Protocol for Maven {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "this Maven cache is read-only: deploy to the repository itself".to_owned(),
            ));
        }
        // No Maven client sends a query, and a repository's file does not depend on one: it is
        // left out of the key and of the upstream request.
        let path = Path::parse(&request.path)?;
        let kind = path.kind();
        let class = self.class(kind)?;
        Ok(Plan {
            key: CacheKey::new(path.key()),
            class,
            upstreams: self.upstreams(&path.upstream()),
            // Known only from the upstream's answer or its checksum file (below).
            expected_digest: None,
            rewrite: false,
            group: path.group(kind),
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// A file of a version (a release's or a SNAPSHOT's, with its checksums and signature) is
    /// that version of `groupId:artifactId`, its base version as the directory names it.
    fn artefact_version(&self, request: &Request, _plan: &Plan) -> Option<(String, String)> {
        let path = Path::parse(&request.path).ok()?;
        let kind = path.kind();
        if !matches!(kind, Kind::Release | Kind::Snapshot) {
            return None;
        }
        let package = path.group(kind)?;
        let version = path.segments.iter().rev().nth(1)?.clone();
        Some((package, version))
    }

    /// Maven's equality of versions (`ComparableVersion`): case does not matter, and trailing
    /// zeros and a final release qualifier (`final`, `ga`, `release`) add nothing, so `1.0`,
    /// `1.0.0` and `1.0-Final` are one version.
    fn version_name(&self, version: &str) -> String {
        path::normal_version(version)
    }

    fn stored_fields(&self) -> &'static [&'static str] {
        &CHECKSUM_FIELDS
    }

    /// `x-checksum-sha1` (Maven Central sends it with every file), `-sha256` (Artifactory) and
    /// `-sha512`, each only if it reads as a digest of its own algorithm. The fields name the
    /// answer's own body, whatever the file is.
    fn answer_checksums(&self, _plan: &Plan, headers: &Headers) -> Vec<Checksum> {
        [
            ("x-checksum-sha1", Algorithm::Sha1),
            ("x-checksum-sha256", Algorithm::Sha256),
            ("x-checksum-sha512", Algorithm::Sha512),
        ]
        .into_iter()
        .filter_map(|(name, algorithm)| {
            Checksum::from_hex(headers.get(name)?.trim()).filter(|c| c.algorithm == algorithm)
        })
        .collect()
    }

    /// A release artefact's `checksum_files`, in order, each fetched through the cache: so the
    /// file is the entry a client asking for it gets, and a missing one is remembered like any
    /// 404. Not for a checksum file or a signature, and not for a SNAPSHOT's files, which a
    /// repository may replace between the artefact's fetch and its checksum file's (both
    /// mutable, each fresh for its own TTL); their `x-checksum-*` fields still count.
    fn checksum_documents(&self, request: &Request, plan: &Plan) -> Vec<ChecksumDocument> {
        let Ok(path) = Path::parse(&request.path) else {
            return Vec::new();
        };
        let artefact = plan.class == Class::Immutable
            && path.kind() == Kind::Release
            && path.checksum().is_none()
            && !path.signature();
        if !artefact {
            return Vec::new();
        }
        self.config
            .checksum_files()
            .iter()
            .map(|file| ChecksumDocument {
                path: format!("{}.{}", request.path, file.extension()),
                headers: Headers::new(),
                fetch: true,
            })
            .collect()
    }

    /// The digest in the checksum file, if it is one of the file's own algorithm.
    fn document_checksums(
        &self,
        _request: &Request,
        source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        let algorithm = match source.path.rsplit_once('.').map(|(_, extension)| extension) {
            Some("sha512") => Algorithm::Sha512,
            Some("sha256") => Algorithm::Sha256,
            Some("sha1") => Algorithm::Sha1,
            _ => return Vec::new(),
        };
        read_checksum(&document.body)
            .filter(|checksum| checksum.algorithm == algorithm)
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests;
