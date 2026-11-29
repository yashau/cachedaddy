//! The git smart-HTTP protocol of cachedaddy (`type = "git"`, R9): clone and fetch through the
//! cache, read-only, in front of one git server (GitHub by default). A client points at it with
//! `git config --global url.<cache>/.insteadOf https://github.com/`.
//!
//! Git's smart HTTP (gitprotocol-http) is two requests: `GET <repo>/info/refs?service=git-upload-pack`
//! advertises the refs (protocol v0/v1) or the server's capabilities (v2, asked for with the
//! `Git-Protocol: version=2` header), then `POST <repo>/git-upload-pack` carries a request and
//! gets an answer the server builds for it. The cache keys an answer by the request itself:
//!
//! - **`info/refs`** is mutable, fresh for `refs_ttl` (1 minute), keyed by repository and
//!   `Git-Protocol` header (v0 and v2 get different documents from one URL).
//! - **A v2 `ls-refs`** is the refs too: mutable for `refs_ttl`, keyed by its request.
//! - **A pack for wants and no haves**, its negotiation done in the one request (`done`): a clone,
//!   a shallow (`deepen`) or partial (`filter`) clone, `actions/checkout`'s fetch into an empty
//!   repository, a partial clone's fetch of missing blobs. Keyed by repository and the SHA-256 of
//!   the request's pkt-lines (decoded from gzip), less the client's `agent=` and `session-id=`;
//!   mutable for `pack_ttl` (1 hour). The objects a commit names never change, but a server
//!   answers a want it cannot serve with `ERR upload-pack: not our ref` in a `200`, and the cache
//!   cannot tell that from a pack, so no answer is kept for ever.
//! - **Everything else is forwarded uncached**: a fetch with haves (an existing clone's fetch,
//!   rarely the same twice), a negotiation round without `done`, `want-ref` and `deepen-not`
//!   (which name refs, resolved as they are now), `packfile-uris`, other v2 commands, git's
//!   `0000` probe, a body the cache cannot read.
//! - **Push** (`git-receive-pack`) is 405; any other path (the dumb protocol's files) is 404.
//!
//! Client credentials never go upstream (R22): the cache reaches public repositories, or the
//! ones its own `fetch.headers` credentials reach, for every client it admits. An upstream 401
//! is answered 404, so git does not prompt for credentials the cache would not pass on.

mod config;
mod pkt;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, CacheKey, Class, Error, Freshness, Headers, Method, Plan, Refusal, Request, Result,
    UpstreamRequest,
};

pub use config::{GitConfig, Upstream};

use pkt::{Coding, Shape};

/// The factory, registered as `type = "git"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = GitConfig;
    const TYPE: &'static str = "git";

    fn build(&self, config: GitConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Git::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `git` cache.
#[derive(Debug)]
pub struct Git {
    config: GitConfig,
}

/// The one service served: fetch and clone. `git-receive-pack` is push.
const UPLOAD_PACK: &str = "git-upload-pack";
const RECEIVE_PACK: &str = "git-receive-pack";

/// What a key ends in, after the repository: what [`cachedaddy_api::Protocol::compressible`]
/// reads back.
const REFS: &str = "/info/refs";
const LS_REFS: &str = "ls-refs";
const PACK: &str = "pack";

/// A request's target.
#[derive(Debug, PartialEq, Eq)]
enum Target<'a> {
    /// `<repo>/info/refs`.
    Refs(&'a str),
    /// `<repo>/git-upload-pack`.
    UploadPack(&'a str),
}

impl Git {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: GitConfig) -> Self {
        Self { config }
    }

    /// The repository path and what is asked of it. The repository is one or more segments
    /// (GitLab's groups nest), none empty, `.` or `..`, kept as the client sent them.
    fn target(path: &str) -> Result<Target<'_>> {
        let (repo, target) = if let Some(repo) = path.strip_suffix(REFS) {
            (repo, Target::Refs(repo))
        } else if let Some(repo) = path.strip_suffix(&format!("/{UPLOAD_PACK}")) {
            (repo, Target::UploadPack(repo))
        } else if path.ends_with(&format!("/{RECEIVE_PACK}")) {
            return Err(read_only());
        } else {
            return Err(Error::NotFound);
        };
        let ok = repo.strip_prefix('/').is_some_and(|rest| {
            rest.split('/').all(|segment| {
                !segment.is_empty()
                    && segment != "."
                    && segment != ".."
                    && !segment.bytes().any(|b| b.is_ascii_control() || b == b'\\')
            })
        });
        if ok { Ok(target) } else { Err(Error::NotFound) }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.config.upstream.as_str())
    }

    /// The `Git-Protocol` header (gitprotocol-http: extra parameters, colon-separated
    /// `key=value`s), checked so it can name a key and go upstream as sent.
    fn git_protocol(request: &Request) -> Result<Option<&str>> {
        let Some(value) = request.headers.get("git-protocol").map(str::trim) else {
            return Ok(None);
        };
        if value.is_empty() {
            return Ok(None);
        }
        if value.len() > 256
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"=:._-".contains(&b))
        {
            return Err(Error::Invalid(format!(
                "bad request: Git-Protocol {value:?} is not a list of key=value parameters"
            )));
        }
        Ok(Some(value))
    }

    fn refs(&self, request: &Request, repo: &str, protocol: Option<&str>) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::NotFound);
        }
        match request.query.as_deref() {
            Some(query) if query == format!("service={UPLOAD_PACK}") => {}
            Some(query) if query == format!("service={RECEIVE_PACK}") => return Err(read_only()),
            // The dumb protocol's `info/refs` has no query; this cache speaks only smart HTTP.
            _ => return Err(Error::NotFound),
        }
        let mut headers = Headers::new();
        if let Some(protocol) = protocol {
            headers.append("git-protocol", protocol);
        }
        Ok(Plan {
            key: CacheKey::new(format!(
                "{repo}{REFS}?service={UPLOAD_PACK}#protocol={}",
                protocol.unwrap_or("")
            )),
            class: Class::Mutable {
                ttl: self.config.refs_ttl.0,
            },
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url: format!(
                    "{}?service={UPLOAD_PACK}",
                    self.url(&format!("{repo}{REFS}"))
                ),
                headers,
            }],
            expected_digest: None,
            rewrite: false,
            group: Some(group(repo)),
            fresh_after: Vec::new(),
        })
    }

    fn upload_pack(&self, request: &Request, repo: &str, protocol: Option<&str>) -> Result<Plan> {
        if request.method != Method::Post {
            return Err(Error::NotFound);
        }
        let mut headers = Headers::new();
        headers.append(
            "content-type",
            format!("application/x-{UPLOAD_PACK}-request"),
        );
        headers.append("accept", format!("application/x-{UPLOAD_PACK}-result"));
        if let Some(protocol) = protocol {
            headers.append("git-protocol", protocol);
        }
        let coding = match request.headers.get("content-encoding").map(str::trim) {
            None | Some("") => Some(Coding::Identity),
            Some(coding) if coding.eq_ignore_ascii_case("identity") => Some(Coding::Identity),
            Some(coding)
                if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") =>
            {
                headers.append("content-encoding", coding);
                Some(Coding::Gzip)
            }
            // A coding git never sends: forwarded as sent, for the server to judge.
            Some(coding) => {
                headers.append("content-encoding", coding);
                None
            }
        };
        let negotiation = coding.map(|coding| pkt::read(&request.body, coding));
        let upstreams = vec![UpstreamRequest {
            method: Method::Post,
            url: self.url(&format!("{repo}/{UPLOAD_PACK}")),
            headers,
        }];
        let (class, kind) = match negotiation.as_ref().map(|n| (&n.shape, n.digest)) {
            Some((Shape::LsRefs, Some(digest))) => (
                Class::Mutable {
                    ttl: self.config.refs_ttl.0,
                },
                format!("{LS_REFS}/{digest}"),
            ),
            Some((Shape::Pack, Some(digest))) => (
                Class::Mutable {
                    ttl: self.config.pack_ttl.0,
                },
                format!("{PACK}/{digest}"),
            ),
            _ => (Class::PassThrough, String::new()),
        };
        Ok(Plan {
            key: CacheKey::new(format!(
                "{repo}/{UPLOAD_PACK}#protocol={}#{kind}",
                protocol.unwrap_or("")
            )),
            class,
            upstreams,
            expected_digest: None,
            rewrite: false,
            group: Some(group(repo)),
            fresh_after: Vec::new(),
        })
    }
}

