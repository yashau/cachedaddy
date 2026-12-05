//! The `PyPI` protocol of cachedaddy (`type = "pypi"`, R4): a pull-through cache of one Python
//! package index that speaks the simple repository API (PEP 503 HTML, PEP 691 JSON), pypi.org by
//! default, or any other (the `PyTorch` and NVIDIA indexes, devpi, a private one). Run one cache
//! per index.
//!
//! The cache's own layout, below its prefix:
//!
//! | Path | What | Class |
//! |---|---|---|
//! | `/simple/` | the project list | mutable, `project_list_ttl` (1 day), rewritten; or 404 |
//! | `/simple/<project>/` | a project page, HTML or JSON by negotiation | mutable, `ttl` (10 minutes), rewritten |
//! | `/files/<scheme>/<host>/<sha256>/<metadata sha256>/<path>` | a file a page links | immutable, verified |
//! | the same with `.metadata` appended | its core metadata (PEP 658, 714) | immutable, verified |
//! | `/simple/<project>/<filename>`, `/simple/<filename>` | with `legacy_files`, a file in an old proxy's layout | planned from the project page; see [`legacy`] |
//!
//! `/simple` is the default of `index_paths`: each path listed there serves the same pages, and a
//! project page is one entry whichever path asked for it.
//!
//! Everything else is 404. A client's index URL is `<cache>/simple`. Project names are
//! normalised (PEP 503), so `/simple/Foo_Bar` and `/simple/foo-bar/` are one object, fetched as
//! `<upstream>/foo-bar/`. Each page's links are rewritten to `/files/...` URLs naming the cache
//! as the client reached it; see [`files`] for their shape.

mod accept;
mod aged;
mod config;
mod describe;
mod files;
mod html;
mod json;
mod legacy;
mod name;
mod url;
mod version;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Artefact, BoxFuture, CacheKey, Class, Digest, Document, Error, Headers, Listing, Method,
    Plan, Releases, Request, Result, Source, Sourced, UpstreamRequest,
};

use crate::aged::is_json;

pub use config::{LegacyFiles, ProjectList, PypiConfig};

use crate::url::Url;

/// The factory, registered as `type = "pypi"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = PypiConfig;
    const TYPE: &'static str = "pypi";

    fn build(&self, config: PypiConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Pypi::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `pypi` cache.
#[derive(Debug)]
pub struct Pypi {
    config: PypiConfig,
    /// The index root, `<upstream>/`.
    index: Url,
}

/// A request for a page of the index.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Page {
    /// `<index path>/`, with the index path it was asked under: its links name it.
    List(String),
    /// `<index path>/<normalised name>/`, under any of the index paths.
    Project(String),
}

/// What a path below one of the index paths names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// A page of the index.
    Page(Page),
    /// A file in an old proxy's layout (`legacy_files`).
    Legacy(legacy::Legacy),
}

