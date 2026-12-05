//! The TUF repository protocol of cachedaddy (`type = "tuf"`, R12): a read-only pull-through
//! cache of a repository of The Update Framework, Sigstore's public-good trust root
//! (`tuf-repo-cdn.sigstore.dev`) by default, which cosign, sigstore-go, sigstore-python and
//! sigstore-js refresh before they verify anything.
//!
//! - **Metadata by version** (`<N>.root.json`, and a consistent snapshot's `<N>.snapshot.json`,
//!   `<N>.targets.json` and `<N>.<role>.json`) is immutable: the specification names every file
//!   of a consistent snapshot by the version it holds, and every root version stays published.
//!   The clients probe for the next root on every refresh; its 404 is remembered for
//!   `negative_ttl`, which bounds how late a rotation is seen.
//! - **`timestamp.json`**, the one file asked for without a version, is mutable, fresh for
//!   `metadata_ttl`. So is any other metadata or target file asked for by its plain name (a
//!   repository without consistent snapshots): those are fresh only while they were fetched no
//!   earlier than the cached `timestamp.json`, so a client never gets a snapshot older than the
//!   timestamp that names it. An answer whose `Last-Modified` is older than the cached copy's (a
//!   CDN node behind another) is not taken.
//! - **Target files of a consistent snapshot** (`targets/<dir>/<hex>.<name>`) are immutable and
//!   verified against the digest their name starts with (SHA-256 or SHA-512).
//! - **Anything else** is 404 without asking upstream; a write is 405.
//!
//! The cache checks no signature and holds no key: every client verifies the metadata against
//! the root it trusts, its versions and its expiry, and every target against the metadata.

mod config;
mod describe;
mod path;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Algorithm, BoxFuture, CacheKey, Checksum, Class, Digest, Error, Headers, Method, Plan, Refusal,
    Request, Result, UpstreamRequest,
};

pub use config::{TufConfig, Upstream, Upstreams};

use path::Target;

/// The factory, registered as `type = "tuf"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = TufConfig;
    const TYPE: &'static str = "tuf";

    fn build(&self, config: TufConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Tuf::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `tuf` cache.
#[derive(Debug)]
pub struct Tuf {
    config: TufConfig,
}

/// The key of `timestamp.json`, which every file fetched by an unversioned name must be no older
/// than.
const TIMESTAMP: &str = "/timestamp.json";

const LAST_MODIFIED: &str = "last-modified";

impl Tuf {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: TufConfig) -> Self {
        Self { config }
    }

    fn mutable(&self) -> Class {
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
                url: format!("{}/{path}", base.as_str()),
                headers: Headers::new(),
            })
            .collect()
    }

    fn plan(&self, target: Target) -> Plan {
        match target {
            Target::Metadata {
                role,
                version,
                file,
            } => {
                let (class, fresh_after) = match version {
                    Some(_) => (Class::Immutable, Vec::new()),
                    None if file == TIMESTAMP[1..] => (self.mutable(), Vec::new()),
                    // `snapshot.json`, `targets.json`, a delegated role's: they change with the
                    // timestamp that names their version, so never older than it.
                    None => (self.mutable(), vec![CacheKey::new(TIMESTAMP)]),
                };
                Plan {
                    key: CacheKey::new(format!("/{file}")),
                    class,
                    upstreams: Self::upstreams(&self.config.upstream, &file),
                    expected_digest: None,
                    rewrite: false,
                    group: Some(role),
                    fresh_after,
                    stats_type: None,
                }
            }
            Target::File { path, hash, name } => {
                let (class, fresh_after, expected_digest) = match hash {
                    Some(hex) => (
                        Class::Immutable,
                        Vec::new(),
                        self.config
                            .verify_target_hashes
                            .then(|| hex.parse::<Digest>().ok())
                            .flatten(),
                    ),
                    None => (self.mutable(), vec![CacheKey::new(TIMESTAMP)], None),
                };
                Plan {
                    key: CacheKey::new(format!("/{}/{path}", path::TARGETS)),
                    class,
                    upstreams: Self::upstreams(&self.config.targets, &path),
                    expected_digest,
                    rewrite: false,
                    group: Some(name),
                    fresh_after,
                    stats_type: None,
                }
            }
        }
    }
}

impl cachedaddy_api::Protocol for Tuf {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    /// A target file of a consistent snapshot (`targets/<dir>/<hex>.<name>`) is version `<hex>`
    /// of the target `<dir>/<name>`: a denylist entry `trusted_root.json@<sha256>` refuses that
    /// file, whatever signed metadata names it.
    fn artefact_version(&self, request: &Request, _plan: &Plan) -> Option<(String, String)> {
        match path::parse(&request.path).ok()? {
            Target::File {
                hash: Some(hash),
                name,
                ..
            } => Some((name, hash)),
            _ => None,
        }
    }

    /// Digests in lowercase hex.
    fn version_name(&self, version: &str) -> String {
        version.trim().to_lowercase()
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "this TUF repository cache is read-only".to_owned(),
            ));
        }
        // The clients send no query: it is left out of the key and of the upstream request.
        Ok(self.plan(path::parse(&request.path)?))
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// A consistent snapshot's target file named by a SHA-512 (128 digits): the body must hash
    /// to it. Every request for the key names the same digest, so a wrong one fails only the
    /// fetch it names. A SHA-256 is the plan's expected digest.
    fn request_checksums(&self, _request: &Request, plan: &Plan) -> Vec<Checksum> {
        if !self.config.verify_target_hashes || plan.class != Class::Immutable {
            return Vec::new();
        }
        let Some(below) = plan
            .key
            .as_str()
            .strip_prefix('/')
            .and_then(|key| key.strip_prefix(path::TARGETS))
            .and_then(|key| key.strip_prefix('/'))
        else {
            return Vec::new();
        };
        let file = below.rsplit('/').next().unwrap_or(below);
        file.split_once('.')
            .map(|(hex, _)| hex)
            .filter(|hex| hex.len() == 128)
            .and_then(Checksum::from_hex)
            .filter(|checksum| checksum.algorithm == Algorithm::Sha512)
            .into_iter()
            .collect()
    }

    /// An upstream 401 or 403 is the repository's "no such file": S3 and GCS answer 403 for a
    /// missing object when listing is not allowed, and go-tuf ends its walk of root versions only
    /// on a 404 (python-tuf and tuf-js on a 403 too). Remembered like a 404.
    fn upstream_refused(&self, _plan: &Plan, status: u16) -> Option<Refusal> {
        Some(Refusal {
            status: 404,
            message: format!("the repository has no such file (upstream answered {status})"),
        })
    }

    fn kept_headers(&self, plan: &Plan) -> &'static [&'static str] {
        if matches!(plan.class, Class::Mutable { .. }) {
            &[LAST_MODIFIED]
        } else {
            &[]
        }
    }

    /// A `timestamp.json` (or other unversioned file) whose `Last-Modified` is before the cached
    /// one's: a CDN node behind the one asked before (GitHub's repository is served with
    /// `max-age=600`). A client that already has the newer timestamp would refuse the older one
    /// as a rollback. Only when both carry one.
    fn older(&self, plan: &Plan, stored: &Headers, fetched: &Headers) -> bool {
        let time = |headers: &Headers| -> Option<SystemTime> {
            httpdate::parse_http_date(headers.get(LAST_MODIFIED)?.trim()).ok()
        };
        matches!(plan.class, Class::Mutable { .. })
            && time(fetched)
                .zip(time(stored))
                .is_some_and(|(fetched, stored)| fetched < stored)
    }
}

#[cfg(test)]
mod tests;
