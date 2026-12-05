//! The Swift package registry protocol of cachedaddy (`type = "swift"`): a read-only
//! pull-through cache of a registry as `SwiftPM` reads it (SE-0292; the Swift Package Registry
//! Service specification, version 1).
//!
//! - **`/{scope}/{name}`** lists a package's releases. Mutable, fresh for `list_ttl` (10
//!   minutes); each release's `url` and the `Link` field's URIs below the upstream (the latest
//!   release, a registry's further pages) are pointed at the cache, every other byte kept, so
//!   `SwiftPM` follows a paginated list through the cache. Its query (a page) is kept.
//! - **`/{scope}/{name}/{version}`**, a release's metadata, names its source archive's SHA-256
//!   (`resources[].checksum`) and signature, served as the registry wrote them. Mutable, fresh
//!   for `release_ttl` (an hour): a registry may withdraw a release, and its `Link` field (moved
//!   to the cache) names the latest one.
//! - **`/{scope}/{name}/{version}/Package.swift`** and its `?swift-version=` variants are
//!   immutable; the alternate manifests' `Link` URIs are moved, their `filename` and
//!   `swift-tools-version` kept. A registry's `303` to the unqualified manifest is followed.
//! - **`/{scope}/{name}/{version}.zip`**, the source archive, is immutable and verified against
//!   the checksum its release's metadata gives, fetched through the cache, and against the
//!   answer's `Digest` field when it has one. A registry's redirect to its storage is followed.
//! - **`/identifiers?url=`** is mutable, fresh for `list_ttl`; **`/availability`** is answered
//!   by the cache itself.
//!
//! Scopes and names are case-insensitive, so the key holds them in lowercase and the upstream
//! request as the client spelled them. Every answer keeps the registry's `Content-Version`
//! (which `SwiftPM` requires on its JSON answers), its signature fields and its `Digest`; errors
//! the cache answers itself are problem details with `Content-Version: 1`. A login (`POST
//! /login`, or a `POST` to the cache's root, where `swift package-registry login` posts for a
//! URL with a path) is answered 200 by the cache itself: the core admits a request only once the
//! cache's auth schemes allowed its credentials, so one that reaches the protocol holds good ones.
//! Writes (`swift package-registry publish`) are 405, never asked upstream; any other path is
//! 404.

mod config;
mod describe;
mod links;
mod path;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cachedaddy_api::{
    Algorithm, BoxFuture, Budget, Bytes, CacheKey, Checksum, ChecksumDocument, Class, Document,
    Error, Headers, Method, Plan, Request, Result, UpstreamRequest,
};
use serde::Deserialize;

pub use config::SwiftConfig;

use links::Rebase;
use path::{Package, Target};

