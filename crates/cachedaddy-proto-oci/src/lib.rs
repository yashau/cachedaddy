//! The OCI registry protocol of cachedaddy (`type = "oci"`, R1): a read-only pull-through cache
//! of the OCI Distribution API in front of any number of upstream registries (Docker Hub,
//! ghcr.io, quay.io, registry.k8s.io, gcr.io, or any other), each named by the registry name
//! image references use.
//!
//! **Routing.** Below the cache's prefix, `/v2/<name>/<object>`, where the name's first
//! component may name a configured registry (`/v2/ghcr.io/oras-project/oras/manifests/v1`), or
//! containerd's `ns` query parameter does (`/v2/library/alpine/manifests/3.20?ns=docker.io`),
//! or neither, for the default registry (`docker.io`, as dockerd's `registry-mirrors` sends).
//! Docker Hub's one-component names mean `library/<name>`.
//!
//! | Object | Class |
//! |---|---|
//! | `/v2/` | synthesised: `200 {}` |
//! | `manifests/<tag>` | mutable, `ttl` (10 minutes), revalidated with a `HEAD` by `Docker-Content-Digest`; also recorded under its digest |
//! | `manifests/sha256:<hex>` | immutable, verified against the digest |
//! | `blobs/sha256:<hex>` | immutable, verified against the digest |
//! | `tags/list` | mutable, `list_ttl` (10 minutes) |
//! | `referrers/sha256:<hex>` | mutable, `list_ttl`; checked as an image index, filtered by `artifactType` when the registry did not |
//!
//! Pushes (`POST`, `PUT`, `PATCH`, `DELETE`) are refused with 405 and the specification's
//! `UNSUPPORTED` error; every error the cache answers is in the specification's
//! `{"errors":[...]}` format.

mod accept;
mod config;
mod describe;
mod path;
mod referrers;
mod token;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, Budget, Bytes, CacheKey, Challenge, Class, Digest, Document, Error, Headers, Method,
    Plan, Refusal, Request, Result, Token, TokenRequest, UpstreamRequest,
};

pub use config::{OciConfig, Registry};

use crate::path::{Object, Target};

/// The media type of an image index, which the referrers API answers.
const INDEX: &str = "application/vnd.oci.image.index.v1+json";

/// How the message of a refused repository starts, so its error is `NAME_UNKNOWN`.
const NAME_UNKNOWN: &str = "name unknown";

/// The field a manifest fetched by tag is revalidated by: it names the manifest's bytes.
const DIGEST_FIELD: &str = "docker-content-digest";

/// The factory, registered as `type = "oci"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = OciConfig;
    const TYPE: &'static str = "oci";

    fn build(&self, config: OciConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Oci::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `oci` cache.
#[derive(Debug)]
pub struct Oci {
    config: OciConfig,
}

/// A repository of one registry, its name in the registry's own spelling.
struct Repository<'a> {
    /// The registry's configured name.
    registry: &'a str,
    settings: &'a Registry,
    /// The repository name upstream (`library/alpine`).
    name: String,
}

impl Repository<'_> {
    /// The upstream URL of an object of this repository.
    fn url(&self, object: &str) -> String {
        format!("{}/v2/{}/{object}", self.settings.upstream, self.name)
    }

    /// The key part naming where a digest's object is shared: the whole registry when the cache
    /// pulls anonymously (anything it holds, anyone could fetch), the repository when it pulls
    /// as an account, so a private repository's objects are never served under another name.
    fn digest_scope(&self) -> String {
        digest_scope(self.registry, self.settings, &self.name)
    }
}

fn digest_scope(registry: &str, settings: &Registry, name: &str) -> String {
    if settings.authenticated() {
        format!("{registry}/{name}")
    } else {
        format!("{registry}/-")
    }
}

fn get(url: String, headers: Headers) -> UpstreamRequest {
    UpstreamRequest {
        method: Method::Get,
        url,
        headers,
    }
}

fn accept(media: &str) -> Headers {
    let mut headers = Headers::new();
    headers.append("accept", media);
    headers
}

