//! The Composer repository protocol of cachedaddy (`type = "composer"`, R8): a read-only
//! pull-through cache of a Composer repository's metadata v2 (Packagist's `repo.packagist.org`
//! by default) and of the dist archives it names.
//!
//! - **`packages.json`** is fetched and rewritten so every URL Composer reads from it names the
//!   cache, through the alias the client used: `metadata-url`, the online endpoints (`search`,
//!   `list`, `providers-api`, `notify-batch`, `security-advisories.api-url`) and the filter
//!   list's `summary-url`; and the cache becomes the repository's preferred dist mirror
//!   (`mirrors`), in place of upstream's. The Composer 1 keys are dropped. Mutable, fresh for
//!   `metadata_ttl` (ten minutes).
//! - **Package metadata** (`/p2/<vendor>/<name>.json` and `~dev.json`) is mutable like
//!   `packages.json`, revalidated with upstream's `Last-Modified` (Composer's own
//!   `If-Modified-Since` is answered by the cache), and served as upstream sent it: every
//!   `dist.url` stays upstream's. An answer older than the cached file (a lagging CDN node, which
//!   Packagist warns mirrors about) is not taken.
//! - **Dist mirror requests** (`/dists/<vendor>/<name>/<version>/<reference>.<type>`) are
//!   planned from the package's metadata ([`Class::Dependent`]): the version with that reference
//!   names the archive. A GitHub archive by commit is fetched from `codeload.github.com` (never
//!   the API, so no rate limit or token applies); an archive on one of `dist_hosts` is verified
//!   against the metadata's `shasum`, when it gives one. Both are immutable. Any other archive,
//!   or a reference the metadata does not have, is 404, and Composer goes on to the `dist.url`.
//! - **Dist requests without a version** (`/dists/<vendor>/<name>/<reference>.<type>`, which a
//!   lock written through a mirror with that template asks for) are served as the dist mirror
//!   request for the version with that reference in `/p2/<vendor>/<name>.json`, else in
//!   `~dev.json`: the same entry, verification, `min_age` and `deny`.
//! - **Online endpoints** (search, the package list, providers, install notifications, the
//!   security advisory API) are forwarded uncached to the API, or refused with `online =
//!   "refuse"`. Any other write is 405, any other path 404, without asking upstream (R43).

mod aged;
mod config;
mod describe;
mod json;
mod path;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Artefact, BoxFuture, Budget, Bytes, CacheKey, Checksum, Class, Document, Error, Headers,
    Listing, Method, Plan, Releases, Request, Result, Source, Sourced, UpstreamRequest,
};
use serde_json::{Map, Value, json};

pub use config::{Base, ComposerConfig, DistHost, Online as OnlineMode};

use path::{Mirror, Online, Target, Unversioned};

