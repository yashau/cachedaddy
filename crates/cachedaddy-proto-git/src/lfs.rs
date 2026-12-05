//! Git LFS downloads through a `git` cache: the batch API (git-lfs `docs/api/batch.md`) and the
//! objects its answers link, read-only.
//!
//! git-lfs finds its server from the remote's URL by appending `.git/info/lfs` (once:
//! `docs/api/server-discovery.md`), so behind a git cache's `insteadOf` rewrite it reaches the
//! cache at `<repo>/info/lfs`, on the same prefix as git itself:
//!
//! - **`POST <repo>/info/lfs/objects/batch`**, a `download` batch: mutable for `lfs_batch_ttl`
//!   (10 minutes), keyed by repository and the objects asked for (each `oid` and `size`, in
//!   order), and rewritten so each download link names the cache. An `upload` batch is 405.
//! - **`GET <repo>/info/lfs/objects/<oid>/<scheme>/<authority><path>[?<query>]`**, the link a
//!   rewritten answer gives: immutable, keyed by repository and `oid`, verified against the `oid`
//!   (the object's SHA-256), fetched from the storage URL the upstream's answer named, which the
//!   link carries. Only the server's own host and `lfs_hosts` are fetched from, and the cache's
//!   `fetch.headers` credentials go to the server's own origin only, never to a storage host
//!   (whose URLs are signed; a stray `Authorization` is refused by S3).
//! - **Anything else below `info/lfs/`** (the locking API, the legacy object API) is 404.
//!
//! An answer's download that needs header fields of the upstream's choosing (`header`), or that
//! points at a host the cache may not fetch from, is answered as an object error (code 422)
//! naming why, so git-lfs reports it instead of going around the cache.

use cachedaddy_api::{CacheKey, Class, Digest, Document, Error, Headers, Method, Plan, Request};
use cachedaddy_api::{Result, UpstreamRequest};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::Git;

/// What separates the repository from the LFS API's own path.
pub(crate) const LFS: &str = "/info/lfs/";

/// The batch endpoint, below [`LFS`].
const BATCH: &str = "objects/batch";

/// The objects, below [`LFS`].
const OBJECTS: &str = "objects/";

/// The media type of the batch API's requests and answers.
pub(crate) const MEDIA_TYPE: &str = "application/vnd.git-lfs+json";

/// The per-object error code for a download the cache cannot serve: the batch API's
/// "validation error".
const UNSERVABLE: u16 = 422;

/// What a path below a repository's `info/lfs/` names.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target<'a> {
    /// The batch endpoint.
    Batch,
    /// An object a rewritten batch answer links.
    Object {
        /// Its SHA-256, lowercase hex.
        oid: &'a str,
        /// The storage URL it is fetched from.
        url: String,
    },
}

/// The repository and the rest of an LFS API path, if `path` is one.
pub(crate) fn split(path: &str) -> Option<(&str, &str)> {
    path.find(LFS)
        .map(|at| (&path[..at], &path[at + LFS.len()..]))
}

/// Whether `oid` is a SHA-256 as the batch API writes it: 64 lowercase hex digits.
fn is_oid(oid: &str) -> bool {
    oid.len() == 64
        && oid
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What a client sends: the fields the cache reads. Others (`ref`) are ignored.
#[derive(Debug, Deserialize)]
struct BatchRequest {
    operation: String,
    #[serde(default)]
    transfers: Option<Vec<String>>,
    objects: Vec<Pointer>,
    #[serde(default)]
    hash_algo: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Pointer {
    oid: String,
    size: u64,
}

fn read_only() -> Error {
    Error::Unsupported(
        "this cache serves Git LFS downloads only: upload to the server itself".to_owned(),
    )
}

/// A storage URL, in the parts a link carries.
#[derive(Debug, PartialEq, Eq)]
struct Url<'a> {
    scheme: &'a str,
    authority: &'a str,
    /// From its `/`; at least `/`.
    path: &'a str,
    query: Option<&'a str>,
}

impl Url<'_> {
    fn host(&self) -> String {
        let authority = self.authority;
        let host = authority
            .rsplit_once(':')
            .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
            .map_or(authority, |(host, _)| host);
        host.to_ascii_lowercase()
    }

    fn as_string(&self) -> String {
        let mut url = format!("{}://{}{}", self.scheme, self.authority, self.path);
        if let Some(query) = self.query {
            url.push('?');
            url.push_str(query);
        }
        url
    }
}