/// Decodes a query value: percent-escapes, and `+` as a space.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| value.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (escaped, bytes[i]) {
            (Some(byte), _) => {
                out.push(byte);
                i += 3;
            }
            (None, b'+') => {
                out.push(b' ');
                i += 1;
            }
            (None, byte) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The value of a query parameter, decoded; the first if it repeats.
fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == name).then(|| percent_decode(value))
    })
}

impl Oci {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: OciConfig) -> Self {
        Self { config }
    }

    /// The registry and repository a request names: the first component when it names a
    /// configured registry, else the `ns` parameter's, else the default registry.
    fn repository<'a>(&'a self, name: &[String], query: Option<&str>) -> Result<Repository<'a>> {
        let registries = &self.config.registries;
        let (registry, rest) = if name.len() >= 2
            && let Some((registry, _)) = registries.get_key_value(&name[0])
        {
            (registry.as_str(), &name[1..])
        } else if let Some(ns) = query_param(query, "ns") {
            let (registry, _) = registries.get_key_value(&ns).ok_or(Error::NotFound)?;
            (registry.as_str(), name)
        } else if !self.config.default_registry.is_empty() {
            (self.config.default_registry.as_str(), name)
        } else {
            return Err(Error::NotFound);
        };
        if rest.is_empty() || !rest.iter().all(|c| path::name_component(c)) {
            return Err(Error::Invalid(format!(
                "not a repository name: {:?}",
                rest.join("/")
            )));
        }
        let settings = &registries[registry];
        let name = if settings.library && rest.len() == 1 {
            format!("library/{}", rest[0])
        } else {
            rest.join("/")
        };
        Ok(Repository {
            registry,
            settings,
            name,
        })
    }

    /// The registry an upstream URL belongs to, and the repository it names.
    fn upstream_repository(&self, url: &str) -> Option<(&str, &Registry, String)> {
        let (registry, settings, rest) = self.config.registries.iter().find_map(|(name, r)| {
            let rest = url.strip_prefix(&r.upstream)?.strip_prefix("/v2/")?;
            Some((name.as_str(), r, rest))
        })?;
        let path = rest.split(['?', '#']).next().unwrap_or("");
        let segments: Vec<&str> = path.split('/').collect();
        (segments.len() >= 3)
            .then(|| (registry, settings, segments[..segments.len() - 2].join("/")))
    }

    fn plan(&self, request: &Request, name: &[String], object: Object) -> Result<Plan> {
        let repository = self.repository(name, request.query.as_deref())?;
        let group = Some(format!("{}/{}", repository.registry, repository.name));
        let base = format!("{}/{}", repository.registry, repository.name);
        let stats_type = Some(stats_type(&object));
        // A referrers list is checked, and filtered when the registry did not, before it is
        // stored.
        let rewrite = matches!(object, Object::Referrers(_));
        let (key, class, upstream, expected_digest) = match object {
            Object::Tag(tag) => {
                // containers/image (podman, skopeo) sends one `Accept` field per type: all count.
                let fields: Vec<&str> = request
                    .headers
                    .iter()
                    .filter(|(name, _)| *name == "accept")
                    .map(|(_, value)| value)
                    .collect();
                let wanted = (!fields.is_empty()).then(|| fields.join(", "));
                let (variant, media) = accept::variant(wanted.as_deref());
                (
                    format!("{base}/manifests/{tag}#{variant}"),
                    Class::Mutable {
                        ttl: self.config.ttl.0,
                    },
                    get(repository.url(&format!("manifests/{tag}")), accept(&media)),
                    None,
                )
            }
            Object::Manifest(digest) => (
                format!("{}/manifests/sha256:{digest}", repository.digest_scope()),
                Class::Immutable,
                get(
                    repository.url(&format!("manifests/sha256:{digest}")),
                    accept(&accept::all()),
                ),
                Some(digest),
            ),
            Object::Blob(digest) => (
                format!("{}/blobs/sha256:{digest}", repository.digest_scope()),
                Class::Immutable,
                get(
                    repository.url(&format!("blobs/sha256:{digest}")),
                    Headers::new(),
                ),
                Some(digest),
            ),
            Object::Tags => {
                let query = tags_query(request.query.as_deref())?;
                (
                    format!("{base}/tags/list{query}"),
                    Class::Mutable {
                        ttl: self.config.list_ttl.0,
                    },
                    get(repository.url(&format!("tags/list{query}")), Headers::new()),
                    None,
                )
            }
            Object::Referrers(digest) => {
                let query = referrers::filter(request.query.as_deref())?
                    .map_or_else(String::new, |kind| {
                        format!("?artifactType={}", token::encode(&kind))
                    });
                (
                    format!("{base}/referrers/sha256:{digest}{query}"),
                    Class::Mutable {
                        ttl: self.config.list_ttl.0,
                    },
                    get(
                        repository.url(&format!("referrers/sha256:{digest}{query}")),
                        accept(INDEX),
                    ),
                    None,
                )
            }
            Object::Upload => unreachable!("a push path is refused when it is read"),
        };
        Ok(Plan {
            key: CacheKey::new(key),
            class,
            upstreams: vec![upstream],
            expected_digest,
            rewrite,
            group,
            fresh_after: Vec::new(),
            stats_type,
        })
    }

    /// For a manifest's key by tag, its registry and repository.
    fn tag_key<'a>(&self, key: &'a str) -> Option<(&'a str, &'a str)> {
        let (left, _variant) = key.rsplit_once('#')?;
        let (registry, rest) = left.split_once('/')?;
        let (name, _tag) = rest.rsplit_once("/manifests/")?;
        self.config
            .registries
            .contains_key(registry)
            .then_some((registry, name))
    }
}

