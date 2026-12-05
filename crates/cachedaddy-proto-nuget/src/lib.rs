//! The `NuGet` v3 protocol of cachedaddy (`type = "nuget"`): a read-only pull-through cache of one
//! `NuGet` v3 feed (Microsoft's "`NuGet` Server API": a service index naming the feed's resources,
//! each at an absolute URL), nuget.org's by default. Clients add the cache's service index as a
//! package source, `<cache>/v3/index.json`.
//!
//! The cache's own layout, below its prefix:
//!
//! | Path | What | Class |
//! |---|---|---|
//! | `/v3/index.json` | the feed's service index | mutable, `index_ttl` (1 hour), rewritten |
//! | `/flat/<scheme>/<authority><base>/<id>/index.json` | a package's version list | mutable, `metadata_ttl` (10 minutes) |
//! | `/flat/<scheme>/<authority><base>/<id>/<version>/<id>.<version>.nupkg` | a package | immutable, verified by its answer's SHA-512 |
//! | `/flat/<scheme>/<authority><base>/<id>/<version>/<id>.nuspec` or `.../readme` | its manifest or README | immutable |
//! | `/registration/<scheme>/<authority><path>.json` | a registration index, page or leaf | mutable, `metadata_ttl`, rewritten |
//! | `/search/<scheme>/<authority><path>[?<query>]` | search and autocomplete | passed through |
//! | `/vulnerabilities/<scheme>/<authority><path>.json` | the vulnerability index | mutable, `metadata_ttl`, rewritten |
//! | `/data/<scheme>/<authority><path>.json` | a vulnerability file, the repository signatures | mutable, `metadata_ttl` |
//! | `/publish[/...]` | push, delete and relist | refused, 405 |
//! | `/registration-of/<id>` | a package's registration index, for a minimum release age | as the hive's index, planned from the service index |
//!
//! Everything else is 404, any method but `GET` and `HEAD` 405. Every link carries the upstream
//! URL it stands for, so a request is mapped back to it with no lookup: the protocol does no
//! I/O. Only the service index's own host and `resource_hosts` are fetched from; a resource
//! anywhere else is left pointing there.
//!
//! With a minimum release age, a version list and a registration index or page are served
//! without the versions still held (dated by their registration leaves' `published`), and a held
//! version's package, manifest and README are 404; a denied version's are 403 (see `aged`).

mod aged;
mod config;
mod describe;
mod json;
mod url;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Algorithm, BoxFuture, CacheKey, Checksum, Class, Document, Error, Headers, Method, Plan,
    Releases, Request, Result, Sourced, UpstreamRequest,
};
use serde::Deserialize;

pub use config::NugetConfig;

use crate::json::{Step, rewrite_strings};
use crate::url::{Url, authority_ok, path_ok, visible};

/// The factory, registered as `type = "nuget"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = NugetConfig;
    const TYPE: &'static str = "nuget";

    fn build(&self, config: NugetConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Nuget::new(config)) as Arc<Self::Plugin>) })
    }
}

/// The service index's path below the cache's prefix.
pub const SERVICE_INDEX: &str = "/v3/index.json";

/// Where the publishing resources point: every request there is refused.
const PUBLISH: &str = "/publish";

/// The field nuget.org's package storage names a package's SHA-512 in, base64: the catalog's
/// `packageHash` of the same package.
const BLOB_SHA512: &str = "x-ms-meta-sha512";

/// What a resource is to the cache, and the first segment of its links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `PackageBaseAddress` (the flat container) and `ReadmeUriTemplate`, which is below it.
    Flat,
    /// `RegistrationsBaseUrl` in every version: the registration hives.
    Registration,
    /// `SearchQueryService` and `SearchAutocompleteService`.
    Search,
    /// `VulnerabilityInfo`: the index of the vulnerability files.
    Vulnerabilities,
    /// A JSON document served as the feed sends it: a vulnerability file,
    /// `RepositorySignatures`.
    Data,
}

