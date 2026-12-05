//! The test protocol's `Protocol` impl: the first path segment of a request picks its class,
//! and the rest what the fake upstream is asked for.

use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{
    Algorithm, CacheKey, Challenge, Checksum, ChecksumDocument, Class, Digest, Document, Error,
    Headers, Method, Plan, Protocol, Refusal, Request, Result, Secret, Token, TokenRequest,
    UpstreamRequest,
};
use sha2::{Digest as _, Sha256};

use super::{Proto, min_age, ratelimit};

impl Protocol for Proto {
    fn forwards_authorization(&self, request: &Request, _plan: &Plan) -> bool {
        request.path.starts_with("/f/")
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per kind of request the tests make, read in one place"
    )]
    fn classify(&self, request: &Request) -> Result<Plan> {
        let path = request.path.trim_start_matches('/');
        let (kind, rest) = path.split_once('/').unwrap_or((path, ""));
        let mut headers = Headers::new();
        // The worst case for hygiene: every client field copied upstream.
        for (name, value) in request.headers.iter() {
            headers.append(name, value);
        }
        let upstream = |url: String| UpstreamRequest {
            method: if request.method == Method::Post {
                Method::Post
            } else {
                Method::Get
            },
            url,
            headers: headers.clone(),
        };
        let mut plan = Plan {
            key: CacheKey::new(path),
            class: Class::Immutable,
            upstreams: vec![upstream(format!("{}/{rest}", self.upstream))],
            expected_digest: None,
            rewrite: false,
            group: None,
            fresh_after: Vec::new(),
            stats_type: None,
        };
        match kind {
            // `j`: its errors are worded by the protocol; `q`: so are they, and a final 401 or
            // 403 is answered as a 404; `c` and `n`: checked against a checksum document
            // ([`Proto::checksum_documents`]); `o`: against one planned from another document;
            // `cs`: against itself, `ca` against `cb` and `cb` against `ca`, and `cx` against one
            // planned from itself: protocol bugs the core refuses rather than wait on forever.
            "i" | "j" | "q" | "c" | "m5" | "n" | "o" | "mi" | "cs" | "ca" | "cb" | "cx" => {}
            // `k`: the protocol names `localhost` as a redirect host for it; `y`: a POST keeps
            // its method and body through a 301 or 302.
            "k" | "y" => {
                for upstream in &mut plan.upstreams {
                    upstream.headers.append("x-kind", kind);
                }
            }
            // `v`: revalidated with a HEAD by `docker-content-digest`.
            "m" | "v" => {
                plan.class = Class::Mutable {
                    ttl: Duration::ZERO,
                }
            }
            // `t`: recorded under its digest too, as `d/<digest>/<rest>`; `g`: compressible
            // ([`Proto::compressible`]).
            "h" | "t" | "g" => {
                plan.class = Class::Mutable {
                    ttl: Duration::from_hours(1),
                }
            }
            // `b/<anchor>/<path>`: fresh for an hour, but never older than `m/<anchor>`.
            "b" => {
                let (anchor, rest) = rest.split_once('/').ok_or(Error::NotFound)?;
                plan.class = Class::Mutable {
                    ttl: Duration::from_hours(1),
                };
                plan.fresh_after = vec![CacheKey::new(format!("m/{anchor}"))];
                plan.upstreams = vec![upstream(format!("{}/{rest}", self.upstream))];
            }
            "d" => {
                let (hex, rest) = rest.split_once('/').ok_or(Error::NotFound)?;
                plan.expected_digest = Some(hex.parse()?);
                plan.upstreams = vec![upstream(format!("{}/{rest}", self.upstream))];
            }
            // `f`: passed through with the client's own `Authorization`; `f/dead/<path>` to an
            // upstream nothing listens on.
            "p" | "f" => {
                plan.class = Class::PassThrough;
                if let Some(rest) = rest.strip_prefix("dead/") {
                    plan.upstreams = vec![upstream(format!("{}/{rest}", self.dead))];
                }
            }
            "s" => {
                plan.class = Class::Synthesised;
                plan.upstreams.clear();
            }
            // `e` is compressible too ([`Proto::compressible`]), as `g` is.
            "r" | "e" => {
                plan.class = Class::Mutable {
                    ttl: Duration::from_hours(1),
                };
                plan.rewrite = true;
            }
            "a" => {
                plan.upstreams
                    .insert(0, upstream(format!("{}/{rest}", self.dead)));
            }
            // `u` and `un`: first an upstream that answers 404, then the object's; `u`'s 404
            // moves on to it ([`Proto::missing_tries_next`]), `un`'s stands.
            "u" | "un" => {
                plan.upstreams
                    .insert(0, upstream(format!("{}/missing", self.upstream)));
                if kind == "u" {
                    for upstream in &mut plan.upstreams {
                        upstream.headers.append("x-kind", kind);
                    }
                }
            }
            // `x/<path>`: planned from the document at `/<path>`, which names the object's path.
            // `xs/<path>`: planned from the digest of the document at `/<path>`, keyed by it (as
            // a detached signature is), its upstream `/hello`. `xf/<path>`: as `x`, with
            // `/h/pointer/i/hello` the fallback document. `xp/<path>`: served as the path the
            // document at `/<path>` names.
            "x" | "xs" | "xf" | "xp" => {
                plan.class = Class::Dependent;
                plan.upstreams.clear();
            }
            "w" => return Err(Error::Unsupported("this cache is read-only".to_owned())),
            // Minimum release age (see `min_age`): listings, fresh for an hour...
            "ml" | "mw" | "mn" | "mp" | "mo" | "mf" => {
                plan.class = Class::Mutable {
                    ttl: Duration::from_hours(1),
                };
                let listed = rest.split_once("/rel/").map_or(rest, |(_, spec)| spec);
                if kind == "mo" {
                    plan.upstreams = vec![upstream(format!("{}/rel/{listed}", self.upstream))];
                }
            }
            // ... and artefacts (`mi/info/...`, plain, dates a `names` listing): `mz/<version>/rel/<spec>`, refused with 404, `mg/...` with 403.
            // `md/...`: dated by a listing planned from another document.
            "mz" | "mg" | "md" => {
                let (version, _) = rest.split_once('/').ok_or(Error::NotFound)?;
                plan.upstreams = vec![upstream(format!("{}/blob/{version}", self.upstream))];
            }
            // `mx/<version>/<len>/rel/<spec>`: an artefact of that listing whose upstream is
            // `/gated/<len>`, held halfway until the test lets it go.
            "mx" => {
                let mut parts = rest.splitn(3, '/');
                let (_, len) = (parts.next(), parts.next().ok_or(Error::NotFound)?);
                plan.upstreams = vec![upstream(format!("{}/gated/{len}", self.upstream))];
            }
            "z" => plan.upstreams = vec![upstream(format!("{}/{rest}", self.dead))],
            _ => return Err(Error::NotFound),
        }
        Ok(plan)
    }

    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        let text = String::from_utf8(document.body.to_vec())
            .map_err(|_| Error::Invalid("not text".to_owned()))?;
        Ok(Document {
            headers: document.headers,
            body: Bytes::from(text.replace("{{BASE}}", &request.base_url)),
        })
    }

    fn dependency(&self, request: &Request) -> Result<String> {
        let rest = request
            .path
            .strip_prefix("/x/")
            .or_else(|| request.path.strip_prefix("/xs/"))
            .or_else(|| request.path.strip_prefix("/xf/"))
            .or_else(|| request.path.strip_prefix("/xp/"))
            .ok_or(Error::NotFound)?;
        Ok(format!("/{rest}"))
    }

    fn fallback_dependency(&self, request: &Request) -> Option<String> {
        request
            .path
            .starts_with("/xf/")
            .then(|| "/h/pointer/i/hello".to_owned())
    }

    fn resolves_to_path(&self, request: &Request) -> bool {
        request.path.starts_with("/xp/")
    }

    /// The document is the path served; anything else that is not a path names nothing.
    fn resolve_path(&self, _request: &Request, dependency: Document) -> Result<String> {
        let text = String::from_utf8_lossy(&dependency.body)
            .trim_end()
            .to_owned();
        if text.starts_with('/') {
            Ok(text)
        } else {
            Err(Error::NotFound)
        }
    }

    /// The document is the object's path; `unreadable` cannot be read, anything else that is
    /// not a path names nothing. For `xs`, its digest.
    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        self.resolved.fetch_add(1, Ordering::SeqCst);
        if request.path.starts_with("/xs/") {
            let digest = Digest::from_bytes(Sha256::digest(&dependency.body).into());
            return self.resolve_digest(request, &digest);
        }
        let text = String::from_utf8_lossy(&dependency.body)
            .trim_end()
            .to_owned();
        if text == "unreadable" {
            return Err(Error::Invalid("not a path".to_owned()));
        }
        if !text.starts_with('/') {
            return Err(Error::NotFound);
        }
        self.classify(&Request {
            path: text,
            ..request.clone()
        })
    }

    fn resolves_by_digest(&self, request: &Request) -> bool {
        request.path.starts_with("/xs/")
    }

    /// `xs/<path>`: `/hello`, keyed by the document's digest.
    fn resolve_digest(&self, request: &Request, dependency: &Digest) -> Result<Plan> {
        let mut plan = self.classify(&Request {
            path: "/h/hello".to_owned(),
            ..request.clone()
        })?;
        plan.key = CacheKey::new(format!(
            "{}@sha256:{dependency}",
            request.path.trim_start_matches('/')
        ));
        Ok(plan)
    }

    /// `x/<path>/fallback`: `/i/hello` when its document is out of reach.
    fn unresolved(&self, request: &Request) -> Option<Plan> {
        request.path.ends_with("/fallback").then(|| {
            self.classify(&Request {
                path: "/i/hello".to_owned(),
                ..request.clone()
            })
            .unwrap()
        })
    }

    /// Objects below `/uncredited/` never get the cache's `fetch.headers`.
    fn upstream_credentials(&self, upstream: &UpstreamRequest) -> bool {
        !upstream.url.contains("/uncredited/")
    }

    fn synthesise(&self, request: &Request) -> Result<Document> {
        let mut headers = Headers::new();
        headers.append("content-type", "text/plain");
        Ok(Document {
            headers,
            body: Bytes::from(format!("made for {}", request.base_url)),
        })
    }

    fn token_request(
        &self,
        upstream: &UpstreamRequest,
        challenge: &Challenge,
    ) -> Option<TokenRequest> {
        let realm = challenge.param("realm")?;
        // A `/repo/<name>/` object's scope is named from its URL when the challenge names none.
        let scope = challenge
            .param("scope")
            .map(str::to_owned)
            .or_else(|| repo_scope(&upstream.url))?;
        // `/own/` objects take the protocol's own credentials, not the cache's.
        let own = upstream.url.contains("/own/");
        Some(TokenRequest {
            request: UpstreamRequest {
                method: Method::Get,
                url: format!("{realm}?scope={scope}"),
                headers: Headers::new(),
            },
            credentials: !own,
            authorization: own.then(|| Secret::new("Basic dXNlcjpwYXNz")),
        })
    }

    fn token_scope(&self, upstream: &UpstreamRequest) -> Option<String> {
        if upstream.url.contains("/scoped/") || upstream.url.contains("/own/") {
            return Some("repo:pull".to_owned());
        }
        repo_scope(&upstream.url)
    }

    fn head_validator(&self, plan: &Plan) -> Option<&'static str> {
        plan.key
            .as_str()
            .starts_with("v/")
            .then_some("docker-content-digest")
    }

    fn stored_fields(&self) -> &'static [&'static str] {
        &["x-sum-sha1"]
    }

    fn answer_checksums(&self, _plan: &Plan, headers: &Headers) -> Vec<Checksum> {
        ["x-sum-sha256", "x-sum-sha1", "x-sum-sha512"]
            .iter()
            .filter_map(|name| Checksum::from_hex(headers.get(name)?))
            .collect()
    }

    /// pacote's way: the client names the digest it expects (here in hex).
    fn request_checksums(&self, request: &Request, _plan: &Plan) -> Vec<Checksum> {
        request
            .headers
            .get("x-integrity")
            .and_then(Checksum::from_hex)
            .into_iter()
            .collect()
    }

    /// MD5 for `m5`, as an ecosystem whose documents name nothing stronger.
    fn checksum_algorithms(&self, plan: &Plan) -> &'static [Algorithm] {
        if plan.key.as_str().starts_with("m5/") {
            &[Algorithm::Sha256, Algorithm::Md5]
        } else {
            &Algorithm::STRONG
        }
    }

    /// `c/<path>`: checked against `/i/<path>.sha256`, fetched through the cache when it is
    /// not; `m5/<path>`: against `/i/<path>.md5`, the same way; `n/<path>`: against
    /// `/h/<path>.sum`, only when that is cached.
    fn checksum_documents(&self, request: &Request, _plan: &Plan) -> Vec<ChecksumDocument> {
        let document = |path: String, fetch| ChecksumDocument {
            path,
            headers: Headers::new(),
            fetch,
        };
        if let Some(rest) = request.path.strip_prefix("/c/") {
            vec![document(format!("/i/{rest}.sha256"), true)]
        } else if let Some(rest) = request.path.strip_prefix("/m5/") {
            vec![document(format!("/i/{rest}.md5"), true)]
        } else if let Some(rest) = request.path.strip_prefix("/o/") {
            // Planned from a document naming its path (`x`, `pointer`).
            vec![document(format!("/x/i/pointer/i/{rest}.sha256"), true)]
        } else if request.path.starts_with("/cs/") {
            vec![document(request.path.clone(), true)]
        } else if let Some(rest) = request.path.strip_prefix("/ca/") {
            vec![document(format!("/cb/{rest}"), true)]
        } else if let Some(rest) = request.path.strip_prefix("/cb/") {
            vec![document(format!("/ca/{rest}"), true)]
        } else if let Some(rest) = request.path.strip_prefix("/cx/") {
            // Planned from `/cx/<rest>` itself: the document names the object's own path.
            vec![document(format!("/x/cx/{rest}"), true)]
        } else if let Some(rest) = request.path.strip_prefix("/n/") {
            vec![
                document(format!("/h/{rest}.none"), false),
                document(format!("/h/{rest}.sum"), false),
            ]
        } else {
            Vec::new()
        }
    }

    fn document_checksums(
        &self,
        _request: &Request,
        _source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        // A digest in hex, or `md5:` and an MD5 in hex.
        std::str::from_utf8(&document.body)
            .ok()
            .and_then(|text| text.split_whitespace().next())
            .and_then(|digest| match digest.strip_prefix("md5:") {
                Some(md5) => Checksum::md5_from_hex(md5),
                None => Checksum::from_hex(digest),
            })
            .into_iter()
            .collect()
    }

    fn digest_key(&self, plan: &Plan, digest: &Digest) -> Option<CacheKey> {
        let rest = plan.key.as_str().strip_prefix("t/")?;
        Some(CacheKey::new(format!("d/{digest}/{rest}")))
    }

    fn redirect_hosts(&self, upstream: &UpstreamRequest) -> &[String] {
        if upstream.headers.get("x-kind") == Some("k") {
            &self.redirect_hosts
        } else {
            &[]
        }
    }

    fn redirect_fields(&self, _upstream: &UpstreamRequest) -> &'static [&'static str] {
        &["x-sum-sha1"]
    }

    fn missing_tries_next(&self, upstream: &UpstreamRequest) -> bool {
        upstream.headers.get("x-kind") == Some("u")
    }

    fn redirect_keeps_post(&self, upstream: &UpstreamRequest) -> bool {
        upstream.headers.get("x-kind") == Some("y")
    }

    fn compressible(&self, plan: &Plan) -> bool {
        ["g/", "e/"]
            .iter()
            .any(|kind| plan.key.as_str().starts_with(kind))
    }

    fn upstream_budget(&self, upstream: &UpstreamRequest) -> Option<cachedaddy_api::Budget> {
        ratelimit::budget(upstream)
    }

    fn upstream_refused(&self, plan: &Plan, status: u16) -> Option<Refusal> {
        plan.key.as_str().starts_with("q/").then(|| Refusal {
            status: 404,
            message: format!("name unknown: upstream answered {status}"),
        })
    }

    fn error_document(&self, path: &str, status: u16, message: &str) -> Option<Document> {
        if !["/j/", "/q/", "/f/"]
            .iter()
            .any(|kind| path.starts_with(kind))
        {
            return None;
        }
        let mut headers = Headers::new();
        headers.append("content-type", "application/json");
        Some(Document {
            headers,
            body: Bytes::from(format!("{{\"status\":{status},\"message\":{message:?}}}")),
        })
    }

    /// `i/v/<package>/<version>/...`: a download of that version, which only this hook names (as
    /// apt's and OCI's do); everything else as `aged` says.
    fn artefact_version(&self, request: &Request, plan: &Plan) -> Option<(String, String)> {
        if let Some(rest) = request.path.strip_prefix("/i/v/") {
            let mut parts = rest.splitn(3, '/');
            return Some((parts.next()?.to_owned(), parts.next()?.to_owned()));
        }
        match self.aged(request, plan)? {
            cachedaddy_api::Aged::Artefact(a) => Some((a.package, a.version)),
            cachedaddy_api::Aged::Listing(_) => None,
        }
    }

    fn aged(&self, request: &Request, _plan: &Plan) -> Option<cachedaddy_api::Aged> {
        min_age::aged(request)
    }

    fn release_times(
        &self,
        request: &Request,
        document: &Document,
        sources: &[cachedaddy_api::Sourced],
        _cutoff: SystemTime,
    ) -> Result<cachedaddy_api::Releases> {
        min_age::release_times(request, document, sources)
    }

    fn withhold(
        &self,
        request: &Request,
        document: Document,
        _sources: &[cachedaddy_api::Sourced],
        held: &[String],
    ) -> Result<Document> {
        min_age::withhold(request, document, held)
    }

    fn withheld_status(&self, request: &Request) -> u16 {
        if request.path.starts_with("/mg/") {
            403
        } else {
            404
        }
    }

    fn token(&self, answer: Document) -> Result<Token> {
        let text = String::from_utf8_lossy(&answer.body).into_owned();
        let (token, expires) = text
            .split_once(' ')
            .ok_or_else(|| Error::Invalid("no token".to_owned()))?;
        Ok(Token {
            value: Secret::new(token),
            expires_in: expires.parse().ok().map(Duration::from_secs),
        })
    }
}

/// The scope of a `/repo/<name>/` object: `repo:<name>:pull`, one per repository.
fn repo_scope(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("/repo/")?;
    let (name, _) = rest.split_once('/')?;
    Some(format!("repo:{name}:pull"))
}
