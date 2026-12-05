//! The Terraform and `OpenTofu` registry protocol of cachedaddy (`type = "terraform"`): a
//! read-only pull-through cache of providers and modules from `registry.terraform.io`,
//! `registry.opentofu.org` and any registry configured, by its host.
//!
//! **Providers** are served by the provider network mirror protocol, which both CLIs use with a
//! `provider_installation { network_mirror { url = "<cache>/providers/" } }` block (HTTPS only:
//! the clients refuse any other scheme). The cache writes its two documents from the provider
//! registry protocol's:
//! - `index.json` from the registry's version listing (`<providers.v1>/<ns>/<type>/versions`);
//! - `<version>.json` from the version's checksum file (`*_SHA256SUMS`), whose URL the
//!   version's download document for `linux_amd64` names: every platform's package, linked to
//!   the cache, with its `zh:` hash (the SHA-256 of the `.zip`). An `h1:` hash is over the
//!   package's unpacked files, which no registry document carries; the client computes it
//!   itself, and records it in its lock file. When that download document cannot be had (a
//!   provider without `linux_amd64`), the version's platforms come from the version listing,
//!   without hashes.
//! - A package is fetched from the `download_url` of its own platform's download document,
//!   verified against that document's `shasum` (the protocol defines it as the package's entry
//!   in the checksum file), and kept.
//!
//! **Modules** are served by the module registry protocol itself, at
//! `<cache>/modules/<host>/`, which a client's `host` block names as the host's `modules.v1`:
//! the version listing as the registry answers it, and the download step answered with the
//! location (in `X-Terraform-Get` and as a JSON `location`, which both CLIs read) pointed at the
//! cache where it can serve it ([`module`]).
//!
//! The protocol does no I/O: a package and a module archive are planned from the cached
//! document that names them ([`Class::Dependent`]).

mod config;
mod describe;
mod mirror;
mod module;
mod path;
mod url;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Class, Document, Error, Headers, Method, Plan, Request, Result,
    UpstreamRequest,
};
use serde_json::Value;

pub use config::{Registry, TerraformConfig};

use crate::path::{Module, PROBE_ARCH, PROBE_OS, Provider, Target};
use crate::url::Url;

/// The factory, registered as `type = "terraform"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = TerraformConfig;
    const TYPE: &'static str = "terraform";

    fn build(&self, config: TerraformConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Terraform::new(config)) as Arc<Self::Plugin>) })
    }
}

/// The hosts a well-known download host redirects to: GitHub's release assets answer with a
/// redirect to signed URLs on `release-assets.githubusercontent.com` (seen on 2026-12-04 for a
/// provider's checksum file), and its API's archive links to `codeload.github.com`.
const REDIRECT_HOSTS: [(&str, &[&str]); 2] = [
    ("github.com", &["release-assets.githubusercontent.com"]),
    ("api.github.com", &["codeload.github.com"]),
];

/// The module registry's answer field naming a module's location.
const TERRAFORM_GET: &str = "x-terraform-get";

/// The field a rewritten download answer keeps the registry's own location in, which the
/// archive the cache links is fetched from.
const UPSTREAM_GET: &str = "x-cachedaddy-upstream-get";

/// One `terraform` cache.
#[derive(Debug)]
pub struct Terraform {
    config: TerraformConfig,
    /// [`REDIRECT_HOSTS`], as the core takes them.
    redirect_hosts: Vec<(String, Vec<String>)>,
}

/// Whether `host` (lowercase, no port) matches a host pattern: an exact name, or `*.<domain>`
/// for any name below it.
fn host_matches(pattern: &str, host: &str) -> bool {
    pattern
        .strip_prefix("*.")
        .map_or(pattern == host, |suffix| {
            host.strip_suffix(suffix)
                .is_some_and(|label| label.ends_with('.') && label.len() > 1)
        })
}

/// A JSON answer's fields.
fn json_headers() -> Headers {
    let mut headers = Headers::new();
    headers.append("content-type", "application/json");
    headers
}

fn get(url: String) -> Vec<UpstreamRequest> {
    vec![UpstreamRequest {
        method: Method::Get,
        url,
        headers: Headers::new(),
    }]
}

/// A plan fetching `url`.
fn fetch(key: String, class: Class, url: String, rewrite: bool, group: String) -> Plan {
    Plan {
        key: CacheKey::new(key),
        class,
        upstreams: get(url),
        expected_digest: None,
        rewrite,
        group: Some(group),
        fresh_after: Vec::new(),
        stats_type: None,
    }
}

/// A plan made from another document.
fn dependent(key: String, group: String) -> Plan {
    Plan {
        key: CacheKey::new(key),
        class: Class::Dependent,
        upstreams: Vec::new(),
        expected_digest: None,
        rewrite: false,
        group: Some(group),
        fresh_after: Vec::new(),
        stats_type: None,
    }
}