/// The factory, registered as `type = "swift"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = SwiftConfig;
    const TYPE: &'static str = "swift";

    fn build(&self, config: SwiftConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Swift::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `swift` cache.
#[derive(Debug)]
pub struct Swift {
    config: SwiftConfig,
}

/// The upstream fields kept with an entry and served with it: the API version `SwiftPM` checks on
/// every JSON answer and the unqualified manifest, the `Link` field (moved to the cache on the
/// documents it is rewritten for), an archive's `Digest`, and a signed archive's signature
/// (4.4).
const STORED_FIELDS: [&str; 5] = [
    "content-version",
    "link",
    "digest",
    "x-swift-package-signature-format",
    "x-swift-package-signature",
];

/// The media types `SwiftPM` asks for (3.5): `application/vnd.swift.registry.v1+<type>`.
const ACCEPT_JSON: &str = "application/vnd.swift.registry.v1+json";
const ACCEPT_SWIFT: &str = "application/vnd.swift.registry.v1+swift";
const ACCEPT_ZIP: &str = "application/vnd.swift.registry.v1+zip";

impl Swift {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: SwiftConfig) -> Self {
        Self { config }
    }

    /// The upstream URL of `target` (the query a list or manifest keeps included).
    fn upstream_url(&self, target: &Target<'_>, query: Option<&str>) -> Result<String> {
        let base = &self.config.upstream;
        Ok(match target {
            Target::List(package) => match query {
                Some(query) => format!("{base}{}?{query}", package.path()),
                None => format!("{base}{}", package.path()),
            },
            Target::Release(package, version) => format!("{base}{}/{version}", package.path()),
            Target::Manifest(package, version) => {
                let manifest = format!("{base}{}/{version}/Package.swift", package.path());
                match path::swift_version(query)? {
                    Some(swift) => format!("{manifest}?swift-version={swift}"),
                    None => manifest,
                }
            }
            Target::Archive(package, version) => format!("{base}{}/{version}.zip", package.path()),
            Target::Identifiers => format!("{base}/identifiers?url={}", path::lookup(query)?),
            Target::Availability => format!("{base}/availability"),
        })
    }

    /// The key of `target` within the cache.
    fn key(target: &Target<'_>, query: Option<&str>) -> Result<String> {
        Ok(match target {
            Target::List(package) => match query {
                Some(query) => format!("{}?{query}", package.key()),
                None => package.key(),
            },
            Target::Release(package, version) => format!("{}/{version}", package.key()),
            Target::Manifest(package, version) => {
                let manifest = format!("{}/{version}/Package.swift", package.key());
                match path::swift_version(query)? {
                    Some(swift) => format!("{manifest}?swift-version={swift}"),
                    None => manifest,
                }
            }
            Target::Archive(package, version) => format!("{}/{version}.zip", package.key()),
            Target::Identifiers => format!("/identifiers?url={}", path::lookup(query)?),
            Target::Availability => "/availability".to_owned(),
        })
    }

    fn plan(&self, request: &Request, target: &Target<'_>) -> Result<Plan> {
        let query = request.query.as_deref();
        let (class, accept, rewrite) = match target {
            Target::List(_) => (self.list_class(), ACCEPT_JSON, true),
            Target::Identifiers => (self.list_class(), ACCEPT_JSON, false),
            Target::Release(..) => (
                Class::Mutable {
                    ttl: self.config.release_ttl.0,
                },
                ACCEPT_JSON,
                true,
            ),
            Target::Manifest(..) => (Class::Immutable, ACCEPT_SWIFT, true),
            Target::Archive(..) => (Class::Immutable, ACCEPT_ZIP, false),
            Target::Availability => return Ok(synthesised("/availability")),
        };
        let mut headers = Headers::new();
        headers.append("accept", accept);
        Ok(Plan {
            key: CacheKey::new(Self::key(target, query)?),
            class,
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url: self.upstream_url(target, query)?,
                headers,
            }],
            expected_digest: None,
            rewrite,
            group: package_of(target).map(Package::id),
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    const fn list_class(&self) -> Class {
        Class::Mutable {
            ttl: self.config.list_ttl.0,
        }
    }
}

/// The package `target` belongs to, if any.
const fn package_of<'a, 'b>(target: &'b Target<'a>) -> Option<&'b Package<'a>> {
    match target {
        Target::List(package)
        | Target::Release(package, _)
        | Target::Manifest(package, _)
        | Target::Archive(package, _) => Some(package),
        Target::Identifiers | Target::Availability => None,
    }
}

/// A request the cache answers itself, never asking upstream.
fn synthesised(key: &str) -> Plan {
    Plan {
        key: CacheKey::new(key),
        class: Class::Synthesised,
        upstreams: Vec::new(),
        expected_digest: None,
        rewrite: false,
        group: None,
        fresh_after: Vec::new(),
        stats_type: None,
    }
}

/// A write: answered 405.
fn read_only() -> Error {
    Error::Unsupported(
        "this Swift package registry is a read-only cache: publish to the registry itself"
            .to_owned(),
    )
}

/// Refuses a request whose `Accept` names an API version other than 1, the only one there is
/// (3.5): `SwiftPM` always names version 1. One without a version, or without the registry's
/// media type, is answered in version 1, as the specification lets a registry choose.
fn accepted(request: &Request) -> Result<()> {
    let Some(accept) = request.headers.get("accept") else {
        return Ok(());
    };
    for range in accept.split(',') {
        let media = range.split(';').next().unwrap_or_default().trim();
        let Some(rest) = media
            .to_ascii_lowercase()
            .strip_prefix("application/vnd.swift.registry")
            .map(str::to_owned)
        else {
            continue;
        };
        let Some(version) = rest.strip_prefix(".v") else {
            continue;
        };
        let version = version.split('+').next().unwrap_or_default();
        if version != "1" {
            return Err(Error::Invalid(format!(
                "unsupported API version {version:?}: this registry serves version 1"
            )));
        }
    }
    Ok(())
}

/// What the metadata of a release reads as, for its source archive's checksum (4.2.1).
#[derive(Deserialize)]
struct Metadata {
    #[serde(default)]
    resources: Vec<Resource>,
}

#[derive(Deserialize)]
struct Resource {
    #[serde(default)]
    name: String,
    #[serde(default)]
    checksum: Option<String>,
}

/// The SHA-256 of the source archive, from a release's metadata: the `source-archive`
/// resource's `checksum` in hex. None when it has none, or the document is not metadata.
fn archive_checksum(body: &[u8]) -> Option<Checksum> {
    let metadata: Metadata = serde_json::from_slice(body).ok()?;
    let resource = metadata
        .resources
        .into_iter()
        .find(|resource| resource.name == "source-archive")?;
    let checksum = Checksum::from_hex(resource.checksum?.trim())?;
    (checksum.algorithm == Algorithm::Sha256).then_some(checksum)
}

/// The SHA-256 digests a `Digest` field names (RFC 3230, `sha-256=<base64>`), each also taken in
/// hex, as the specification's own example writes one (4.4.2). Others are skipped.
fn digest_field(value: &str) -> Vec<Checksum> {
    value
        .split(',')
        .filter_map(|item| {
            let (algorithm, digest) = item.trim().split_once('=')?;
            if !algorithm.trim().eq_ignore_ascii_case("sha-256") {
                return None;
            }
            let digest = digest.trim().trim_matches('"');
            if digest.len() == 64 {
                return Checksum::from_hex(digest);
            }
            let value = STANDARD.decode(digest).ok()?;
            (value.len() == 32).then_some(Checksum {
                algorithm: Algorithm::Sha256,
                value,
            })
        })
        .collect()
}

/// Whether `plan` fetches a source archive: the only immutable object whose key ends in `.zip`
/// (a manifest's ends in `Package.swift` or its `swift-version`).
fn is_archive(plan: &Plan) -> bool {
    matches!(plan.class, Class::Immutable)
        && plan
            .key
            .as_str()
            .rsplit_once('.')
            .is_some_and(|(_, extension)| extension == "zip")
}

impl cachedaddy_api::Protocol for Swift {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if request.method == Method::Post && path::is_login(&request.path) {
            return Ok(synthesised("/login"));
        }
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(read_only());
        }
        let target = path::target(&request.path)?;
        accepted(request)?;
        self.plan(request, &target)
    }

    /// `/availability`: the cache answers for itself, since it serves what it holds while the
    /// registry is away. A login: 200, since the core runs a request only once the cache's auth
    /// schemes allowed its credentials (refused ones get 401 first), and a cache without auth
    /// schemes admits everyone.
    fn synthesise(&self, request: &Request) -> Result<Document> {
        let empty = || {
            let mut headers = Headers::new();
            headers.append("content-version", "1");
            Ok(Document {
                headers,
                body: Bytes::new(),
            })
        };
        if request.method == Method::Post && path::is_login(&request.path) {
            return empty();
        }
        match path::target(&request.path)? {
            Target::Availability => empty(),
            _ => Err(Error::NotFound),
        }
    }

    /// A release list's `url`s and `Link` field, a release's and a manifest's `Link` field,
    /// pointed at the cache; the body of the latter two as it came.
    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let target = path::target(&request.path)?;
        let url = self.upstream_url(&target, request.query.as_deref())?;
        let rebase = Rebase {
            upstream: &self.config.upstream,
            document: &url,
            cache: request.base_url.trim_end_matches('/'),
        };
        let mut headers = Headers::new();
        for (name, value) in document.headers.iter() {
            if name == "link" {
                headers.append(name, links::link_field(value, &rebase));
            } else {
                headers.append(name, value);
            }
        }
        let body = match target {
            Target::List(_) => Bytes::from(links::release_list(&document.body, &rebase)?),
            _ => document.body,
        };
        Ok(Document { headers, body })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// Tuist's public registry allows 1,000 requests a minute from an address without a login
    /// (<https://tuist.dev/en/docs/guides/features/registry>); the core drops it when the
    /// cache's `fetch.headers` (a token) go to it.
    fn upstream_budget(&self, upstream: &UpstreamRequest) -> Option<Budget> {
        Budget::path_on(&upstream.url, "https://tuist.dev")
            .map(|_| Budget::per("tuist-registry", 1000, Duration::from_mins(1)))
    }

    fn stored_fields(&self) -> &'static [&'static str] {
        &STORED_FIELDS
    }

    /// A source archive is verified against the checksum its release's metadata gives, fetched
    /// through the cache when it is not cached (`SwiftPM` reads it before every archive, so it
    /// usually is).
    fn checksum_documents(&self, request: &Request, _plan: &Plan) -> Vec<ChecksumDocument> {
        let Ok(Target::Archive(package, version)) = path::target(&request.path) else {
            return Vec::new();
        };
        let mut headers = Headers::new();
        headers.append("accept", ACCEPT_JSON);
        vec![ChecksumDocument {
            path: format!("{}/{version}", package.path()),
            headers,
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
            Ok(Target::Archive(..)) => archive_checksum(&document.body).into_iter().collect(),
            _ => Vec::new(),
        }
    }

    /// An archive's `Digest` field, which a registry may send (4.4.1).
    fn answer_checksums(&self, plan: &Plan, headers: &Headers) -> Vec<Checksum> {
        if !is_archive(plan) {
            return Vec::new();
        }
        headers
            .iter()
            .filter(|(name, _)| *name == "digest")
            .flat_map(|(_, value)| digest_field(value))
            .collect()
    }

    /// Problem details (RFC 7807) with the API version, as the specification has a registry
    /// answer every error (3.3), so `SwiftPM` reads the cache's own errors as a registry's.
    fn error_document(&self, _path: &str, status: u16, message: &str) -> Option<Document> {
        let body = serde_json::json!({ "status": status, "detail": message });
        let mut headers = Headers::new();
        headers.append("content-type", "application/problem+json");
        headers.append("content-version", "1");
        Some(Document {
            headers,
            body: Bytes::from(body.to_string()),
        })
    }

    /// The JSON documents and the manifests; never an archive.
    fn compressible(&self, plan: &Plan) -> bool {
        !matches!(plan.class, Class::Synthesised) && !is_archive(plan)
    }

    /// A release's archive and manifests, for a denylist: `scope.name` in lowercase and the
    /// version.
    fn artefact_version(&self, request: &Request, _plan: &Plan) -> Option<(String, String)> {
        match path::target(&request.path).ok()? {
            Target::Archive(package, version) | Target::Manifest(package, version) => {
                Some((package.id(), version))
            }
            _ => None,
        }
    }

    /// An identifier in lowercase, as scopes and names compare.
    fn package_name(&self, name: &str) -> String {
        name.trim().to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests;