/// Whether every byte of a URL part may travel as it is in a request target: visible ASCII, not
/// `#`.
fn visible(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
}

/// Whether a storage path is one the cache will fetch: visible, from `/`, no `.` or `..`
/// segment, no `\`.
fn path_ok(path: &str) -> bool {
    path.starts_with('/')
        && visible(path)
        && !path.contains('\\')
        && path[1..]
            .split('/')
            .all(|segment| segment != "." && segment != "..")
}

/// Whether an authority is a host and an optional port: a name (letters, digits, `-`, `.`,
/// `_`), or an IPv6 literal in brackets (`[2001:db8::1]`, which a cache link carries as it is);
/// no credentials.
fn authority_ok(authority: &str) -> bool {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((address, port)) = rest.split_once(']') else {
            return false;
        };
        return address.parse::<std::net::Ipv6Addr>().is_ok()
            && (port.is_empty()
                || port.strip_prefix(':').is_some_and(|port| {
                    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
                }));
    }
    !authority.is_empty()
        && authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.:_".contains(&b))
}

/// Parses an absolute `http` or `https` URL, its fragment dropped.
fn parse(href: &str) -> Option<Url<'_>> {
    let href = href.split_once('#').map_or(href, |(url, _)| url);
    let (scheme, rest) = href.split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, rest) = rest.split_at(end);
    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (rest, None),
    };
    let path = if path.is_empty() { "/" } else { path };
    let url = Url {
        scheme,
        authority,
        path,
        query,
    };
    (authority_ok(authority) && path_ok(path) && query.is_none_or(visible)).then_some(url)
}

impl Git {
    /// Whether the cache fetches LFS objects from `host` (lowercase, no port): the server's own,
    /// or one of `lfs_hosts`.
    fn lfs_host_allowed(&self, host: &str) -> bool {
        host == self.config.upstream_host()
            || self.config.lfs_hosts.iter().any(|pattern| {
                pattern
                    .strip_prefix("*.")
                    .map_or(pattern == host, |suffix| {
                        host.strip_suffix(suffix)
                            .is_some_and(|label| label.ends_with('.') && label.len() > 1)
                    })
            })
    }

