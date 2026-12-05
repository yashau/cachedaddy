//! The Helm chart repository protocol of cachedaddy (`type = "helm"`): a read-only pull-through
//! cache of one HTTP chart repository (Helm's "chart repository" guide: an `index.yaml` and the
//! packaged charts it links). Run one cache per repository. A client adds it with
//! `helm repo add <name> <cache>`.
//!
//! The cache's own layout, below its prefix:
//!
//! | Path | What | Class |
//! |---|---|---|
//! | `/index.yaml` | the repository's index | mutable, `index_ttl` (10 minutes), rewritten |
//! | `/charts/<chart>/<sha256 or ->/<scheme>/<authority><path>[?<query>]` | a chart the index links | immutable, verified against the index's `digest` |
//! | the same with `.prov` after the path | its provenance file | immutable |
//!
//! Everything else is 404. Each chart version's `urls` in the index are rewritten to the cache's
//! links: a relative URL is resolved against the repository first, as Helm resolves it. The
//! chart's origin and digest are in its link, so a chart is fetched and verified with no lookup:
//! the protocol does no I/O. Only the repository's own host and `chart_hosts` are fetched from;
//! a chart linked anywhere else is left pointing there. The filename stays the link's last
//! segment, which `helm pull` saves the chart as, and `helm pull --verify` asks for the
//! provenance file at the chart's URL with `.prov` appended.

mod config;
mod describe;
mod index;
mod url;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Class, Document, Error, Headers, Method, Plan, Request, Result,
    UpstreamRequest,
};

pub use config::HelmConfig;

use crate::url::{Url, authority_ok, path_ok, visible};

/// The factory, registered as `type = "helm"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = HelmConfig;
    const TYPE: &'static str = "helm";

    fn build(&self, config: HelmConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Helm::new(config)) as Arc<Self::Plugin>) })
    }
}

/// The hosts a well-known chart host redirects downloads to, by its host: GitHub's release
/// assets (`github.com/<owner>/<repo>/releases/download/...`) answer with a redirect to signed
/// URLs on `release-assets.githubusercontent.com` (seen on 2026-11-30 for ingress-nginx's and
/// prometheus-community's charts).
pub const REDIRECT_HOSTS: [(&str, &[&str]); 1] =
    [("github.com", &["release-assets.githubusercontent.com"])];

/// The index's path.
const INDEX: &str = "/index.yaml";

/// The first segment of every chart link.
const CHARTS: &str = "/charts/";

/// What stands for a chart version with no usable `digest`.
const NO_DIGEST: &str = "-";

/// The provenance file's suffix.
const PROV: &str = ".prov";

/// One `helm` cache.
#[derive(Debug)]
pub struct Helm {
    config: HelmConfig,
    /// The repository's URL, parsed.
    repository: Url,
    /// [`REDIRECT_HOSTS`], as the core takes them.
    redirect_hosts: Vec<(String, Vec<String>)>,
}

/// A request for a chart or its provenance file, read back from its link.
#[derive(Debug, PartialEq, Eq)]
struct ChartRequest {
    chart: String,
    digest: Option<String>,
    url: Url,
    provenance: bool,
}