/// The type the stats history counts a request under (`Plan::stats_type`): `manifest` (by tag
/// or by digest: the manifest rows' `revalidated` and `refetched` are the tags' syncs, a
/// digest's manifest never changing), `blob`, `tags` (a tag list) or `referrers`.
const fn stats_type(object: &Object) -> &'static str {
    match object {
        Object::Tag(_) | Object::Manifest(_) => "manifest",
        Object::Blob(_) | Object::Upload => "blob",
        Object::Tags => "tags",
        Object::Referrers(_) => "referrers",
    }
}

/// The query of a tag list request as the cache keys and sends it: `n` and `last` only, in that
/// order (the specification's pagination).
fn tags_query(query: Option<&str>) -> Result<String> {
    let mut parts = Vec::new();
    if let Some(n) = query_param(query, "n") {
        if n.is_empty() || n.len() > 9 || !n.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Invalid(format!("not a tag count: n={n:?}")));
        }
        parts.push(format!("n={n}"));
    }
    if let Some(last) = query_param(query, "last") {
        if !path::is_tag(&last) {
            return Err(Error::Invalid(format!("not a tag: last={last:?}")));
        }
        parts.push(format!("last={last}"));
    }
    Ok(if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    })
}

/// The specification's error code for a status the cache answers, by what the path names.
fn error_code(path: &str, status: u16, message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    match status {
        400 if lower.contains("unsupported") => "UNSUPPORTED",
        400 if lower.contains("digest") => "DIGEST_INVALID",
        400 => "NAME_INVALID",
        401 => "UNAUTHORIZED",
        403 => "DENIED",
        404 if lower.starts_with(NAME_UNKNOWN) => "NAME_UNKNOWN",
        404 if path.contains("/manifests/") => "MANIFEST_UNKNOWN",
        404 if path.contains("/blobs/") => "BLOB_UNKNOWN",
        404 => "NAME_UNKNOWN",
        429 => "TOOMANYREQUESTS",
        500 => "UNKNOWN",
        501..=599 => "UNAVAILABLE",
        _ => "UNSUPPORTED",
    }
}