/// The stats group: the repository, without its leading `/` or a trailing `.git`.
fn group(repo: &str) -> String {
    let repo = repo.trim_start_matches('/');
    repo.strip_suffix(".git").unwrap_or(repo).to_owned()
}

fn read_only() -> Error {
    Error::Unsupported("this git cache is read-only: push to the server itself".to_owned())
}

impl cachedaddy_api::Protocol for Git {
    fn classify(&self, request: &Request) -> Result<Plan> {
        if request.method == Method::Put {
            return Err(read_only());
        }
        let protocol = Self::git_protocol(request)?;
        match Self::target(&request.path)? {
            Target::Refs(repo) => self.refs(request, repo, protocol),
            Target::UploadPack(repo) => self.upload_pack(request, repo, protocol),
        }
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// git's client follows a redirected `upload-pack` `POST` as a `POST` with its body
    /// (`CURL_REDIR_POST_ALL`), and the cache hides the `info/refs` redirect from which git would
    /// otherwise learn a renamed repository's new name: so the cache follows it as git would.
    fn redirect_keeps_post(&self, _upstream: &UpstreamRequest) -> bool {
        true
    }

    /// An upstream's 401 (GitHub's answer for a repository that does not exist or is private,
    /// to anyone without its credentials) is answered 404: a 401 would send git to its
    /// credential helpers and prompt for credentials the cache never passes on. A 403 stays a
    /// 403. Both are remembered for the negative TTL.
    fn upstream_refused(&self, _plan: &Plan, status: u16) -> Option<Refusal> {
        let (status, message) = match status {
            401 => (
                404,
                "not found: the repository does not exist, or the upstream wants credentials \
                 this cache does not hold (client credentials are never sent upstream)",
            ),
            _ => (
                403,
                "forbidden: the upstream refused this cache's request for the repository",
            ),
        };
        Some(Refusal {
            status,
            message: message.to_owned(),
        })
    }

    /// The ref advertisement and `ls-refs` are text; a pack is compressed already.
    fn compressible(&self, plan: &Plan) -> bool {
        // The key's last `#` part: `protocol=...` for `info/refs`, `ls-refs/<sha256>` or
        // `pack/<sha256>` for an `upload-pack` answer. A path holds no raw `#`.
        plan.key.as_str().rsplit_once('#').is_some_and(|(_, kind)| {
            kind.starts_with("protocol=") || kind.starts_with(&format!("{LS_REFS}/"))
        })
    }

    /// `no-cache`, whatever the cache's own freshness: gitprotocol-http says a server SHOULD
    /// keep `info/refs` from being cached and MUST keep an `upload-pack` answer from being
    /// reused, and git itself never reuses one. The cache's freshness is its own business.
    fn cache_control(
        &self,
        _plan: &Plan,
        _freshness: Freshness,
        _upstream: Option<&str>,
    ) -> Option<String> {
        Some("no-cache, max-age=0, must-revalidate".to_owned())
    }
}

#[cfg(test)]
mod tests;
