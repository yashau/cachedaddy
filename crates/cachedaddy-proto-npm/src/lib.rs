//! The npm registry protocol of cachedaddy (`type = "npm"`, R3): a read-only pull-through cache
//! of an npm registry (registry.npmjs.org by default, or any registry speaking its API).
//!
//! - **Packuments** (`/<name>`, `/@scope%2fname`) are mutable, fresh for `metadata_ttl` (30
//!   minutes) and then revalidated with upstream's `ETag`. The abbreviated form (`Accept:
//!   application/vnd.npm.install-v1+json`, what pnpm, Yarn and bun ask for) and the full form
//!   (what npm 11 asks for as it resolves) are two entries. Each is rewritten so every `dist.tarball` on the upstream names the cache, through
//!   the alias the client used.
//! - **Version documents** (`/<name>/<version or tag>`) likewise, their one `dist.tarball`
//!   rewritten.
//! - **Tarballs** (`/<name>/-/<file>`) are immutable: npm never lets a name and version be
//!   published twice.
//! - **dist-tags** (`/-/package/<name>/dist-tags`), the registry's signing keys
//!   (`/-/npm/v1/keys`) and a version's attestations (`/-/npm/v1/attestations/<name>@<version>`,
//!   the scope's `/` plain or encoded) are mutable like packuments, not rewritten.
//! - **Online endpoints** (audit, search, ping) are forwarded uncached, or refused with
//!   `online = "refuse"`.
//! - **Everything else** is refused: writes (publish, login, dist-tag changes, deprecate) with
//!   405 and a JSON `error`, which npm prints; other `/-/` endpoints (whoami, tokens, orgs,
//!   teams, hooks) with 404; without asking upstream (R43).

mod aged;
mod config;
mod describe;
mod integrity;
mod json;
mod path;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Artefact, BoxFuture, Bytes, CacheKey, Checksum, ChecksumDocument, Class, Document, Error,
    Headers, Listing, Method, Plan, Releases, Request, Result, Source, Sourced, UpstreamRequest,
};

pub use config::{NpmConfig, Online, Upstream};

use json::Step;
use path::Target;

/// The media type of the abbreviated ("corgi") packument.
pub const ABBREVIATED: &str = "application/vnd.npm.install-v1+json";

/// What is asked of upstream for an abbreviated packument: npm's own `Accept` (pacote's
/// `corgiDoc`), so a registry without the abbreviated form answers with the full one.
const ABBREVIATED_ACCEPT: &str =
    "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*";

/// Where tarball URLs are in a packument, and in a version document.
const PACKUMENT_TARBALLS: [Step; 4] = [
    Step::Key("versions"),
    Step::Any,
    Step::Key("dist"),
    Step::Key("tarball"),
];
const VERSION_TARBALL: [Step; 2] = [Step::Key("dist"), Step::Key("tarball")];

/// The audit endpoints: npm's bulk advisories (npm 7 and later) and the older quick audit.
const AUDIT: [&str; 3] = [
    "/-/npm/v1/security/advisories/bulk",
    "/-/npm/v1/security/audits/quick",
    "/-/npm/v1/security/audits",
];