impl Kind {
    const ALL: [Self; 5] = [
        Self::Flat,
        Self::Registration,
        Self::Search,
        Self::Vulnerabilities,
        Self::Data,
    ];

    const fn segment(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::Registration => "registration",
            Self::Search => "search",
            Self::Vulnerabilities => "vulnerabilities",
            Self::Data => "data",
        }
    }
}

/// What a resource of the service index is to the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Served at links of this kind.
    Served(Kind),
    /// Publishing: pointed at the cache, which refuses it.
    Publish,
}

/// What the service index's resource of `@type` `kind` is to the cache; `None` for one left as
/// the feed wrote it: the catalog, the web pages' templates and the resources no client of the
/// API uses.
fn resource_role(kind: &str) -> Option<Role> {
    let name = kind.split('/').next().unwrap_or_default();
    Some(match name {
        "PackageBaseAddress" | "ReadmeUriTemplate" => Role::Served(Kind::Flat),
        "RegistrationsBaseUrl" => Role::Served(Kind::Registration),
        "SearchQueryService" | "SearchAutocompleteService" => Role::Served(Kind::Search),
        "VulnerabilityInfo" => Role::Served(Kind::Vulnerabilities),
        "RepositorySignatures" => Role::Served(Kind::Data),
        "PackagePublish" | "SymbolPackagePublish" => Role::Publish,
        _ => return None,
    })
}

/// Whether `path`'s last segment ends in `.<extension>`, compared without case.
fn has_extension(path: &str, extension: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|found| found.eq_ignore_ascii_case(extension))
}

/// A file of the flat container, read from a path's last segments.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Flat {
    /// `<id>/index.json`.
    Versions { id: String },
    /// `<id>/<version>/<id>.<version>.nupkg`.
    Package { id: String, version: String },
    /// `<id>/<version>/<id>.nuspec` or `<id>/<version>/readme`.
    File { id: String, version: String },
}

impl Flat {
    fn parse(path: &str) -> Option<Self> {
        let segments: Vec<&str> = path.split('/').collect();
        let last = |n: usize| {
            segments
                .len()
                .checked_sub(n)
                .and_then(|at| segments.get(at))
                .copied()
                .filter(|segment| !segment.is_empty())
        };
        let file = last(1)?;
        let id = last(2)?;
        if file == "index.json" {
            return Some(Self::Versions { id: id.to_owned() });
        }
        let (id, version) = (last(3)?, id);
        let (owned, version_owned) = (id.to_owned(), version.to_owned());
        if file == format!("{id}.{version}.nupkg") {
            Some(Self::Package {
                id: owned,
                version: version_owned,
            })
        } else if file == format!("{id}.nuspec") || file == "readme" {
            Some(Self::File {
                id: owned,
                version: version_owned,
            })
        } else {
            None
        }
    }
}

/// The service index, as far as the rewrite reads it.
#[derive(Deserialize)]
struct ServiceIndex {
    resources: Vec<Resource>,
}

#[derive(Deserialize)]
struct Resource {
    #[serde(rename = "@type", default)]
    kind: Option<serde_json::Value>,
}

/// Where the service index's resource URLs are.
const RESOURCE_IDS: [Step; 3] = [Step::Key("resources"), Step::Each, Step::Key("@id")];

/// Where a vulnerability index's file URLs are: it is an array of `{"@name", "@id",
/// "@updated"}`.
const VULNERABILITY_IDS: [Step; 2] = [Step::Each, Step::Key("@id")];