impl cachedaddy_api::Protocol for Oci {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(&self.config, base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if matches!(request.method, Method::Post | Method::Put) {
            return Err(Error::Unsupported(
                "this registry is a read-only pull-through cache: pushes are refused".to_owned(),
            ));
        }
        match path::parse(&request.path)? {
            None => Err(Error::NotFound),
            Some(Target::Ping) => Ok(Plan {
                key: CacheKey::new("/v2/"),
                class: Class::Synthesised,
                upstreams: Vec::new(),
                expected_digest: None,
                rewrite: false,
                group: None,
                fresh_after: Vec::new(),
                stats_type: None,
            }),
            Some(Target::Object { name, object }) => self.plan(request, &name, object),
        }
    }

    fn synthesise(&self, request: &Request) -> Result<Document> {
        match path::parse(&request.path)? {
            Some(Target::Ping) => {
                let mut headers = Headers::new();
                headers.append("content-type", "application/json");
                headers.append("docker-distribution-api-version", "registry/2.0");
                Ok(Document {
                    headers,
                    body: Bytes::from_static(b"{}"),
                })
            }
            _ => Err(Error::NotFound),
        }
    }

    /// A referrers list (the only document a plan rewrites): see [`referrers::rewrite`].
    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        match path::parse(&request.path)? {
            Some(Target::Object {
                object: Object::Referrers(_),
                ..
            }) => referrers::rewrite(request, document),
            _ => Err(Error::Invalid(
                "only a referrers list is rewritten".to_owned(),
            )),
        }
    }

    /// `OCI-Filters-Applied`, which says whether a referrers list was filtered.
    fn stored_fields(&self) -> &'static [&'static str] {
        &[referrers::FILTERS_FIELD]
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// A manifest asked for by tag or by digest is that version of its repository, named as
    /// `<registry>/<name>` (`docker.io/library/alpine`, as the stats group names it): a
    /// denylist entry `docker.io/library/alpine@3.20` refuses the tag,
    /// `...@sha256:<hex>` the digest. Blobs are not refused: a manifest names them, and the
    /// manifest is.
    fn artefact_version(&self, request: &Request, _plan: &Plan) -> Option<(String, String)> {
        let Some(Target::Object { name, object }) = path::parse(&request.path).ok()? else {
            return None;
        };
        let repository = self.repository(&name, request.query.as_deref()).ok()?;
        let version = match object {
            Object::Tag(tag) => tag,
            Object::Manifest(digest) => format!("sha256:{digest}"),
            _ => return None,
        };
        Some((
            format!("{}/{}", repository.registry, repository.name),
            version,
        ))
    }

    /// Registries and repository names are lowercase.
    fn package_name(&self, name: &str) -> String {
        name.trim().to_lowercase()
    }

    /// Tags are compared as written (case matters; `v1.2` and `1.2` are two tags), a digest in
    /// lowercase.
    fn version_name(&self, version: &str) -> String {
        let version = version.trim();
        if version.starts_with("sha256:") {
            version.to_lowercase()
        } else {
            version.to_owned()
        }
    }

    fn token_request(
        &self,
        upstream: &UpstreamRequest,
        challenge: &Challenge,
    ) -> Option<TokenRequest> {
        if challenge.scheme != "bearer" {
            return None;
        }
        let realm = challenge.param("realm")?;
        let https = realm.starts_with("https://");
        if !https && !realm.starts_with("http://") {
            return None;
        }
        let (_, settings, name) = self.upstream_repository(&upstream.url)?;
        let derived = format!("repository:{name}:pull");
        let mut scopes: Vec<&str> = challenge
            .param("scope")
            .unwrap_or("")
            .split(' ')
            .filter(|scope| !scope.is_empty())
            .collect();
        if scopes.is_empty() {
            scopes.push(&derived);
        }
        // The account's credentials go to a token endpoint over HTTPS, or in plain HTTP only to
        // the registry's own origin, which the configuration already trusts with them.
        let own = realm
            .strip_prefix(settings.upstream.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']));
        let authorization = match (&settings.username, &settings.password) {
            (Some(username), Some(password)) if https || own => {
                Some(token::basic(username, password))
            }
            _ => None,
        };
        Some(TokenRequest {
            request: get(
                token::url(realm, challenge.param("service"), &scopes),
                accept("application/json"),
            ),
            credentials: false,
            authorization,
        })
    }

    fn token(&self, answer: Document) -> Result<Token> {
        token::read(&answer.body)
    }

    fn token_scope(&self, upstream: &UpstreamRequest) -> Option<String> {
        let (_, settings, name) = self.upstream_repository(&upstream.url)?;
        let account = settings.username.as_deref().unwrap_or("");
        Some(format!("repository:{name}:pull\naccount={account}"))
    }

    /// The registry's own storage hosts (`registries.<name>.redirect_hosts`, by default those of
    /// a well-known registry), for a request to its API.
    fn redirect_hosts(&self, upstream: &UpstreamRequest) -> &[String] {
        self.config
            .registries
            .values()
            .find(|registry| {
                upstream
                    .url
                    .strip_prefix(&registry.upstream)
                    .is_some_and(|rest| rest.starts_with('/'))
            })
            .map_or(&[], |registry| registry.redirect_hosts.as_slice())
    }

    /// A registry that still refuses once the token flow ran answers so for a repository that
    /// does not exist or is private (Docker Hub's 401 `insufficient_scope`): the client is told
    /// the name is unknown, as the specification's `NAME_UNKNOWN` 404, and never sent a
    /// challenge, which would start its own login against the cache.
    fn upstream_refused(&self, _plan: &Plan, status: u16) -> Option<Refusal> {
        Some(Refusal {
            status: 404,
            message: format!(
                "{NAME_UNKNOWN}: the registry answered {status}: the repository does not exist, \
                 or is private to an account this cache does not pull as"
            ),
        })
    }

    /// The pull limits two registries publish for anonymous clients, per source address, on
    /// what they count as a pull, a manifest `GET` (never a `HEAD`, nor a blob): Docker Hub's 100
    /// in 6 hours (<https://docs.docker.com/docker-hub/usage/>,
    /// <https://docs.docker.com/docker-hub/usage/pulls/>), and Amazon ECR Public's one a second
    /// (<https://docs.aws.amazon.com/AmazonECR/latest/public/public-service-quotas.html>). None
    /// for a registry the cache pulls from with an account.
    fn upstream_budget(&self, upstream: &UpstreamRequest) -> Option<Budget> {
        if upstream.method != Method::Get || !upstream.url.contains("/manifests/") {
            return None;
        }
        let (_, registry, _) = self.upstream_repository(&upstream.url)?;
        if registry.authenticated() {
            return None;
        }
        if Budget::path_on(&upstream.url, config::DOCKER_HUB_UPSTREAM).is_some() {
            Some(Budget::per(
                "docker-hub-pulls",
                100,
                Duration::from_hours(6),
            ))
        } else if Budget::path_on(&upstream.url, config::PUBLIC_ECR_UPSTREAM).is_some() {
            Some(Budget::per("public-ecr-pulls", 1, Duration::from_secs(1)))
        } else {
            None
        }
    }

    fn head_validator(&self, plan: &Plan) -> Option<&'static str> {
        self.tag_key(plan.key.as_str()).map(|_| DIGEST_FIELD)
    }

    fn digest_key(&self, plan: &Plan, digest: &Digest) -> Option<CacheKey> {
        let (registry, name) = self.tag_key(plan.key.as_str())?;
        let settings = &self.config.registries[registry];
        Some(CacheKey::new(format!(
            "{}/manifests/sha256:{digest}",
            digest_scope(registry, settings, name)
        )))
    }

    fn error_document(&self, path: &str, status: u16, message: &str) -> Option<Document> {
        let body = serde_json::json!({
            "errors": [{
                "code": error_code(path, status, message),
                "message": message,
            }]
        });
        let mut headers = Headers::new();
        headers.append("content-type", "application/json");
        headers.append("docker-distribution-api-version", "registry/2.0");
        Some(Document {
            headers,
            body: Bytes::from(body.to_string()),
        })
    }
}

#[cfg(test)]
mod tests;