/// The factory, registered as `type = "npm"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = NpmConfig;
    const TYPE: &'static str = "npm";

    fn build(&self, config: NpmConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Npm::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `npm` cache.
#[derive(Debug)]
pub struct Npm {
    config: NpmConfig,
}

impl Npm {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: NpmConfig) -> Self {
        Self { config }
    }

    const fn metadata(&self) -> Class {
        Class::Mutable {
            ttl: self.config.metadata_ttl.0,
        }
    }

    fn upstream(&self, method: Method, path: &str, query: Option<&str>) -> UpstreamRequest {
        let url = match query {
            Some(query) => format!("{}{path}?{query}", self.config.upstream.as_str()),
            None => format!("{}{path}", self.config.upstream.as_str()),
        };
        UpstreamRequest {
            method,
            url,
            headers: Headers::new(),
        }
    }

    /// A request under `/-/`: the registry's own endpoints.
    fn special(&self, request: &Request) -> Result<Plan> {
        let path = path::normalised(&request.path);
        let path = path.as_ref();
        let online = self.config.online == Online::PassThrough;
        let read = matches!(request.method, Method::Get | Method::Head);
        if let Some(below) = path.strip_prefix("/-/package") {
            // `npm dist-tag ls`: `/-/package/<escaped name>/dist-tags`; `add` and `rm` write.
            if !read {
                return Err(read_only());
            }
            return match path::package_target(below)? {
                Target::Version(name, tags) if tags == "dist-tags" => {
                    let mut upstream = self.upstream(
                        Method::Get,
                        &format!("/-/package/{}/dist-tags", name.escaped()),
                        None,
                    );
                    upstream.headers.append("accept", "application/json");
                    Ok(plan(
                        format!("/-/package/{}/dist-tags", name.full()),
                        self.metadata(),
                        upstream,
                        false,
                        Some(name.full()),
                    ))
                }
                _ => Err(Error::NotFound),
            };
        }
        if path == "/-/npm/v1/keys" && read {
            let mut upstream = self.upstream(Method::Get, path, None);
            upstream.headers.append("accept", "application/json");
            return Ok(plan(
                path.to_owned(),
                self.metadata(),
                upstream,
                false,
                None,
            ));
        }
        if let Some(spec) = path.strip_prefix("/-/npm/v1/attestations/") {
            // `<name>@<version>`, the scope's `/` encoded as npm sends it or plain as pnpm 12
            // does (both seen on the test VMs), one entry for both. A version's attestations
            // are read on every install by pnpm 12 and by `npm audit signatures`, so they are
            // kept like the signing keys.
            if !read {
                return Err(read_only());
            }
            let (name, version) = path::attestation_target(spec).map_err(|_| Error::NotFound)?;
            let mut upstream = self.upstream(
                Method::Get,
                &format!("/-/npm/v1/attestations/{}@{version}", name.escaped()),
                None,
            );
            upstream.headers.append("accept", "application/json");
            let key = format!("/-/npm/v1/attestations/{}@{version}", name.full());
            return Ok(plan(key, self.metadata(), upstream, false, None));
        }
        let pass = if AUDIT.contains(&path) {
            request.method == Method::Post
        } else if path == "/-/v1/search" || path == "/-/ping" {
            read
        } else {
            false
        };
        if !pass {
            return Err(if read { Error::NotFound } else { read_only() });
        }
        if !online {
            return Err(Error::NotFound);
        }
        let query = request.query.as_deref().filter(|query| !query.is_empty());
        let mut upstream = self.upstream(request.method, path, query);
        for name in ["accept", "content-type", "content-encoding"] {
            if let Some(value) = request.headers.get(name) {
                upstream.headers.append(name, value);
            }
        }
        Ok(plan(
            path.to_owned(),
            Class::PassThrough,
            upstream,
            false,
            None,
        ))
    }

    /// The cache's URL for a tarball URL, if it is a tarball on the upstream: the same path
    /// below `base_url`. Anything else (another host, a query, a path that is not a tarball's)
    /// is left as it is, and the client fetches it from where it points.
    fn tarball_url(&self, base_url: &str, url: &str) -> Option<String> {
        let below = self.config.upstream.below(url)?;
        if below.contains(['?', '#']) {
            return None;
        }
        let below = path::normalised(below);
        let below = below.as_ref();
        matches!(path::package_target(below), Ok(Target::Tarball(..)))
            .then(|| format!("{base_url}{below}"))
    }
}

/// A plan with one upstream and no expected digest (npm publishes none in SHA-256, the docs
/// *npm*).
fn plan(
    key: String,
    class: Class,
    upstream: UpstreamRequest,
    rewrite: bool,
    group: Option<String>,
) -> Plan {
    Plan {
        key: CacheKey::new(key),
        class,
        upstreams: vec![upstream],
        expected_digest: None,
        rewrite,
        group,
        fresh_after: Vec::new(),
        stats_type: None,
    }
}