    /// What a path below `<repo>/info/lfs/` names.
    fn lfs_target<'a>(&self, rest: &'a str, query: Option<&str>) -> Result<Target<'a>> {
        if rest == BATCH {
            return Ok(Target::Batch);
        }
        let Some((oid, storage)) = rest
            .strip_prefix(OBJECTS)
            .and_then(|rest| rest.split_once('/'))
        else {
            return Err(Error::NotFound);
        };
        let (scheme, rest) = storage.split_once('/').ok_or(Error::NotFound)?;
        let end = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        let url = Url {
            scheme,
            authority,
            path: if path.is_empty() { "/" } else { path },
            query,
        };
        let valid = is_oid(oid)
            && matches!(scheme, "http" | "https")
            && authority_ok(authority)
            && path_ok(url.path)
            && query.is_none_or(visible);
        if !valid || !self.lfs_host_allowed(&url.host()) {
            return Err(Error::NotFound);
        }
        Ok(Target::Object {
            oid,
            url: url.as_string(),
        })
    }

    /// Classifies a request below `<repo>/info/lfs/`.
    pub(crate) fn lfs(&self, request: &Request, repo: &str, rest: &str) -> Result<Plan> {
        match self.lfs_target(rest, request.query.as_deref())? {
            Target::Batch => self.batch(request, repo),
            Target::Object { oid, url } => {
                if !matches!(request.method, Method::Get | Method::Head) {
                    return Err(read_only());
                }
                Ok(Plan {
                    key: CacheKey::new(format!("{repo}{LFS}{OBJECTS}{oid}")),
                    class: Class::Immutable,
                    upstreams: vec![UpstreamRequest {
                        method: Method::Get,
                        url,
                        headers: Headers::new(),
                    }],
                    expected_digest: Some(oid.parse()?),
                    rewrite: false,
                    group: Some(crate::group(repo)),
                    fresh_after: Vec::new(),
                    stats_type: None,
                })
            }
        }
    }

    fn batch(&self, request: &Request, repo: &str) -> Result<Plan> {
        match request.method {
            Method::Post => {}
            Method::Put => return Err(read_only()),
            Method::Get | Method::Head => return Err(Error::NotFound),
        }
        let batch: BatchRequest = serde_json::from_slice(&request.body).map_err(|error| {
            Error::Invalid(format!("bad request: not a Git LFS batch request: {error}"))
        })?;
        if batch.operation != "download" {
            return Err(read_only());
        }
        if batch
            .hash_algo
            .as_deref()
            .is_some_and(|algo| algo != "sha256")
        {
            return Err(Error::Invalid(
                "bad request: this cache serves sha256 objects only".to_owned(),
            ));
        }
        if batch
            .transfers
            .as_ref()
            .is_some_and(|transfers| !transfers.iter().any(|t| t == "basic"))
        {
            return Err(Error::Invalid(
                "bad request: this cache serves the basic transfer only".to_owned(),
            ));
        }
        let mut hash = Sha256::new();
        for pointer in &batch.objects {
            if !is_oid(&pointer.oid) {
                return Err(Error::Invalid(format!(
                    "bad request: {:?} is not a sha256 object id",
                    pointer.oid
                )));
            }
            hash.update(format!("{} {}\n", pointer.oid, pointer.size));
        }
        let digest = Digest::from_bytes(hash.finalize().into());
        let mut headers = Headers::new();
        headers.append("accept", MEDIA_TYPE);
        headers.append("content-type", MEDIA_TYPE);
        Ok(Plan {
            key: CacheKey::new(format!("{repo}{LFS}{BATCH}#{digest}")),
            class: Class::Mutable {
                ttl: self.config.lfs_batch_ttl.0,
            },
            upstreams: vec![UpstreamRequest {
                method: Method::Post,
                url: self.url(&format!("{repo}{LFS}{BATCH}")),
                headers,
            }],
            expected_digest: None,
            rewrite: true,
            group: Some(crate::group(repo)),
            fresh_after: Vec::new(),
            stats_type: None,
        })
    }

    /// The cache's link for the object `oid` of `repo` at `href`, or why it has none.
    fn link(&self, base: &str, repo: &str, oid: &str, href: &str) -> Result<String, String> {
        let url = parse(href).ok_or_else(|| {
            "the cache cannot serve this object: the server's download URL is not one it can \
             fetch"
                .to_owned()
        })?;
        let host = url.host();
        if !self.lfs_host_allowed(&host) {
            return Err(format!(
                "the cache cannot serve this object: the server sends its download to {host}, \
                 which is not in this cache's lfs_hosts"
            ));
        }
        let mut link = format!(
            "{base}{repo}{LFS}{OBJECTS}{oid}/{}/{}{}",
            url.scheme, url.authority, url.path
        );
        if let Some(query) = url.query {
            link.push('?');
            link.push_str(query);
        }
        Ok(link)
    }

    /// Rewrites one object of a batch answer: its download names the cache, or it becomes an
    /// object error saying why it cannot.
    fn rewrite_object(&self, base: &str, repo: &str, object: &mut Map<String, Value>) {
        let oid = object
            .get("oid")
            .and_then(Value::as_str)
            .filter(|oid| is_oid(oid))
            .map(str::to_owned);
        let Some(download) = object
            .get_mut("actions")
            .and_then(|actions| actions.get_mut("download"))
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let header = download
            .get("header")
            .is_some_and(|header| header.as_object().is_none_or(|fields| !fields.is_empty()));
        let href = download.get("href").and_then(Value::as_str);
        let link = match (oid, href) {
            _ if header => Err(
                "the cache cannot serve this object: the server's download needs header fields"
                    .to_owned(),
            ),
            (Some(oid), Some(href)) => self.link(base, repo, &oid, href),
            _ => Err(
                "the cache cannot serve this object: the server's answer names no sha256 \
                      oid or download URL"
                    .to_owned(),
            ),
        };
        match link {
            Ok(link) => {
                download.insert("href".to_owned(), link.into());
                download.remove("header");
                // `expires_in` counts from when the answer is received, and a cached answer is
                // served later; `expires_at` stays true.
                if download.contains_key("expires_at") {
                    download.remove("expires_in");
                }
                // The cache's link needs no credentials: git-lfs asks for none.
                object.insert("authenticated".to_owned(), true.into());
            }
            Err(message) => {
                object.remove("actions");
                object.remove("authenticated");
                object.insert(
                    "error".to_owned(),
                    json!({ "code": UNSERVABLE, "message": message }),
                );
            }
        }
    }

    /// Rewrites a batch answer so its downloads name the cache.
    pub(crate) fn rewrite_batch(&self, request: &Request, document: &Document) -> Result<Document> {
        let Some((repo, _)) = split(&request.path) else {
            return Err(Error::Invalid(
                "only a Git LFS batch answer is rewritten".to_owned(),
            ));
        };
        let mut answer: Map<String, Value> =
            serde_json::from_slice(&document.body).map_err(|error| {
                Error::Invalid(format!(
                    "the Git LFS batch answer is not a JSON object: {error}"
                ))
            })?;
        if let Some(transfer) = answer.get("transfer")
            && transfer.as_str() != Some("basic")
        {
            return Err(Error::Invalid(format!(
                "the Git LFS batch answer chose the transfer {transfer}, not basic"
            )));
        }
        if let Some(algo) = answer.get("hash_algo")
            && algo.as_str() != Some("sha256")
        {
            return Err(Error::Invalid(format!(
                "the Git LFS batch answer is in the hash algorithm {algo}, not sha256"
            )));
        }
        let Some(objects) = answer.get_mut("objects").and_then(Value::as_array_mut) else {
            return Err(Error::Invalid(
                "the Git LFS batch answer has no objects".to_owned(),
            ));
        };
        for object in objects {
            if let Some(object) = object.as_object_mut() {
                self.rewrite_object(&request.base_url, repo, object);
            }
        }
        let body = serde_json::to_vec(&answer).map_err(|error| Error::Other(Box::new(error)))?;
        let mut headers = Headers::new();
        headers.append(
            "content-type",
            document.headers.get("content-type").unwrap_or(MEDIA_TYPE),
        );
        Ok(Document {
            headers,
            body: body.into(),
        })
    }
}