/// The URLs of a registration index, page or leaf that name registration documents: its own
/// `@id`, `parent` and `registration`, those of the pages in an index and of the leaves in a page
/// (inlined in an index or not). A catalog entry's URLs, and its dependencies' `registration`, are
/// left as the feed wrote them.
const REGISTRATION_URLS: [&[Step]; 8] = [
    &[Step::Key("@id")],
    &[Step::Key("parent")],
    &[Step::Key("registration")],
    &[Step::Key("items"), Step::Each, Step::Key("@id")],
    &[Step::Key("items"), Step::Each, Step::Key("parent")],
    &[Step::Key("items"), Step::Each, Step::Key("registration")],
    &[
        Step::Key("items"),
        Step::Each,
        Step::Key("items"),
        Step::Each,
        Step::Key("@id"),
    ],
    &[
        Step::Key("items"),
        Step::Each,
        Step::Key("items"),
        Step::Each,
        Step::Key("registration"),
    ],
];

/// The URLs of a registration document that name a package in the flat container:
/// `packageContent`, of a leaf and of its catalog entry (kept there "for legacy reasons").
const PACKAGE_URLS: [&[Step]; 5] = [
    &[Step::Key("packageContent")],
    &[Step::Key("items"), Step::Each, Step::Key("packageContent")],
    &[
        Step::Key("items"),
        Step::Each,
        Step::Key("catalogEntry"),
        Step::Key("packageContent"),
    ],
    &[
        Step::Key("items"),
        Step::Each,
        Step::Key("items"),
        Step::Each,
        Step::Key("packageContent"),
    ],
    &[
        Step::Key("items"),
        Step::Each,
        Step::Key("items"),
        Step::Each,
        Step::Key("catalogEntry"),
        Step::Key("packageContent"),
    ],
];

/// One `nuget` cache.
#[derive(Debug)]
pub struct Nuget {
    config: NugetConfig,
    /// The service index's URL, parsed.
    index: Url,
}

/// A request for one of the feed's resources, read back from its link.
#[derive(Debug, PartialEq, Eq)]
struct Link {
    kind: Kind,
    url: Url,
}