/// Which packument a request gets. A GET gets the abbreviated one when its `Accept` names
/// `application/vnd.npm.install-v1+json` with a quality above zero, as the registry answers.
///
/// A HEAD has no body to choose by, so it gets the abbreviated one whenever its `Accept` allows
/// it (none, `*/*` or `application/*` count too): pnpm 12 sends `HEAD /<name>` with `Accept:
/// */*` for every package of a frozen install, seen on the test VMs, and answering it from the
/// abbreviated entry the install already filled saves fetching every full packument for a head.
fn wants_abbreviated(method: Method, headers: &Headers) -> bool {
    // The quality of the abbreviated type named outright, and whether a wildcard accepting it
    // has a quality above zero.
    let mut named = None;
    let mut wildcard = false;
    let mut any = false;
    for range in headers
        .iter()
        .filter(|(name, _)| *name == "accept")
        .flat_map(|(_, value)| value.split(','))
    {
        any = true;
        let mut parts = range.split(';');
        let media = parts.next().unwrap_or_default().trim();
        let q = parts
            .filter_map(|param| param.split_once('='))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
            .map_or(1.0, |(_, q)| q.trim().parse::<f32>().unwrap_or(0.0));
        if media.eq_ignore_ascii_case(ABBREVIATED) {
            named = Some(q);
        } else if media == "*/*" || media.eq_ignore_ascii_case("application/*") {
            wildcard |= q > 0.0;
        }
    }
    match named {
        Some(q) => q > 0.0,
        None => method == Method::Head && (wildcard || !any),
    }
}

/// The version a tarball's file name names, `<name>-<version>.tgz`, as the registry names every
/// tarball.
fn tarball_version<'a>(name: &path::Name, file: &'a str) -> Option<&'a str> {
    file.strip_prefix(name.bare())
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|rest| rest.strip_suffix(".tgz"))
}

/// A package's full packument, which alone has release times: the source of everything a
/// minimum release age serves about the package.
fn full_packument(name: &path::Name) -> Source {
    let mut headers = Headers::new();
    headers.append("accept", "application/json");
    Source {
        path: format!("/{}", name.escaped()),
        headers,
    }
}

/// A write: answered 405, worded `{"error": ...}` so npm prints the reason after the status.
fn read_only() -> Error {
    Error::Unsupported(
        "this npm cache is read-only: publish, login and other writes go to the registry itself"
            .to_owned(),
    )
}