impl Pypi {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: PypiConfig) -> Self {
        let index = config.index();
        Self { config, index }
    }

    /// What a path names below one of `index_paths`, if it is below one: a file in a shape of
    /// `legacy_files`, else a page: `<path>`, `<path>/`, `<path>/<name>` or `<path>/<name>/`, the
    /// name valid.
    fn target(&self, path: &str) -> Result<Option<Target>> {
        let Some((index_path, rest)) = self.config.index_paths.iter().find_map(|index_path| {
            let rest = path.strip_prefix(index_path.as_str())?;
            (rest.is_empty() || rest.starts_with('/')).then_some((index_path, rest))
        }) else {
            return Ok(None);
        };
        if let Some(legacy) = legacy::parse(&self.config.legacy_files, index_path, rest)? {
            return Ok(Some(Target::Legacy(legacy)));
        }
        let name = match rest {
            "" | "/" => return Ok(Some(Target::Page(Page::List(index_path.clone())))),
            rest => &rest[1..],
        };
        let name = name.strip_suffix('/').unwrap_or(name);
        name::normalise(name)
            .map(|name| Some(Target::Page(Page::Project(name))))
            .ok_or(Error::NotFound)
    }

    /// The page a path names, if it names one.
    fn page(&self, path: &str) -> Result<Option<Page>> {
        Ok(match self.target(path)? {
            Some(Target::Page(page)) => Some(page),
            _ => None,
        })
    }

    /// The path a page is read through when the cache asks itself for it: the first index path.
    fn first_index_path(&self) -> &str {
        self.config
            .index_paths
            .first()
            .map_or(config::DEFAULT_INDEX_PATH, String::as_str)
    }

    /// The upstream URL of a page.
    fn page_url(&self, page: &Page) -> Url {
        match page {
            Page::List(_) => self.index.clone(),
            Page::Project(name) => Url {
                path: format!("{}{name}/", self.index.path),
                ..self.index.clone()
            },
        }
    }

    /// Whether files may be fetched from an origin: the index's own, or a configured file host
    /// over HTTPS.
    fn allowed(&self, scheme: &str, authority: &str) -> bool {
        (scheme == self.index.scheme && authority == self.index.authority)
            || (scheme == "https" && self.config.file_hosts.iter().any(|host| host == authority))
    }

    /// A page's plan. A project page's key is `/simple/<name>/#<format>` whichever index path
    /// asked for it (its links name only `/files/`), so every path shares one entry and one
    /// fetch. The project list's links name the path, so it is one entry per path:
    /// `/simple/#<format>`, with `#path=<index path>` after it for any path but `/simple`.
    fn page_plan(&self, request: &Request, page: &Page) -> Result<Plan> {
        let format = accept::choose(request.headers.get("accept"), request.query.as_deref());
        let (key, ttl, group) = match page {
            Page::List(index_path) => {
                if self.config.project_list == ProjectList::Refuse {
                    return Err(Error::NotFound);
                }
                let mut key = format!("/simple/#{}", format.key());
                if index_path != config::DEFAULT_INDEX_PATH {
                    key.push_str("#path=");
                    key.push_str(index_path);
                }
                (key, self.config.project_list_ttl.0, None)
            }
            Page::Project(name) => (
                format!("/simple/{name}/#{}", format.key()),
                self.config.ttl.0,
                Some(name.clone()),
            ),
        };
        let mut headers = Headers::new();
        headers.append("accept", format.upstream_accept());
        Ok(Plan {
            key: CacheKey::new(key),
            class: Class::Mutable { ttl },
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url: self.page_url(page).as_string(),
                headers,
            }],
            expected_digest: None,
            rewrite: true,
            group,
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    /// The plan for a file at its `/files/` URL.
    fn file_plan(&self, path: &str, query: Option<&str>) -> Result<Plan> {
        let file = files::parse(path, query, |scheme, authority| {
            self.allowed(scheme, authority)
        })?;
        Ok(Plan {
            key: CacheKey::new(file.key),
            class: Class::Immutable,
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url: file.url.as_string(),
                headers: Headers::new(),
            }],
            expected_digest: file.expected,
            rewrite: false,
            group: files::project_of(&file.filename),
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    /// The link a page's reference becomes: a file URL in the cache for a project page (verified
    /// against `file`, the JSON page's `hashes`, else the link's `#sha256=`), a page
    /// URL in the cache for the project list. A link to an origin the cache does not fetch from
    /// (or one it cannot read) is made absolute against the upstream page, so it still names what
    /// upstream meant, not a path in the cache.
    fn link(
        &self,
        base: &str,
        page: &Page,
        page_url: &Url,
        reference: &str,
        file: Option<Digest>,
        metadata: Option<Digest>,
    ) -> Option<String> {
        let (url, fragment) = page_url.resolve(reference)?;
        // `None` (the link kept as written) when it is absolute already.
        let absolute = || {
            let mut text = url.as_string();
            if let Some(fragment) = fragment {
                text.push('#');
                text.push_str(fragment);
            }
            (text != reference).then_some(text)
        };
        match page {
            Page::List(index_path) => {
                let below = url
                    .path
                    .strip_prefix(&self.index.path)
                    .filter(|_| url.origin() == self.index.origin());
                match below {
                    Some(rest) => {
                        let mut text = format!("{base}{index_path}/{rest}");
                        if let Some(query) = &url.query {
                            text.push('?');
                            text.push_str(query);
                        }
                        Some(text)
                    }
                    None => absolute(),
                }
            }
            Page::Project(_) => {
                if self.allowed(&url.scheme, &url.authority)
                    && let Some(link) = files::link(
                        base,
                        &url,
                        file.or_else(|| files::fragment_digest(fragment)),
                        metadata,
                        fragment,
                    )
                {
                    Some(link)
                } else {
                    absolute()
                }
            }
        }
    }
}

/// A project's JSON page, which dates its files (PEP 700's `upload-time`), asked for under
/// `index_path`.
fn json_page(index_path: &str, project: &str) -> Source {
    let mut headers = Headers::new();
    headers.append("accept", aged::JSON_ACCEPT);
    Source {
        path: format!("{index_path}/{project}/"),
        headers,
    }
}

/// A name or pattern from configuration in PEP 503's normal form: lowercase, each run of `-`,
/// `_` and `.` one `-`; a pattern's `*` kept.
fn normal_pattern(name: &str) -> String {
    let mut normal = String::with_capacity(name.len());
    let mut separator = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            separator = true;
        } else {
            if separator {
                normal.push('-');
                separator = false;
            }
            normal.push(c.to_ascii_lowercase());
        }
    }
    if separator {
        normal.push('-');
    }
    normal
}

