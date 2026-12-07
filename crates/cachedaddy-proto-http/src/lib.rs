//! The generic HTTP pull-through protocol of cachedaddy (`type = "http"`, R13): any upstream,
//! an allowlist of path patterns (404 outside it), a class per pattern, and named presets for
//! well-known upstreams (codeload, mise's version lists, GitHub release downloads, the GitHub
//! API's release listings, Homebrew's JSON API, the Go vulnerability database, Julia's package
//! servers, Playwright's browser builds).
//!
//! It maps a request to a [`Plan`]: the key is the request's normal path (plus its query, if the
//! cache keys queries), the upstreams are each base URL with that path appended, the class comes
//! from the first matching rule, and the stats group is the path's leading segments. The core
//! does the rest: redirects, ranges, revalidation, stale on failure, coalescing. A cache with
//! `github_api` verifies tagged GitHub release assets against their release's JSON ([`github`]);
//! one with `rewrite_links` points a paginated answer's `Link` at itself.

mod config;
mod describe;
mod github;
mod path;
mod pattern;
mod preset;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, Budget, CacheKey, Class, Document, Error, Headers, Method, Plan, Refusal, Request,
    Result, UpstreamRequest,
};

pub use config::{ClassName, GithubApi, HttpConfig, QueryMode, Rule, Upstream};
pub use pattern::Pattern;
pub use preset::Preset;

/// GitHub's REST API.
const GITHUB_API: &str = "https://api.github.com";