impl Nuget {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: NugetConfig) -> Self {
        let index = config.index();
        Self { config, index }
    }

    /// Whether the cache fetches resources from `host` (lowercase, no port).
    fn host_allowed(&self, host: &str) -> bool {
        host == self.index.host()
            || self.config.resource_hosts.iter().any(|pattern| {
                pattern
                    .strip_prefix("*.")
                    .map_or(pattern == host, |suffix| {
                        host.strip_suffix(suffix)
                            .is_some_and(|label| label.ends_with('.') && label.len() > 1)
                    })
            })
    }

    /// The cache's link for the feed's `url`, a resource of `kind`, if the cache serves it.
    fn link(&self, base: &str, kind: Kind, url: &str) -> Option<String> {
        let url = Url::parse(url)?;
        if !self.host_allowed(&url.host()) {
            return None;
        }
        let mut link = format!(
            "{base}/{}/{}/{}{}",
            kind.segment(),
            url.scheme,
            url.authority,
            url.path
        );
        if let Some(query) = &url.query {
            link.push('?');
            link.push_str(query);
        }
        if let Some(fragment) = &url.fragment {
            link.push('#');
            link.push_str(fragment);
        }
        Some(link)
    }

    /// Reads a link back; `None` for one the cache would not serve.
    fn parse_link(&self, path: &str, query: Option<&str>) -> Option<Link> {
        let rest = path.strip_prefix('/')?;
        let (segment, rest) = rest.split_once('/')?;
        let kind = Kind::ALL
            .into_iter()
            .find(|kind| kind.segment() == segment)?;
        let (scheme, rest) = rest.split_once('/')?;
        let end = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        let path = if path.is_empty() { "/" } else { path };
        // Only search takes a query: the client's search terms.
        let query_ok = match kind {
            Kind::Search => query.is_none_or(visible),
            _ => query.is_none(),
        };
        let valid = matches!(scheme, "http" | "https")
            && authority_ok(authority)
            && path_ok(path)
            && query_ok;
        if !valid {
            return None;
        }
        let url = Url {
            scheme: scheme.to_owned(),
            authority: authority.to_owned(),
            path: path.to_owned(),
            query: query.map(str::to_owned),
            fragment: None,
        };
        self.host_allowed(&url.host()).then_some(Link { kind, url })
    }

    fn plan(key: String, class: Class, url: String, rewrite: bool, group: Option<String>) -> Plan {
        Plan {
            key: CacheKey::new(key),
            class,
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url,
                headers: Headers::new(),
            }],
            expected_digest: None,
            rewrite,
            group,
            fresh_after: Vec::new(),
            stats_type: None,
        }
    }

    fn rewrite_service_index(&self, base: &str, body: &[u8]) -> Result<Vec<u8>> {
        let index: ServiceIndex = serde_json::from_slice(body).map_err(|error| {
            Error::Invalid(format!("the feed's service index is not one: {error}"))
        })?;
        let roles: Vec<Option<Role>> = index
            .resources
            .iter()
            .map(|resource| match &resource.kind {
                Some(serde_json::Value::String(kind)) => resource_role(kind),
                _ => None,
            })
            .collect();
        rewrite_strings(body, &[&RESOURCE_IDS], |_, indices, url| {
            match roles.get(*indices.first()?)? {
                Some(Role::Served(kind)) => self.link(base, *kind, url),
                Some(Role::Publish) => Some(format!("{base}{PUBLISH}")),
                None => None,
            }
        })
        .map_err(|error| Error::Invalid(format!("the feed's service index is not JSON: {error}")))
    }

    fn rewrite_registration(&self, base: &str, body: &[u8]) -> Result<Vec<u8>> {
        let paths: Vec<&[Step]> = REGISTRATION_URLS
            .iter()
            .chain(&PACKAGE_URLS)
            .copied()
            .collect();
        rewrite_strings(body, &paths, |path, _, url| {
            let kind = if path < REGISTRATION_URLS.len() {
                Kind::Registration
            } else {
                Kind::Flat
            };
            self.link(base, kind, url)
        })
        .map_err(|error| Error::Invalid(format!("the registration document is not JSON: {error}")))
    }

    fn rewrite_vulnerabilities(&self, base: &str, body: &[u8]) -> Result<Vec<u8>> {
        rewrite_strings(body, &[&VULNERABILITY_IDS], |_, _, url| {
            self.link(base, Kind::Data, url)
        })
        .map_err(|error| Error::Invalid(format!("the vulnerability index is not JSON: {error}")))
    }
}