impl cachedaddy_api::Protocol for Npm {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    /// A refused write (405) is worded as the registry words its errors, `{"error": ...}`, which
    /// npm prints after the status line (`405 Method Not Allowed - PUT <url> - <error>`); it
    /// prints nothing of a plain-text body. Other errors keep the core's text.
    fn error_document(&self, _path: &str, status: u16, message: &str) -> Option<Document> {
        if status != 405 {
            return None;
        }
        let mut headers = Headers::new();
        headers.append("content-type", "application/json");
        Some(Document {
            headers,
            body: Bytes::from(serde_json::json!({ "error": message }).to_string()),
        })
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        let path = path::normalised(&request.path);
        if path.starts_with("/-/") || path == "/-" {
            return self.special(request);
        }
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(read_only());
        }
        // Package paths take no query: none of npm's clients send one, and it would not change
        // what the registry answers.
        let target = path::package_target(&path)?;
        let metadata = self.metadata();
        Ok(match target {
            Target::Packument(name) => {
                let abbreviated = wants_abbreviated(request.method, &request.headers);
                let mut upstream =
                    self.upstream(Method::Get, &format!("/{}", name.escaped()), None);
                let (key, accept) = if abbreviated {
                    (format!("/{}#install-v1", name.full()), ABBREVIATED_ACCEPT)
                } else {
                    (format!("/{}", name.full()), "application/json")
                };
                upstream.headers.append("accept", accept);
                plan(key, metadata, upstream, true, Some(name.full()))
            }
            Target::Version(name, version) => {
                let mut upstream =
                    self.upstream(Method::Get, &format!("/{}/{version}", name.escaped()), None);
                upstream.headers.append("accept", "application/json");
                plan(
                    format!("/{}/{version}", name.full()),
                    metadata,
                    upstream,
                    true,
                    Some(name.full()),
                )
            }
            Target::Tarball(name, file) => {
                let path = format!("/{}/-/{file}", name.full());
                let upstream = self.upstream(Method::Get, &path, None);
                plan(path, Class::Immutable, upstream, false, Some(name.full()))
            }
        })
    }

    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let (steps, packument): (&[Step], bool) =
            match path::package_target(&path::normalised(&request.path))? {
                Target::Packument(_) => (&PACKUMENT_TARBALLS, true),
                Target::Version(..) => (&VERSION_TARBALL, false),
                Target::Tarball(..) => {
                    return Err(Error::Invalid("a tarball is never rewritten".to_owned()));
                }
            };
        let base = request.base_url.as_str();
        let body = json::rewrite_strings(&document.body, steps, |url| self.tarball_url(base, url))
            .map_err(|error| {
                Error::Invalid(format!("the registry's answer is not JSON: {error}"))
            })?;
        let mut headers = document.headers;
        if packument {
            // One URL, two representations by `Accept`: a client's HTTP cache (npm's
            // make-fetch-happen, a proxy in front) must not hand one out for the other, so `npm
            // view` after `npm install` still sees the full document.
            headers.append("vary", "accept");
        }
        Ok(Document {
            headers,
            body: Bytes::from(body),
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// The JSON documents: packuments, version documents, dist-tags, the signing keys and
    /// attestations, all mutable. Never a tarball, which every client verifies by its
    /// `integrity`.
    fn compressible(&self, plan: &Plan) -> bool {
        matches!(plan.class, Class::Mutable { .. })
    }

    /// A tarball's `integrity` as npm knows it from the packument or the lockfile: pacote sends
    /// it as `pacote-integrity` (an SRI, SHA-512 for every package published since 2017, SHA-1
    /// for older ones). Other clients send none: their tarballs are checked against the cached
    /// packument instead ([`Npm::checksum_documents`](cachedaddy_api::Protocol::checksum_documents)).
    fn request_checksums(&self, request: &Request, plan: &Plan) -> Vec<Checksum> {
        if plan.class != Class::Immutable {
            return Vec::new();
        }
        request
            .headers
            .get("pacote-integrity")
            .map_or_else(Vec::new, Checksum::from_sri)
    }

    /// For a tarball whose client names no integrity (npm 6, Yarn, pnpm, bun): its package's
    /// packument, abbreviated (what pnpm, Yarn and bun fetch) or else full (npm 11's), when one is
    /// cached through
    /// the alias the request came by, fresh or stale, or being fetched for a client already. A
    /// published version's `integrity` never changes (npm never lets a name and version be published twice), so a stale packument
    /// names it as well as a fresh one. Never fetched for it: a client installing from a
    /// lockfile asks for no packument, and fetching one per tarball would cost the registry
    /// more than the tarballs.
    fn checksum_documents(&self, request: &Request, plan: &Plan) -> Vec<ChecksumDocument> {
        let Ok(Target::Tarball(name, _)) = path::package_target(&path::normalised(&request.path))
        else {
            return Vec::new();
        };
        if plan.class != Class::Immutable {
            return Vec::new();
        }
        let path = format!("/{}", name.escaped());
        let mut abbreviated = Headers::new();
        abbreviated.append("accept", ABBREVIATED);
        vec![
            ChecksumDocument {
                path: path.clone(),
                headers: abbreviated,
                fetch: false,
            },
            ChecksumDocument {
                path,
                headers: Headers::new(),
                fetch: false,
            },
        ]
    }

    /// The tarball's version's `dist.integrity` (or, for a version older than integrity, its
    /// `dist.shasum`), when its `dist.tarball` is the file asked for. The version is the file
    /// name's, `<name>-<version>.tgz`, as the registry names every tarball.
    fn document_checksums(
        &self,
        request: &Request,
        _source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        let Ok(Target::Tarball(name, file)) =
            path::package_target(&path::normalised(&request.path))
        else {
            return Vec::new();
        };
        let Some(version) = tarball_version(&name, &file) else {
            return Vec::new();
        };
        let Some(dist) = integrity::dist(&document.body, version) else {
            return Vec::new();
        };
        let same_file = dist
            .tarball
            .as_deref()
            .is_some_and(|url| url.ends_with(&format!("/-/{file}")));
        if !same_file {
            return Vec::new();
        }
        match (
            dist.integrity.as_deref().map(Checksum::from_sri),
            dist.shasum,
        ) {
            (Some(checksums), _) if !checksums.is_empty() => checksums,
            (_, Some(shasum)) => Checksum::from_hex(&shasum)
                .filter(|checksum| checksum.algorithm == cachedaddy_api::Algorithm::Sha1)
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Packuments, version documents and dist-tags are listings, every one served from the
    /// package's full packument (the only one with `time`); tarballs and attestations are a
    /// version's artefacts, dated by it too.
    fn aged(&self, request: &Request, plan: &Plan) -> Option<Aged> {
        if !matches!(request.method, Method::Get | Method::Head) || plan.class == Class::PassThrough
        {
            return None;
        }
        let path = path::normalised(&request.path);
        let listing = |name: &path::Name, source: Option<Source>, view: String| {
            Some(Aged::Listing(Listing {
                package: name.full(),
                source,
                view,
            }))
        };
        let artefact = |name: &path::Name, version: &str| {
            Some(Aged::Artefact(Artefact {
                package: name.full(),
                version: version.to_owned(),
                released: None,
                listing: full_packument(name),
            }))
        };
        if let Some(below) = path.strip_prefix("/-/package") {
            return match path::package_target(below).ok()? {
                Target::Version(name, tags) if tags == "dist-tags" => {
                    listing(&name, Some(full_packument(&name)), "dist-tags".to_owned())
                }
                _ => None,
            };
        }
        if let Some(spec) = path.strip_prefix("/-/npm/v1/attestations/") {
            let (name, version) = path::attestation_target(spec).ok()?;
            return artefact(&name, &version);
        }
        if path.starts_with("/-/") {
            return None;
        }
        match path::package_target(&path).ok()? {
            Target::Packument(name) if wants_abbreviated(request.method, &request.headers) => {
                listing(&name, Some(full_packument(&name)), "install-v1".to_owned())
            }
            Target::Packument(name) => listing(&name, None, String::new()),
            Target::Version(name, spec) => listing(
                &name,
                Some(full_packument(&name)),
                format!("version:{spec}"),
            ),
            Target::Tarball(name, file) => {
                // A file not named for a version is of no version the packument dates: held.
                let version = tarball_version(&name, &file).unwrap_or(&file);
                artefact(&name, version)
            }
        }
    }

    fn release_times(
        &self,
        _request: &Request,
        document: &Document,
        _sources: &[Sourced],
        _cutoff: SystemTime,
    ) -> Result<Releases> {
        Ok(Releases {
            versions: aged::release_times(&document.body)?,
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
        let path = path::normalised(&request.path);
        let view = if let Some(below) = path.strip_prefix("/-/package") {
            match path::package_target(below)? {
                Target::Version(_, tags) if tags == "dist-tags" => aged::View::DistTags,
                _ => return Err(Error::NotFound),
            }
        } else {
            match path::package_target(&path)? {
                Target::Packument(_) if wants_abbreviated(request.method, &request.headers) => {
                    aged::View::Abbreviated
                }
                Target::Packument(_) => aged::View::Full,
                Target::Version(_, spec) => aged::View::Version(spec),
                Target::Tarball(..) => return Err(Error::NotFound),
            }
        };
        let body = aged::withhold(&document.body, held, &view)?;
        let mut headers = Headers::new();
        for (name, value) in document.headers.iter() {
            let keep = match view {
                // Both forms of `/<name>` vary by `Accept`, as the rewrite marks them.
                aged::View::Full | aged::View::Abbreviated => name != "content-type",
                _ => name != "content-type" && name != "vary",
            };
            if keep {
                headers.append(name, value);
            }
        }
        let content_type = if view == aged::View::Abbreviated {
            ABBREVIATED
        } else {
            "application/json"
        };
        headers.append("content-type", content_type);
        Ok(Document {
            headers,
            body: Bytes::from(body),
        })
    }
}

#[cfg(test)]
mod tests;

// Timing only, not for merge.