/// The factory, registered as `type = "http"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = HttpConfig;
    const TYPE: &'static str = "http";

    fn build(&self, config: HttpConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Http::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `http` cache.
#[derive(Debug)]
pub struct Http {
    config: HttpConfig,
    /// The preset's redirect hosts ([`Preset::redirect_hosts`]).
    redirect_hosts: Vec<String>,
}

impl Http {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: HttpConfig) -> Self {
        let redirect_hosts = config
            .preset
            .map_or_default(Preset::redirect_hosts)
            .iter()
            .map(|host| (*host).to_owned())
            .collect();
        Self {
            config,
            redirect_hosts,
        }
    }

    /// The class of a normal path: the first matching rule's, else the cache's.
    fn class(&self, normal: &str) -> Class {
        let (class, ttl) = self
            .config
            .rules
            .iter()
            .find(|rule| rule.path.matches(normal))
            .map_or((self.config.class, None), |rule| (rule.class, rule.ttl));
        match class {
            ClassName::Immutable => Class::Immutable,
            ClassName::Mutable => Class::Mutable {
                ttl: ttl.unwrap_or(self.config.ttl).0,
            },
            ClassName::PassThrough => Class::PassThrough,
        }
    }

    /// The stats group: the first `group` segments of a normal path, joined by `/`.
    fn group(&self, normal: &str) -> Option<String> {
        let mut group = String::new();
        for segment in path::segments_of(normal)
            .filter(|segment| !segment.is_empty())
            .take(self.config.group)
        {
            if !group.is_empty() {
                group.push('/');
            }
            group.push_str(segment);
        }
        (!group.is_empty()).then_some(group)
    }

    /// The GitHub API release JSON is fetched from, when tagged assets are verified.
    fn github_api(&self) -> Option<&Upstream> {
        self.config.github_api.as_ref().and_then(GithubApi::url)
    }

    /// Whether `url` is on the GitHub API release JSON is fetched from.
    fn on_github_api(&self, url: &str) -> bool {
        self.github_api().is_some_and(|api| {
            url.strip_prefix(api.as_str())
                .is_some_and(|tail| tail.is_empty() || tail.starts_with(['/', '?']))
        })
    }

    /// The plan by the cache's paths and rules alone, for a request whose path is `normal`.
    fn plain(&self, request: &Request, normal: String) -> Result<Plan> {
        let allowed = self.config.paths.iter().any(|p| p.matches(&normal))
            && !self.config.deny_paths.iter().any(|p| p.matches(&normal));
        if !allowed {
            return Err(Error::NotFound);
        }
        let query = request.query.as_deref().filter(|query| !query.is_empty());
        if self.config.query == QueryMode::Refuse && query.is_some() {
            return Err(Error::Invalid(
                "this cache takes no query string".to_owned(),
            ));
        }
        let class = self.class(&normal);
        let group = self.group(&normal);
        let target = match (self.config.query, query) {
            (QueryMode::Key, Some(query)) => format!("{normal}?{query}"),
            // The path itself, not a copy: a plan is made for every hit.
            _ => normal,
        };
        // A cached object is always fetched whole with GET (a HEAD that misses fills the cache);
        // a pass-through request goes upstream as the client sent it.
        let method = if class == Class::PassThrough {
            request.method
        } else {
            Method::Get
        };
        let upstreams = self
            .config
            .upstream
            .iter()
            .map(|base| {
                let mut url = String::with_capacity(base.as_str().len() + target.len());
                url.push_str(base.as_str());
                url.push_str(&target);
                UpstreamRequest {
                    method,
                    url,
                    headers: Headers::new(),
                }
            })
            .collect();
        Ok(Plan {
            key: CacheKey::new(target),
            class,
            upstreams,
            expected_digest: None,
            rewrite: self.config.rewrite_links && class != Class::PassThrough,
            group,
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    /// The plan for a request's own path, once its method is checked.
    fn plain_request(&self, request: &Request) -> Result<Plan> {
        self.plain(request, path::normalise(&request.path)?)
    }

    /// The plan of a release's JSON, kept below [`github::JSON_PREFIX`]: mutable for
    /// `github_api_ttl`, revalidated with its `ETag`, asked of the API always the same way (its
    /// answers vary by `Accept`). The query is neither kept nor sent.
    fn release_json(&self, api: &Upstream, normal: &str) -> Result<Plan> {
        let (owner, repo, tag) = github::json(normal).ok_or(Error::NotFound)?;
        let mut headers = Headers::new();
        headers.append("accept", "application/vnd.github+json");
        headers.append("x-github-api-version", GITHUB_API_VERSION);
        let ttl = self
            .config
            .github_api_ttl
            .map_or(config::DEFAULT_GITHUB_API_TTL, |ttl| ttl.0);
        Ok(Plan {
            key: CacheKey::new(normal),
            class: Class::Mutable { ttl },
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url: format!("{}/repos/{owner}/{repo}/releases/tags/{tag}", api.as_str()),
                headers,
            }],
            expected_digest: None,
            rewrite: false,
            group: Some(format!("{owner}/{repo}")),
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }
}

/// The REST API version release JSON is asked in; its asset objects carry `digest`.
const GITHUB_API_VERSION: &str = "2022-11-28";

impl cachedaddy_api::Protocol for Http {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(&self.config, base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "an http cache serves GET and HEAD only".to_owned(),
            ));
        }
        let normal = path::normalise(&request.path)?;
        let Some(api) = self.github_api() else {
            return self.plain(request, normal);
        };
        if normal.starts_with(github::JSON_PREFIX) {
            return self.release_json(api, &normal);
        }
        let mut plan = self.plain(request, normal.clone())?;
        // A tagged asset is planned from its release's JSON, which names its digest.
        if plan.class == Class::Immutable && github::asset(&normal).is_some() {
            plan.class = Class::Dependent;
            plan.upstreams.clear();
        }
        Ok(plan)
    }

    fn dependency(&self, request: &Request) -> Result<String> {
        let normal = path::normalise(&request.path)?;
        github::asset(&normal)
            .map(|asset| asset.json_path())
            .ok_or(Error::NotFound)
    }

    /// The asset's plan with the digest its release's JSON names, if it names one: a stored copy
    /// of another digest is fetched again. A JSON that lists no such asset, gives it no digest
    /// or cannot be read leaves it unverified, as without the JSON.
    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        let normal = path::normalise(&request.path)?;
        let mut plan = self.plain(request, normal.clone())?;
        if let Some(asset) = github::asset(&normal) {
            plan.expected_digest = github::digest(&dependency.body, &asset.name);
        }
        Ok(plan)
    }

    /// The asset unverified, as without the JSON, when the release's JSON is out of reach (the
    /// API refused, rate limited, or failed with nothing cached): its download host is another
    /// service.
    fn unresolved(&self, request: &Request) -> Option<Plan> {
        self.plain_request(request).ok()
    }

    /// With `github_api`, the cache's `fetch.headers` are the API's token: never sent to the
    /// download host.
    fn upstream_credentials(&self, upstream: &UpstreamRequest) -> bool {
        self.github_api().is_none() || self.on_github_api(&upstream.url)
    }

    /// A release JSON the API refuses (a rate limit, or a token without access) is remembered
    /// for the negative TTL, so a hot asset does not ask the API on every request while it lasts;
    /// its assets are served unverified meanwhile ([`Self::unresolved`]).
    /// GitHub's REST API allows 60 requests an hour from an address without a token
    /// (<https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>). The
    /// core drops this budget when the cache's `fetch.headers` (its token) go to the API.
    fn upstream_budget(&self, upstream: &UpstreamRequest) -> Option<Budget> {
        Budget::path_on(&upstream.url, GITHUB_API)
            .map(|_| Budget::per("github-api", 60, Duration::from_hours(1)))
    }

    fn upstream_refused(&self, plan: &Plan, status: u16) -> Option<Refusal> {
        plan.upstreams
            .first()
            .is_some_and(|upstream| self.on_github_api(&upstream.url))
            .then(|| Refusal {
                status: 403,
                message: format!(
                    "the GitHub API answered {status}: rate limited, or the cache's token has no \
                     access"
                ),
            })
    }

    /// The preset's: where its well-known upstream sends its answers.
    fn redirect_hosts(&self, _upstream: &UpstreamRequest) -> &[String] {
        &self.redirect_hosts
    }

    fn stored_fields(&self) -> &'static [&'static str] {
        if self.config.rewrite_links {
            &["link"]
        } else {
            &[]
        }
    }

    /// The body as it came; the `Link` field's URLs on an upstream point at the cache.
    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let bases: Vec<&str> = self.config.upstream.iter().map(Upstream::as_str).collect();
        let mut headers = Headers::new();
        for (name, value) in document.headers.iter() {
            if name.eq_ignore_ascii_case("link") {
                headers.append(name, github::links(value, &bases, &request.base_url));
            } else {
                headers.append(name, value);
            }
        }
        Ok(Document {
            headers,
            body: document.body,
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// A mutable JSON or text document, by its file name's extension ([`TEXT`]): version lists
    /// (mise's `data/<tool>.toml`, `index.v1.json`), conda's `repodata.json`. Never an immutable
    /// object, a name without an extension (a release's `latest/download/<binary>`) or an
    /// archive, even mutable (mise's `<python index>.gz`).
    fn compressible(&self, plan: &Plan) -> bool {
        if !matches!(plan.class, Class::Mutable { .. }) {
            return false;
        }
        let path = plan.key.as_str();
        let path = path.split_once('?').map_or(path, |(path, _)| path);
        let name = path.rsplit('/').next().unwrap_or_default();
        name.rsplit_once('.').is_some_and(|(stem, extension)| {
            !stem.is_empty() && TEXT.iter().any(|text| extension.eq_ignore_ascii_case(text))
        })
    }

    /// Any stored object but a text document served coded: a generic cache's large files (an
    /// ISO, a release archive) are often mutable by path, and the parts are kept consistent by
    /// the upstream's validator, a changed object failing the fetch.
    fn fetch_in_parts(&self, plan: &Plan) -> bool {
        matches!(plan.class, Class::Immutable | Class::Mutable { .. }) && !self.compressible(plan)
    }
}

/// The extensions of the text documents a mutable path is served coded for.
const TEXT: [&str; 11] = [
    "json", "txt", "toml", "yaml", "yml", "xml", "html", "htm", "csv", "md", "tsv",
];

#[cfg(test)]
mod tests;