impl Terraform {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: TerraformConfig) -> Self {
        let redirect_hosts = REDIRECT_HOSTS
            .iter()
            .map(|(host, to)| {
                (
                    (*host).to_owned(),
                    to.iter().map(|&h| h.to_owned()).collect(),
                )
            })
            .collect();
        Self {
            config,
            redirect_hosts,
        }
    }

    fn registry(&self, host: &str) -> Option<&Registry> {
        self.config.registry.iter().find(|r| r.host == host)
    }

    fn target(&self, request: &Request) -> Result<Target> {
        Target::parse(&request.path, |host| self.registry(host).is_some()).ok_or(Error::NotFound)
    }

    fn registry_of(&self, host: &str) -> Result<&Registry> {
        self.registry(host).ok_or(Error::NotFound)
    }

    /// Whether the cache fetches downloads of `registry` from `url`'s host: the API's own
    /// hosts, or one of its `download_hosts`.
    fn download_allowed(registry: &Registry, url: &Url) -> bool {
        let host = url.host();
        [&registry.providers, &registry.modules]
            .iter()
            .filter_map(|api| Url::parse(api))
            .any(|api| api.host() == host)
            || registry
                .download_hosts
                .iter()
                .any(|pattern| host_matches(pattern, &host))
    }

    fn versions_url(registry: &Registry, provider: &Provider) -> String {
        format!(
            "{}/{}/{}/versions",
            registry.providers, provider.namespace, provider.kind
        )
    }

    fn download_url(
        registry: &Registry,
        provider: &Provider,
        version: &str,
        os: &str,
        arch: &str,
    ) -> String {
        format!(
            "{}/{}/{}/{version}/download/{os}/{arch}",
            registry.providers, provider.namespace, provider.kind
        )
    }

    fn module_url(registry: &Registry, module: &Module, rest: &str) -> String {
        format!(
            "{}/{}/{}/{}/{rest}",
            registry.modules, module.namespace, module.name, module.system
        )
    }

    /// The git cache a module source on `host` is pointed at, for a client at `base_url`.
    fn git_cache(&self, host: &str, base_url: &str) -> Option<String> {
        let cache = self.config.git.get(host)?;
        if cache.starts_with('/') {
            let after = base_url.find("://").map_or(0, |at| at + 3);
            let end = base_url[after..]
                .find('/')
                .map_or(base_url.len(), |at| after + at);
            Some(format!("{}{cache}", &base_url[..end]))
        } else {
            Some(cache.clone())
        }
    }

    /// A version's download location, pointed at the cache where it can serve it.
    fn location(
        &self,
        request: &Request,
        module: &Module,
        version: &str,
        original: &str,
    ) -> String {
        if let Some(pointed) = module::git(original, |host| self.git_cache(host, &request.base_url))
        {
            return pointed;
        }
        let Some(registry) = self.registry(&module.host) else {
            return original.to_owned();
        };
        let Some(download) = Url::parse(&Self::module_url(
            registry,
            module,
            &format!("{version}/download"),
        )) else {
            return original.to_owned();
        };
        match module::archive(original, &download) {
            Some(archive) if Self::download_allowed(registry, &archive.url) => {
                let mut link = format!(
                    "{}{}/{version}/archive/{}/{}{}",
                    request.base_url,
                    module.path(),
                    module::hash(original.trim()),
                    archive.file,
                    archive.subdir
                );
                if let Some(query) = &archive.query {
                    link.push('?');
                    link.push_str(query);
                }
                link
            }
            _ => original.to_owned(),
        }
    }

    /// The download step's answer, its location pointed at the cache.
    fn rewrite_download(
        &self,
        request: &Request,
        module: &Module,
        version: &str,
        document: &Document,
    ) -> Result<Document> {
        // The JSON `location` first, as OpenTofu reads it; else the field, as a 204 carries it.
        let from_body = if document.body.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            let value: Value = serde_json::from_slice(&document.body).map_err(|e| {
                Error::Invalid(format!("the module's download answer is not JSON: {e}"))
            })?;
            value
                .get("location")
                .and_then(Value::as_str)
                .filter(|location| !location.is_empty())
                .map(str::to_owned)
        };
        // A document the cache wrote already keeps the registry's own location.
        let original = document
            .headers
            .get(UPSTREAM_GET)
            .map(str::to_owned)
            .or(from_body)
            .or_else(|| document.headers.get(TERRAFORM_GET).map(str::to_owned))
            .filter(|location| !location.trim().is_empty())
            .ok_or_else(|| {
                Error::Invalid("the module's download answer names no location".to_owned())
            })?;
        if original.bytes().any(|b| b.is_ascii_control()) {
            return Err(Error::Invalid(
                "the module's download location holds a control character".to_owned(),
            ));
        }
        let location = self.location(request, module, version, &original);
        let mut headers = json_headers();
        headers.append(TERRAFORM_GET, location.clone());
        headers.append(UPSTREAM_GET, original);
        let body =
            serde_json::to_vec(&serde_json::json!({ "location": location })).unwrap_or_default();
        Ok(Document {
            headers,
            body: body.into(),
        })
    }

    /// A module archive's plan, from its version's download answer as the cache wrote it.
    fn resolve_archive(
        &self,
        request: &Request,
        module: &Module,
        version: &str,
        (hash, file): (&str, &str),
        dependency: &Document,
    ) -> Result<Plan> {
        let registry = self.registry_of(&module.host)?;
        let original = dependency
            .headers
            .get(UPSTREAM_GET)
            .ok_or(Error::NotFound)?;
        let download = Url::parse(&Self::module_url(
            registry,
            module,
            &format!("{version}/download"),
        ))
        .ok_or(Error::NotFound)?;
        let archive = module::archive(original, &download).ok_or(Error::NotFound)?;
        // A link made from another location than the registry's current one names nothing.
        if module::hash(original.trim()) != hash
            || archive.file != file
            || !Self::download_allowed(registry, &archive.url)
        {
            return Err(Error::NotFound);
        }
        let mut plan = fetch(
            request.path.clone(),
            Class::Immutable,
            archive.url.as_string(),
            false,
            module.group(),
        );
        plan.expected_digest = archive.sha256.as_deref().map(str::parse).transpose()?;
        Ok(plan)
    }

    /// A provider version's `<version>.json` (no `platform`: from the checksum file the
    /// `linux_amd64` download document names) or one platform's package, from that download
    /// document.
    fn resolve_provider(
        &self,
        request: &Request,
        provider: &Provider,
        version: &str,
        platform: Option<(&str, &str)>,
        dependency: &Document,
    ) -> Result<Plan> {
        let registry = self.registry_of(&provider.host)?;
        let (os, arch) = platform.unwrap_or((PROBE_OS, PROBE_ARCH));
        let from = Url::parse(&Self::download_url(registry, provider, version, os, arch))
            .ok_or(Error::NotFound)?;
        let document: Value = serde_json::from_slice(&dependency.body)
            .map_err(|e| Error::Invalid(format!("the download document is not JSON: {e}")))?;
        let field = |name: &str| document.get(name).and_then(Value::as_str);
        let link = |name: &str| -> Result<Url> {
            let value = field(name)
                .ok_or_else(|| Error::Invalid(format!("the download document has no {name}")))?;
            let url = from.resolve(value).ok_or_else(|| {
                Error::Invalid(format!("the download document's {name} is not a URL"))
            })?;
            if Self::download_allowed(registry, &url) {
                Ok(url)
            } else {
                Err(Error::Invalid(format!(
                    "the download document's {name} is on {}, which is not one of the \
                     registry's download_hosts",
                    url.host()
                )))
            }
        };
        if platform.is_none() {
            return Ok(fetch(
                request.path.clone(),
                Class::Mutable {
                    ttl: self.config.version_ttl.0,
                },
                link("shasums_url")?.as_string(),
                true,
                provider.group(),
            ));
        }
        if field("os").is_some_and(|named| named != os)
            || field("arch").is_some_and(|named| named != arch)
        {
            return Err(Error::Invalid(
                "the download document is for another platform".to_owned(),
            ));
        }
        let shasum = field("shasum")
            .filter(|hex| hex.len() == 64)
            .ok_or_else(|| Error::Invalid("the download document has no shasum".to_owned()))?;
        let mut plan = fetch(
            request.path.clone(),
            Class::Immutable,
            link("download_url")?.as_string(),
            false,
            provider.group(),
        );
        plan.expected_digest = Some(shasum.parse()?);
        Ok(plan)
    }
}