/// Whether `name` may stand as a chart's segment of a link: Helm's chart names are lowercase
/// letters, digits and `-`; `_` and `.` are let through, and capitals, as older charts have them.
fn chart_ok(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// Whether `digest` is a SHA-256 as Helm writes it: 64 hex digits.
fn digest_ok(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Helm {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: HelmConfig) -> Self {
        let repository = config.repository();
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
            repository,
            redirect_hosts,
        }
    }

    /// Whether the cache fetches charts from `host` (lowercase, no port).
    fn host_allowed(&self, host: &str) -> bool {
        host == self.repository.host()
            || self.config.chart_hosts.iter().any(|pattern| {
                pattern
                    .strip_prefix("*.")
                    .map_or(pattern == host, |suffix| {
                        host.strip_suffix(suffix)
                            .is_some_and(|label| label.ends_with('.') && label.len() > 1)
                    })
            })
    }

    /// The cache's link for a chart of `chart` at `url` with `digest`, if the cache serves it.
    fn link(&self, base: &str, chart: &str, digest: Option<&str>, url: &str) -> Option<String> {
        let url = self.repository.resolve(url)?;
        if !chart_ok(chart) || !self.host_allowed(&url.host()) {
            return None;
        }
        let digest = digest
            .filter(|digest| digest_ok(digest))
            .map_or_else(|| NO_DIGEST.to_owned(), str::to_ascii_lowercase);
        let mut link = format!(
            "{base}{CHARTS}{chart}/{digest}/{}/{}{}",
            url.scheme, url.authority, url.path
        );
        if let Some(query) = &url.query {
            link.push('?');
            link.push_str(query);
        }
        Some(link)
    }

    /// Reads a chart link back; `None` for one the cache would not serve.
    fn chart(&self, rest: &str, query: Option<&str>) -> Option<ChartRequest> {
        let mut parts = rest.splitn(4, '/');
        let (chart, digest, scheme, rest) =
            (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        let end = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        let path = if path.is_empty() { "/" } else { path };
        let valid = chart_ok(chart)
            && (digest == NO_DIGEST || digest_ok(digest) && digest == digest.to_ascii_lowercase())
            && matches!(scheme, "http" | "https")
            && authority_ok(authority)
            && path_ok(path)
            && query.is_none_or(visible);
        if !valid {
            return None;
        }
        let url = Url {
            scheme: scheme.to_owned(),
            authority: authority.to_owned(),
            path: path.to_owned(),
            query: query.map(str::to_owned),
        };
        if !self.host_allowed(&url.host()) {
            return None;
        }
        Some(ChartRequest {
            chart: chart.to_owned(),
            digest: (digest != NO_DIGEST).then(|| digest.to_owned()),
            provenance: path.ends_with(PROV) && query.is_none(),
            url,
        })
    }
}

impl cachedaddy_api::Protocol for Helm {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "this Helm repository cache is read-only".to_owned(),
            ));
        }
        if request.path == INDEX {
            return Ok(Plan {
                key: CacheKey::new(INDEX),
                class: Class::Mutable {
                    ttl: self.config.index_ttl.0,
                },
                upstreams: vec![UpstreamRequest {
                    method: Method::Get,
                    url: format!("{}{INDEX}", self.config.upstream),
                    headers: Headers::new(),
                }],
                expected_digest: None,
                rewrite: true,
                group: None,
                fresh_after: Vec::new(),
                stats_type: None,
            });
        }
        let Some(rest) = request.path.strip_prefix(CHARTS) else {
            return Err(Error::NotFound);
        };
        let chart = self
            .chart(rest, request.query.as_deref())
            .ok_or(Error::NotFound)?;
        let mut key = request.path.clone();
        if let Some(query) = &request.query {
            key.push('?');
            key.push_str(query);
        }
        let expected_digest = match (&chart.digest, chart.provenance) {
            (Some(digest), false) => Some(digest.parse()?),
            _ => None,
        };
        // A provenance file is the chart's, whatever digest its link carries.
        if chart.provenance {
            key = format!(
                "{CHARTS}{}/{NO_DIGEST}/prov/{}",
                chart.chart,
                chart.url.as_string()
            );
        }
        Ok(Plan {
            key: CacheKey::new(key),
            class: Class::Immutable,
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url: chart.url.as_string(),
                headers: Headers::new(),
            }],
            expected_digest,
            rewrite: false,
            group: Some(chart.chart),
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        if request.path != INDEX {
            return Err(Error::Invalid("only index.yaml is rewritten".to_owned()));
        }
        let text = std::str::from_utf8(&document.body)
            .map_err(|_| Error::Invalid("the repository's index.yaml is not UTF-8".to_owned()))?;
        let versions = index::versions(text)
            .map_err(|why| Error::Invalid(format!("the repository's index.yaml is {why}")))?;
        let base = request.base_url.as_str();
        let body = index::rewrite(text, &versions, |version, link| {
            self.link(base, &version.chart, version.digest.as_deref(), &link.url)
        });
        let mut headers = Headers::new();
        headers.append(
            "content-type",
            document
                .headers
                .get("content-type")
                .unwrap_or("application/yaml"),
        );
        Ok(Document {
            headers,
            body: body.into(),
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// The upstream credentials (`fetch.headers`) are the repository's: they go to its own
    /// origin only, never to another host its index links a chart on.
    fn upstream_credentials(&self, upstream: &UpstreamRequest) -> bool {
        upstream
            .url
            .strip_prefix(&format!(
                "{}://{}",
                self.repository.scheme, self.repository.authority
            ))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']))
    }

    fn redirect_hosts(&self, upstream: &UpstreamRequest) -> &[String] {
        let host = Url::parse(&upstream.url).map(|url| url.host());
        self.redirect_hosts
            .iter()
            .find(|(from, _)| host.as_deref() == Some(from.as_str()))
            .map_or(&[], |(_, to)| to.as_slice())
    }

    /// The index is YAML text; a chart is a gzip archive already.
    fn compressible(&self, plan: &Plan) -> bool {
        plan.key.as_str() == INDEX
    }
}

#[cfg(test)]
mod tests;