/// The batch API's error body, for an error the core answers below `info/lfs/`.
pub(crate) fn error_document(message: &str) -> Document {
    let mut headers = Headers::new();
    headers.append("content-type", MEDIA_TYPE);
    Document {
        headers,
        body: json!({ "message": message }).to_string().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Url, parse, split};

    #[test]
    fn splits_at_the_first_info_lfs() {
        assert_eq!(
            split("/o/r.git/info/lfs/objects/batch"),
            Some(("/o/r.git", "objects/batch"))
        );
        assert_eq!(
            split("/o/r.git/info/lfs/objects/ab/https/h/x.git/info/lfs/objects/ab"),
            Some(("/o/r.git", "objects/ab/https/h/x.git/info/lfs/objects/ab"))
        );
        assert_eq!(split("/o/r.git/info/refs"), None);
    }

    #[test]
    fn parses_storage_urls_and_refuses_what_it_would_not_fetch() {
        assert_eq!(
            parse("https://cdn.example.org:8443/a/b%20c?x=1&y=%3B#frag"),
            Some(Url {
                scheme: "https",
                authority: "cdn.example.org:8443",
                path: "/a/b%20c",
                query: Some("x=1&y=%3B"),
            })
        );
        assert_eq!(parse("http://h").unwrap().path, "/");
        let ipv6 = parse("http://[2001:db8::5]:8080/lfs/x").unwrap();
        assert_eq!(ipv6.authority, "[2001:db8::5]:8080");
        assert_eq!(ipv6.host(), "[2001:db8::5]");
        for bad in [
            "ftp://h/x",
            "https:///x",
            "https://user:pw@h/x",
            "https://[::1/x",
            "https://[::1]x/x",
            "https://[fe80::1%25eth0]/x",
            "https://h/a/../b",
            "https://h/a b",
            "https://h/a\\b",
            "https://h/x?a b",
            "/relative",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }
}