impl cachedaddy_api::Protocol for Terraform {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "this Terraform registry cache is read-only".to_owned(),
            ));
        }
        let index_ttl = Class::Mutable {
            ttl: self.config.index_ttl.0,
        };
        let version_ttl = Class::Mutable {
            ttl: self.config.version_ttl.0,
        };
        let path = request.path.clone();
        Ok(match self.target(request)? {
            Target::ProviderIndex(provider) => {
                let registry = self.registry_of(&provider.host)?;
                let url = Self::versions_url(registry, &provider);
                fetch(path, index_ttl, url, true, provider.group())
            }
            Target::ProviderVersion(provider, _) | Target::ProviderPackage { provider, .. } => {
                dependent(path, provider.group())
            }
            Target::ProviderDownload {
                provider,
                version,
                os,
                arch,
            } => {
                let registry = self.registry_of(&provider.host)?;
                let url = Self::download_url(registry, &provider, &version, &os, &arch);
                fetch(path, version_ttl, url, false, provider.group())
            }
            Target::ModuleVersions(module) => {
                let registry = self.registry_of(&module.host)?;
                let url = Self::module_url(registry, &module, "versions");
                fetch(path, index_ttl, url, false, module.group())
            }
            Target::ModuleDownload(module, version) => {
                let registry = self.registry_of(&module.host)?;
                let url = Self::module_url(registry, &module, &format!("{version}/download"));
                fetch(path, version_ttl, url, true, module.group())
            }
            Target::ModuleArchive { module, .. } => dependent(path, module.group()),
        })
    }

    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let body = match self.target(request)? {
            Target::ProviderIndex(_) => mirror::index(&document.body)
                .map_err(|why| Error::Invalid(format!("the version listing {why}")))?,
            Target::ProviderVersion(provider, version) => {
                mirror::version(&document.body, &provider.kind, &version).map_err(|why| {
                    Error::Invalid(format!("the checksum file of {version} {why}"))
                })?
            }
            Target::ModuleDownload(module, version) => {
                return self.rewrite_download(request, &module, &version, &document);
            }
            _ => return Err(Error::Invalid("this document is not rewritten".to_owned())),
        };
        Ok(Document {
            headers: json_headers(),
            body: body.into(),
        })
    }

    fn dependency(&self, request: &Request) -> Result<String> {
        match self.target(request)? {
            Target::ProviderVersion(provider, version) => Ok(format!(
                "{}/{version}/download/{PROBE_OS}/{PROBE_ARCH}",
                provider.path()
            )),
            Target::ProviderPackage {
                provider,
                version,
                os,
                arch,
            } => Ok(format!(
                "{}/{version}/download/{os}/{arch}",
                provider.path()
            )),
            Target::ModuleArchive {
                module, version, ..
            } => Ok(format!("{}/{version}/download", module.path())),
            _ => Err(Error::NotFound),
        }
    }

    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        match self.target(request)? {
            Target::ModuleArchive {
                module,
                version,
                hash,
                file,
            } => self.resolve_archive(request, &module, &version, (&hash, &file), &dependency),
            Target::ProviderVersion(provider, version) => {
                self.resolve_provider(request, &provider, &version, None, &dependency)
            }
            Target::ProviderPackage {
                provider,
                version,
                os,
                arch,
            } => self.resolve_provider(
                request,
                &provider,
                &version,
                Some((&os, &arch)),
                &dependency,
            ),
            _ => Err(Error::NotFound),
        }
    }

    /// A version whose `linux_amd64` download document cannot be had: its packages from the
    /// version listing, without hashes, kept apart from the document with them.
    fn unresolved(&self, request: &Request) -> Option<Plan> {
        let Ok(Target::ProviderVersion(provider, _)) = self.target(request) else {
            return None;
        };
        let registry = self.registry(&provider.host)?;
        Some(fetch(
            format!("{}?platforms", request.path),
            Class::Mutable {
                ttl: self.config.index_ttl.0,
            },
            Self::versions_url(registry, &provider),
            true,
            provider.group(),
        ))
    }

    /// The upstream credentials (`fetch.headers`) are for the APIs of the registries configured
    /// with `credentials = true`: they go to those alone, never to another registry or to a
    /// download host.
    fn upstream_credentials(&self, upstream: &UpstreamRequest) -> bool {
        let mut credited = self.config.registry.iter().filter(|r| r.credentials);
        credited.any(|registry| {
            [&registry.providers, &registry.modules].iter().any(|api| {
                upstream
                    .url
                    .strip_prefix(api.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        })
    }

    fn redirect_hosts(&self, upstream: &UpstreamRequest) -> &[String] {
        let host = Url::parse(&upstream.url).map(|url| url.host());
        self.redirect_hosts
            .iter()
            .find(|(from, _)| host.as_deref() == Some(from.as_str()))
            .map_or(&[], |(_, to)| to.as_slice())
    }

    fn stored_fields(&self) -> &'static [&'static str] {
        &[TERRAFORM_GET]
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// The registries' JSON documents and the mirror's; never a package or an archive.
    fn compressible(&self, plan: &Plan) -> bool {
        let path = plan.key.as_str().split('?').next().unwrap_or_default();
        plan.expected_digest.is_none()
            && matches!(
                Target::parse(path, |_| true),
                Some(
                    Target::ProviderIndex(_)
                        | Target::ProviderVersion(..)
                        | Target::ProviderDownload { .. }
                        | Target::ModuleVersions(_)
                )
            )
    }
}

#[cfg(test)]
mod tests;