/// The factory, registered as `type = "composer"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = ComposerConfig;
    const TYPE: &'static str = "composer";

    fn build(&self, config: ComposerConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Composer::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `composer` cache.
#[derive(Debug)]
pub struct Composer {
    config: ComposerConfig,
}

/// The keys of `packages.json` dropped: Composer 1's provider listings, which Packagist no
/// longer serves and Composer 2 ignores once `metadata-url` is set. `metadata-changes-url` is
/// the feed mirrors poll, which the cache cannot keep the promise of. (Upstream's `mirrors` are
/// replaced by the cache's own.)
const DROPPED: [&str; 4] = [
    "providers-url",
    "provider-includes",
    "providers-lazy-url",
    "metadata-changes-url",
];

/// The online keys of `packages.json` and the cache's own URL for each, below `base_url`.
const ONLINE_KEYS: [(&str, &str); 4] = [
    ("notify-batch", "/downloads/"),
    ("search", "/search.json?q=%query%&type=%type%"),
    ("list", "/packages/list.json"),
    ("providers-api", "/providers/%package%.json"),
];

impl Composer {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: ComposerConfig) -> Self {
        Self { config }
    }

    const fn metadata(&self) -> Class {
        Class::Mutable {
            ttl: self.config.metadata_ttl.0,
        }
    }

    fn allowed(&self, authority: &str) -> bool {
        self.config
            .dist_hosts
            .iter()
            .any(|host| host.as_str() == authority)
    }

    /// The plan for the archive of `mirror`, from its package's metadata.
    fn archive(&self, mirror: &Mirror<'_>, metadata: &[u8]) -> Result<Plan> {
        let dist = json::find(metadata, mirror.package, mirror.reference)
            .map_err(|error| Error::Invalid(format!("the package metadata: {error}")))?
            .ok_or(Error::NotFound)?;
        // The type is in the URL Composer built; another one is not the archive it wants.
        if dist.kind.as_deref().is_some_and(|kind| kind != mirror.kind) {
            return Err(Error::NotFound);
        }
        let origin = path::origin(
            &dist.url,
            dist.shasum.as_deref(),
            self.config.codeload.as_str(),
            |authority| self.allowed(authority),
        )
        .ok_or(Error::NotFound)?;
        Ok(Plan {
            key: CacheKey::new(origin.key),
            class: Class::Immutable,
            upstreams: vec![Self::get(origin.url)],
            expected_digest: None,
            rewrite: false,
            group: Some(mirror.package.to_owned()),
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    /// The dist mirror request `unversioned` is served as: the one for the version with its
    /// reference in `metadata`.
    fn versioned(unversioned: &Unversioned<'_>, metadata: &[u8]) -> Result<String> {
        let dist = json::find(metadata, unversioned.package, unversioned.reference)
            .map_err(|error| Error::Invalid(format!("the package metadata: {error}")))?
            .ok_or(Error::NotFound)?;
        if dist
            .kind
            .as_deref()
            .is_some_and(|kind| kind != unversioned.kind)
        {
            return Err(Error::NotFound);
        }
        dist.version
            .and_then(|version| unversioned.with_version(&version))
            .ok_or(Error::NotFound)
    }

    /// Whether the online endpoints go upstream.
    fn online(&self) -> Option<&Base> {
        self.config
            .api
            .as_ref()
            .filter(|_| self.config.online == OnlineMode::PassThrough)
    }

    fn get(url: String) -> UpstreamRequest {
        UpstreamRequest {
            method: Method::Get,
            url,
            headers: Headers::new(),
        }
    }

    /// A stored document of the repository itself.
    fn document(&self, path: &str, rewrite: bool, group: Option<String>) -> Plan {
        Plan {
            key: CacheKey::new(path),
            class: self.metadata(),
            upstreams: vec![Self::get(format!(
                "{}{path}",
                self.config.upstream.as_str()
            ))],
            expected_digest: None,
            rewrite,
            group,
            fresh_after: Vec::new(),
            stats_type: None,
        }
    }

    /// An online endpoint, forwarded uncached.
    fn online_plan(&self, request: &Request, online: Online) -> Result<Plan> {
        let allowed = match online {
            Online::Search | Online::List | Online::Providers => {
                matches!(request.method, Method::Get | Method::Head)
            }
            Online::Downloads => request.method == Method::Post,
            Online::Advisories => {
                matches!(request.method, Method::Get | Method::Head | Method::Post)
            }
        };
        if !allowed {
            return Err(read_only());
        }
        let api = self.online().ok_or(Error::NotFound)?;
        let query = request.query.as_deref().filter(|query| !query.is_empty());
        let url = match query {
            Some(query) => format!("{}{}?{query}", api.as_str(), request.path),
            None => format!("{}{}", api.as_str(), request.path),
        };
        let mut headers = Headers::new();
        for name in ["accept", "content-type"] {
            if let Some(value) = request.headers.get(name) {
                headers.append(name, value);
            }
        }
        Ok(Plan {
            key: CacheKey::new(request.path.as_str()),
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

    /// `packages.json`, its URLs the cache's.
    fn rewrite_root(&self, base: &str, body: &[u8]) -> Result<Vec<u8>> {
        let mut root: Map<String, Value> = serde_json::from_slice(body).map_err(|error| {
            Error::Invalid(format!(
                "the repository's packages.json is not a JSON object: {error}"
            ))
        })?;
        if !root.get("metadata-url").is_some_and(Value::is_string) {
            return Err(Error::Invalid(
                "the repository's packages.json has no metadata-url: only Composer 2 \
                 repositories (metadata v2) are served"
                    .to_owned(),
            ));
        }
        root.insert(
            "metadata-url".to_owned(),
            format!("{base}/p2/%package%.json").into(),
        );
        for key in DROPPED {
            root.remove(key);
        }
        // Composer tries a preferred mirror before each archive's own URL, and that URL next
        // (`Package::getUrls`, `FileDownloader`).
        root.insert(
            "mirrors".to_owned(),
            json!([{
                "dist-url": format!("{base}/dists/%package%/%version%/%reference%.%type%"),
                "preferred": true,
            }]),
        );
        let online = self.online().is_some();
        for (key, below) in ONLINE_KEYS {
            if online && root.contains_key(key) {
                root.insert(key.to_owned(), format!("{base}{below}").into());
            } else {
                root.remove(key);
            }
        }
        if let Some(Value::Object(advisories)) = root.get_mut("security-advisories") {
            if online && advisories.contains_key("api-url") {
                advisories.insert(
                    "api-url".to_owned(),
                    format!("{base}{}", Online::Advisories.path()).into(),
                );
            } else {
                advisories.remove("api-url");
            }
        }
        // Without an `api-url`, Composer requires an available-package list (it throws
        // otherwise, ComposerRepository::loadRootServerFile); `*/*` names every package, so
        // advisories still come from each package's metadata.
        let listed = root.contains_key("available-packages")
            || root.contains_key("available-package-patterns");
        let needs_list = matches!(
            root.get("security-advisories"),
            Some(Value::Object(advisories)) if !advisories.contains_key("api-url")
        );
        if needs_list && !listed {
            root.insert(
                "available-package-patterns".to_owned(),
                Value::Array(vec!["*/*".into()]),
            );
        }
        if let Some(Value::Object(filter)) = root.get_mut("filter") {
            // The per-package lists come with the metadata; the summary is a file of the
            // repository's own, the API's POST endpoint is not served.
            filter.remove("api-url");
            let summary = filter
                .get("summary-url")
                .and_then(Value::as_str)
                .and_then(|url| self.list_path(url));
            match summary {
                Some(path) => {
                    filter.insert("summary-url".to_owned(), format!("{base}{path}").into());
                }
                None => {
                    filter.remove("summary-url");
                }
            }
        }
        serde_json::to_vec(&root).map_err(|error| Error::Other(Box::new(error)))
    }

    /// The path below the cache of a filter list's URL, if the cache serves it: a `/lists/` file
    /// on the upstream, given absolute or root-relative.
    fn list_path<'u>(&self, url: &'u str) -> Option<&'u str> {
        let upstream = self.config.upstream.as_str();
        let path = url.strip_prefix(upstream).unwrap_or(url);
        let ok = path.starts_with("/lists/") && matches!(path::target(path), Ok(Target::List));
        ok.then_some(path)
    }
}

/// A write: answered 405.
fn read_only() -> Error {
    Error::Unsupported(
        "this Composer repository cache is read-only: package submissions and updates go to \
         the repository itself"
            .to_owned(),
    )
}

impl cachedaddy_api::Protocol for Composer {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        let read = matches!(request.method, Method::Get | Method::Head);
        Ok(match path::target(&request.path)? {
            Target::Online(online) => return self.online_plan(request, online),
            _ if !read => return Err(read_only()),
            Target::Root => self.document("/packages.json", true, None),
            Target::Metadata { name } => self.document(&request.path, false, Some(name.to_owned())),
            Target::List => self.document(&request.path, false, None),
            Target::Mirror(Mirror { package, .. })
            | Target::Unversioned(Unversioned { package, .. }) => Plan {
                key: CacheKey::new(request.path.as_str()),
                class: Class::Dependent,
                upstreams: Vec::new(),
                expected_digest: None,
                rewrite: false,
                group: Some(package.to_owned()),
                fresh_after: Vec::new(),
                stats_type: None,
            },
        })
    }

    /// A dist mirror request's package metadata: `~dev.json` for a dev version. For one without
    /// a version, the tagged releases first.
    fn dependency(&self, request: &Request) -> Result<String> {
        match path::target(&request.path)? {
            Target::Mirror(mirror) => Ok(mirror.metadata()),
            Target::Unversioned(unversioned) => Ok(unversioned.metadata()),
            _ => Err(Error::NotFound),
        }
    }

    /// A dist request without a version whose reference no tagged release has: the dev
    /// versions (branches), `~dev.json`.
    fn fallback_dependency(&self, request: &Request) -> Option<String> {
        match path::target(&request.path).ok()? {
            Target::Unversioned(unversioned) => Some(unversioned.dev_metadata()),
            _ => None,
        }
    }

    fn resolves_to_path(&self, request: &Request) -> bool {
        matches!(path::target(&request.path), Ok(Target::Unversioned(_)))
    }

    /// A dist request without a version, served as the dist mirror request for the version the
    /// metadata gives its reference (its `version_normalized`, as Composer fills `%version%`),
    /// so it is the same entry, verified and judged by `min_age` and `deny` as that one. A
    /// reference no version has, or of another type, is 404, as for the mirror request.
    fn resolve_path(&self, request: &Request, dependency: Document) -> Result<String> {
        match path::target(&request.path)? {
            Target::Unversioned(unversioned) => Self::versioned(&unversioned, &dependency.body),
            _ => Err(Error::NotFound),
        }
    }

    /// The archive of the version whose dist reference the request names. A reference the
    /// metadata does not have is 404, whether it is newer than the cached file or was never
    /// there: Composer goes on to the archive's own URL, and the next revalidation of the file
    /// (within `metadata_ttl`) brings a new release in. Revalidating on a miss would let any
    /// client send the cache upstream at will.
    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        match path::target(&request.path)? {
            Target::Mirror(mirror) => self.archive(&mirror, &dependency.body),
            _ => Err(Error::NotFound),
        }
    }

    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let base = request.base_url.as_str();
        let body = match path::target(&request.path)? {
            Target::Root => self.rewrite_root(base, &document.body)?,
            _ => return Err(Error::Invalid("only packages.json is rewritten".to_owned())),
        };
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

    /// Packagist asks for at most 10 requests at once (20 for a client that fetches nothing but
    /// its static files, which the online endpoints are not) from one client
    /// (<https://packagist.org/apidoc>): repo.packagist.org and packagist.org share them.
    fn upstream_budget(&self, upstream: &UpstreamRequest) -> Option<Budget> {
        [config::DEFAULT_UPSTREAM, config::DEFAULT_API]
            .iter()
            .any(|origin| Budget::path_on(&upstream.url, origin).is_some())
            .then(|| Budget::at_once("packagist", 10))
    }

    /// A package's metadata file is a listing of its tagged versions, each dated by its `time`;
    /// a dist mirror request is an artefact of one, dated by that file. Dev versions (branches,
    /// `~dev.json`) are not judged: a branch has no release, its `time` is its last commit's.
    fn aged(&self, request: &Request, _plan: &Plan) -> Option<Aged> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return None;
        }
        match path::target(&request.path).ok()? {
            Target::Metadata { name } if !request.path.ends_with("~dev.json") => {
                Some(Aged::Listing(Listing {
                    package: name.to_owned(),
                    source: None,
                    view: String::new(),
                }))
            }
            Target::Mirror(mirror) => {
                let metadata = mirror.metadata();
                (!metadata.ends_with("~dev.json")).then(|| {
                    Aged::Artefact(Artefact {
                        package: mirror.package.to_owned(),
                        version: mirror.version.to_owned(),
                        released: None,
                        listing: Source::path(metadata),
                    })
                })
            }
            _ => None,
        }
    }

    fn release_times(
        &self,
        request: &Request,
        document: &Document,
        _sources: &[Sourced],
        _cutoff: SystemTime,
    ) -> Result<Releases> {
        let Target::Metadata { name } = path::target(&request.path)? else {
            return Err(Error::Invalid("not a package's metadata".to_owned()));
        };
        Ok(Releases {
            versions: aged::release_times(&document.body, name)?,
            more: Vec::new(),
        })
    }

    fn withhold(
        &self,
        request: &Request,
        document: Document,
        _sources: &[Sourced],
        held: &[String],
    ) -> Result<Document> {
        let Target::Metadata { name } = path::target(&request.path)? else {
            return Err(Error::Invalid("not a package's metadata".to_owned()));
        };
        if held.is_empty() {
            return Ok(document);
        }
        Ok(Document {
            body: Bytes::from(aged::withhold(&document.body, name, held)?),
            headers: document.headers,
        })
    }

    /// Package names in lowercase, as Composer asks for them.
    fn package_name(&self, name: &str) -> String {
        name.to_ascii_lowercase()
    }

    /// The SHA-1 of an archive on one of `dist_hosts` (the metadata's `shasum`), which its key
    /// names.
    fn request_checksums(&self, request: &Request, plan: &Plan) -> Vec<Checksum> {
        let _ = request;
        if plan.class != Class::Immutable {
            return Vec::new();
        }
        path::key_sha1(plan.key.as_str())
            .and_then(Checksum::from_hex)
            .into_iter()
            .collect()
    }

    /// `packages.json`, the metadata files and the filter lists: JSON. Never a dist archive.
    fn compressible(&self, plan: &Plan) -> bool {
        matches!(plan.class, Class::Mutable { .. })
    }

    fn kept_headers(&self, plan: &Plan) -> &'static [&'static str] {
        if matches!(plan.class, Class::Mutable { .. }) {
            &[LAST_MODIFIED]
        } else {
            &[]
        }
    }

    /// A metadata file whose `Last-Modified` is before the cached one's: a CDN node behind the
    /// one asked before. Packagist tells mirrors to make sure a file's `Last-Modified` is no
    /// older than the change they know of, since internal mirroring delays can serve an
    /// outdated file (its API docs, *Track package updates*). Only when both carry one.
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

const LAST_MODIFIED: &str = "last-modified";

#[cfg(test)]
mod tests;