impl cachedaddy_api::Protocol for Nuget {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        let read_only = || {
            Error::Unsupported(
                "this NuGet cache is read-only: pushing, deleting and relisting are refused"
                    .to_owned(),
            )
        };
        if request.path == PUBLISH || request.path.starts_with(&format!("{PUBLISH}/")) {
            return Err(read_only());
        }
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(read_only());
        }
        if let Some(plan) = Self::plan_registration_of(request) {
            return plan;
        }
        let metadata = Class::Mutable {
            ttl: self.config.metadata_ttl.0,
        };
        if request.path == SERVICE_INDEX {
            if request.query.is_some() {
                return Err(Error::NotFound);
            }
            return Ok(Self::plan(
                SERVICE_INDEX.to_owned(),
                Class::Mutable {
                    ttl: self.config.index_ttl.0,
                },
                self.config.upstream.clone(),
                true,
                None,
            ));
        }
        let link = self
            .parse_link(&request.path, request.query.as_deref())
            .ok_or(Error::NotFound)?;
        let url = link.url.as_string();
        let json = has_extension(&link.url.path, "json");
        let key = request.path.clone();
        match link.kind {
            Kind::Flat => match Flat::parse(&link.url.path).ok_or(Error::NotFound)? {
                Flat::Versions { id } => Ok(Self::plan(key, metadata, url, false, Some(id))),
                Flat::Package { id, .. } | Flat::File { id, .. } => {
                    Ok(Self::plan(key, Class::Immutable, url, false, Some(id)))
                }
            },
            Kind::Registration | Kind::Vulnerabilities if json => {
                Ok(Self::plan(key, metadata, url, true, None))
            }
            Kind::Data if json => Ok(Self::plan(key, metadata, url, false, None)),
            Kind::Search => Ok(Self::plan(key, Class::PassThrough, url, false, None)),
            Kind::Registration | Kind::Vulnerabilities | Kind::Data => Err(Error::NotFound),
        }
    }

    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let base = request.base_url.as_str();
        let body = if request.path == SERVICE_INDEX {
            self.rewrite_service_index(base, &document.body)?
        } else if request.path.starts_with(aged::REGISTRATION_OF) {
            self.rewrite_registration(base, &document.body)?
        } else {
            match self.parse_link(&request.path, None).map(|link| link.kind) {
                Some(Kind::Registration) => self.rewrite_registration(base, &document.body)?,
                Some(Kind::Vulnerabilities) => {
                    self.rewrite_vulnerabilities(base, &document.body)?
                }
                _ => {
                    return Err(Error::Invalid(format!(
                        "{} is not a document the cache rewrites",
                        request.path
                    )));
                }
            }
        };
        let mut headers = Headers::new();
        headers.append(
            "content-type",
            document
                .headers
                .get("content-type")
                .unwrap_or("application/json"),
        );
        Ok(Document {
            headers,
            body: body.into(),
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// The upstream credentials (`fetch.headers`) are the feed's: they go to its service
    /// index's origin only, never to another host its resources are on.
    fn upstream_credentials(&self, upstream: &UpstreamRequest) -> bool {
        upstream
            .url
            .strip_prefix(&self.index.origin())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']))
    }

    /// A package's SHA-512 as nuget.org's package storage names it, in the answer's
    /// `x-ms-meta-sha512` (base64): the same digest as the catalog's `packageHash`.
    fn answer_checksums(&self, plan: &Plan, headers: &Headers) -> Vec<Checksum> {
        let package = plan.class == Class::Immutable && has_extension(plan.key.as_str(), "nupkg");
        if !self.config.verify_blob_sha512 || !package {
            return Vec::new();
        }
        headers
            .get(BLOB_SHA512)
            .into_iter()
            .flat_map(|value| Checksum::from_sri(&format!("sha512-{}", value.trim())))
            .filter(|checksum| checksum.algorithm == Algorithm::Sha512)
            .collect()
    }

    /// The JSON documents, all mutable; never a package, nor its manifest.
    fn compressible(&self, plan: &Plan) -> bool {
        matches!(plan.class, Class::Mutable { .. })
    }

    /// `/registration-of/<id>` is planned from the service index, which names the hive.
    fn dependency(&self, request: &Request) -> Result<String> {
        Self::registration_dependency(request)
    }

    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        self.resolve_registration(request, &dependency)
    }

    /// A version list and a registration index or page are listings of one package's versions;
    /// a package, its manifest and its README are artefacts of one version, dated by the version
    /// list beside them.
    fn aged(&self, request: &Request, _plan: &Plan) -> Option<Aged> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return None;
        }
        self.aged_request(request)
    }

    fn release_times(
        &self,
        request: &Request,
        document: &Document,
        sources: &[Sourced],
        _cutoff: SystemTime,
    ) -> Result<Releases> {
        self.times(request, document, sources)
    }

    fn withhold(
        &self,
        request: &Request,
        document: Document,
        _sources: &[Sourced],
        held: &[String],
    ) -> Result<Document> {
        self.without(request, document, held)
    }

    /// Package IDs are compared without case, and the flat container writes them lowercase.
    fn package_name(&self, name: &str) -> String {
        name.trim().to_ascii_lowercase()
    }

    /// A version in `NuGet`'s normal form, as the flat container writes it: `1.0` and
    /// `1.0.0.0` are `1.0.0`, without case or build metadata.
    fn version_name(&self, version: &str) -> String {
        aged::normalize(version)
    }
}

#[cfg(test)]
mod tests;
