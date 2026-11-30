//! The generic HTTP pull-through protocol of cachedaddy (`type = "http"`, R13): any upstream,
//! an allowlist of path patterns (404 outside it), a class per pattern, and named presets for
//! well-known upstreams (codeload, mise's version lists, GitHub release downloads).
//!
//! It maps a request to a [`Plan`]: the key is the request's normal path (plus its query, if the
//! cache keys queries), the upstreams are each base URL with that path appended, the class comes
//! from the first matching rule, and the stats group is the path's leading segments. The core
//! does the rest: redirects, ranges, revalidation, stale on failure, coalescing.

mod config;
mod path;
mod pattern;
mod preset;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Class, Error, Headers, Method, Plan, Request, Result, UpstreamRequest,
};

pub use config::{ClassName, HttpConfig, QueryMode, Rule, Upstream};
pub use pattern::Pattern;
pub use preset::Preset;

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
}

impl Http {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: HttpConfig) -> Self {
        Self { config }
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
        let segments: Vec<&str> = path::segments(normal)
            .into_iter()
            .filter(|segment| !segment.is_empty())
            .take(self.config.group)
            .collect();
        (!segments.is_empty()).then(|| segments.join("/"))
    }
}

impl cachedaddy_api::Protocol for Http {
    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "an http cache serves GET and HEAD only".to_owned(),
            ));
        }
        let normal = path::normalise(&request.path)?;
        let allowed = self.config.paths.iter().any(|p| p.matches(&normal))
            && !self.config.deny_paths.iter().any(|p| p.matches(&normal));
        if !allowed {
            return Err(Error::NotFound);
        }
        let query = request.query.as_deref().filter(|query| !query.is_empty());
        let target = match (self.config.query, query) {
            (QueryMode::Refuse, Some(_)) => {
                return Err(Error::Invalid(
                    "this cache takes no query string".to_owned(),
                ));
            }
            (QueryMode::Key, Some(query)) => format!("{normal}?{query}"),
            _ => normal.clone(),
        };
        let class = self.class(&normal);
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
            .map(|base| UpstreamRequest {
                method,
                url: format!("{}{target}", base.as_str()),
                headers: Headers::new(),
            })
            .collect();
        Ok(Plan {
            key: CacheKey::new(target),
            class,
            upstreams,
            expected_digest: None,
            rewrite: false,
            group: self.group(&normal),
            fresh_after: Vec::new(),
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