impl cachedaddy_api::Protocol for Pypi {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "a pypi cache serves GET and HEAD only: uploads go to the index itself".to_owned(),
            ));
        }
        match self.target(&request.path)? {
            Some(Target::Page(page)) => return self.page_plan(request, &page),
            // Planned from its project's page.
            Some(Target::Legacy(legacy)) => {
                return Ok(Plan {
                    key: CacheKey::new(request.path.as_str()),
                    class: Class::Dependent,
                    upstreams: Vec::new(),
                    expected_digest: None,
                    rewrite: false,
                    group: Some(legacy.project),
                    fresh_after: Vec::new(),
                    stats_type: None,
                });
            }
            None => {}
        }
        if request.path.starts_with(files::PREFIX) {
            return self.file_plan(&request.path, request.query.as_deref());
        }
        Err(Error::NotFound)
    }

    /// A file in an old proxy's layout depends on its project's page, below the index path it
    /// was asked under (the same entry under every path).
    fn dependency(&self, request: &Request) -> Result<String> {
        match self.target(&request.path)? {
            Some(Target::Legacy(legacy)) => Ok(legacy.page_path()),
            _ => Err(Error::NotFound),
        }
    }

    /// The plan of the `/files/` URL the page, as served to this client, links under that
    /// filename: the same entry and digest as a request for that URL. A filename the page does
    /// not link, or links on a host the cache does not fetch from (the link is then upstream's,
    /// not the cache's), is 404.
    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        let Some(Target::Legacy(legacy)) = self.target(&request.path)? else {
            return Err(Error::NotFound);
        };
        let (filename, suffix) = legacy.file();
        let href = legacy::find(&dependency, &filename)?.ok_or(Error::NotFound)?;
        let target = href.split('#').next().unwrap_or_default();
        let target = target
            .strip_prefix(request.base_url.as_str())
            .filter(|target| target.starts_with(files::PREFIX))
            .ok_or(Error::NotFound)?;
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (target, None),
        };
        self.file_plan(&format!("{path}{suffix}"), query)
    }

    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let page = self.page(&request.path)?.ok_or(Error::NotFound)?;
        let page_url = self.page_url(&page);
        let base = request.base_url.as_str();
        let body = if is_json(&document) {
            match page {
                // The JSON project list holds names, no URLs.
                Page::List(_) => document.body.to_vec(),
                Page::Project(_) => json::rewrite(&document.body, |file| {
                    self.link(
                        base,
                        &page,
                        &page_url,
                        &file.url,
                        file.sha256,
                        file.metadata,
                    )
                })?,
            }
        } else {
            // Relative links resolve against the page's first `<base href>`, itself resolved
            // against the page, as pip, uv and Poetry read them.
            let page_url = html::base(&document.body)
                .and_then(|href| page_url.resolve(&href).map(|(base, _)| base))
                .unwrap_or(page_url);
            html::rewrite(&document.body, |anchor| {
                let href = anchor.get("href")?;
                // PEP 714's name first, then PEP 658's, as clients read them.
                let metadata = anchor
                    .get("data-core-metadata")
                    .or_else(|| anchor.get("data-dist-info-metadata"))
                    .and_then(|value| files::fragment_digest(Some(value)));
                self.link(base, &page, &page_url, href, None, metadata)
            })
        };
        let mut headers = document.headers;
        // One URL, two serialisations: a shared cache in front must keep them apart.
        headers.append("vary", "Accept");
        Ok(Document {
            headers,
            body: body.into(),
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// The pages: project pages and the project list, HTML or JSON, each rewritten. Never a
    /// file or its `.metadata`, which the client checks against the page's digest (proxpi's
    /// coded `.tar.gz` made uv and Poetry unpack an sdist into a hash mismatch).
    fn compressible(&self, plan: &Plan) -> bool {
        plan.rewrite
    }

    /// A page keeps pypi.org's `X-PyPI-Last-Serial`: the serial of the index's last change to
    /// the project (or to any project, on the project list).
    fn kept_headers(&self, plan: &Plan) -> &'static [&'static str] {
        if plan.rewrite { &[LAST_SERIAL] } else { &[] }
    }

    /// A page whose serial is below the cached page's is older: a CDN node behind the one asked
    /// before (devpi refuses it the same way). Only when both carry one: an index that sends none
    /// (most besides pypi.org) is never refused, and neither is an answer without it.
    fn older(&self, plan: &Plan, stored: &Headers, fetched: &Headers) -> bool {
        let serial = |headers: &Headers| headers.get(LAST_SERIAL)?.trim().parse::<u64>().ok();
        plan.rewrite
            && serial(fetched)
                .zip(serial(stored))
                .is_some_and(|(fetched, stored)| fetched < stored)
    }

    /// A project page is a listing of files, each judged by its upload time; a file (with its
    /// `.metadata` and `.asc`) is an artefact of its project, dated by the project's JSON page.
    fn aged(&self, request: &Request, plan: &Plan) -> Option<Aged> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return None;
        }
        match self.target(&request.path) {
            Ok(Some(Target::Page(page))) => {
                return match page {
                    Page::Project(name) if plan.rewrite => Some(Aged::Listing(Listing {
                        package: name,
                        source: None,
                        view: String::new(),
                    })),
                    _ => None,
                };
            }
            // Judged as its `/files/` URL is, by its project's page.
            Ok(Some(Target::Legacy(legacy))) => {
                let (filename, _) = legacy.file();
                return Some(Aged::Artefact(Artefact {
                    listing: json_page(self.first_index_path(), &legacy.project),
                    package: legacy.project,
                    version: filename,
                    released: None,
                }));
            }
            _ => {}
        }
        let file = files::parse(&request.path, request.query.as_deref(), |_, _| true).ok()?;
        let filename = aged::percent_decode(&file.filename);
        let filename = filename
            .strip_suffix(".metadata")
            .or_else(|| filename.strip_suffix(".asc"))
            .unwrap_or(&filename)
            .to_owned();
        let project = files::project_of(&filename)?;
        Some(Aged::Artefact(Artefact {
            listing: json_page(self.first_index_path(), &project),
            package: project,
            version: filename,
            released: None,
        }))
    }

    /// A JSON page's `upload-time`s; an HTML page's from its project's JSON page, asked for first.
    fn release_times(
        &self,
        request: &Request,
        document: &Document,
        sources: &[Sourced],
        _cutoff: SystemTime,
    ) -> Result<Releases> {
        if is_json(document) {
            return Ok(Releases {
                versions: aged::upload_times(document)?,
                more: Vec::new(),
            });
        }
        let Some(Page::Project(name)) = self.page(&request.path)? else {
            return Err(Error::Invalid("not a project page".to_owned()));
        };
        match sources.first() {
            None => Ok(Releases {
                versions: Vec::new(),
                more: vec![json_page(self.first_index_path(), &name)],
            }),
            Some(Sourced {
                document: Some(page),
                ..
            }) => Ok(Releases {
                versions: aged::upload_times(page)?,
                more: Vec::new(),
            }),
            Some(Sourced { document: None, .. }) => Err(Error::Invalid(
                "the index has no JSON page for the project".to_owned(),
            )),
        }
    }

    /// The page without the held files: their file objects (JSON) or anchors (HTML).
    fn withhold(
        &self,
        _request: &Request,
        document: Document,
        _sources: &[Sourced],
        held: &[String],
    ) -> Result<Document> {
        if held.is_empty() {
            return Ok(document);
        }
        let body = if is_json(&document) {
            aged::withhold_json(&document.body, held)?
        } else {
            html::remove_anchors(&document.body, |href| {
                let filename = aged::link_filename(href);
                held.contains(&filename)
            })
        };
        Ok(Document {
            headers: document.headers,
            body: body.into(),
        })
    }

    /// Names in PEP 503's normal form, as pages and files name projects.
    fn package_name(&self, name: &str) -> String {
        normal_pattern(name)
    }

    /// PEP 440's normal form, read out of a file's name where the listing names files.
    fn version_name(&self, version: &str) -> String {
        version::normal(version)
    }
}

/// pypi.org's serial of a page's last change.
const LAST_SERIAL: &str = "x-pypi-last-serial";

#[cfg(test)]
mod tests;
