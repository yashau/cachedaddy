//! The paths a `composer` cache serves, and the cache's own URLs for dist archives.
//!
//! A dist archive is served at one of two shapes, each naming its origin, so a request is
//! planned with no lookup (the protocol does no I/O):
//!
//! ```text
//! <base>/dists/<vendor>/<name>/github/<owner>/<repo>/<commit>.zip
//! <base>/dists/<vendor>/<name>/url/<sha1 | ->/<scheme>/<authority><path>[?<query>]
//! ```
//!
//! The first is a GitHub archive by commit, Packagist's `api.github.com/repos/<owner>/<repo>/
//! zipball/<commit>`, fetched from `codeload.github.com/<owner>/<repo>/legacy.zip/<commit>`
//! (where the API redirects), so no request counts against GitHub's API rate limit. The second
//! is an archive on one of the configured `dist_hosts`, with the `shasum` the metadata gave (or
//! `-`). The package name is there for the stats group; the key leaves it out, so packages built
//! from one repository share their archives.

use cachedaddy_api::{Error, Result};

/// The longest package name taken (Packagist's names are far shorter).
const MAX_NAME: usize = 256;

/// What a request below the cache's prefix names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target<'a> {
    /// `packages.json`.
    Root,
    /// `/p2/<vendor>/<name>.json`, or its dev versions (`~dev.json`): the package's name, as
    /// requested (Composer asks in lowercase).
    Metadata {
        /// `<vendor>/<name>`.
        name: &'a str,
        /// Whether it is the `~dev` file.
        dev: bool,
    },
    /// `/lists/<list>/<file>.json`: a filter list's file (Packagist's malware summary).
    List,
    /// A dist archive.
    Dist(Dist),
    /// One of the API's online endpoints.
    Online(Online),
}

/// The API's endpoints a client reaches through the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Online {
    /// `/search.json`: `composer search`.
    Search,
    /// `/packages/list.json`: `composer show --all` and name completion.
    List,
    /// `/providers/<vendor>/<name>.json`: the packages providing a name.
    Providers,
    /// `/downloads/`: Composer's install notifications (`POST`).
    Downloads,
    /// `/api/security-advisories/`: `composer audit` (`POST`, or `GET` with a query).
    Advisories,
}

impl Online {
    /// The path below the API, which is also the path below the cache.
    pub const fn path(self) -> &'static str {
        match self {
            Self::Search => "/search.json",
            Self::List => "/packages/list.json",
            Self::Providers => "/providers/",
            Self::Downloads => "/downloads/",
            Self::Advisories => "/api/security-advisories/",
        }
    }
}

/// A dist archive request, read back from its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dist {
    /// The package, for the stats group.
    pub package: String,
    /// The upstream URL.
    pub url: String,
    /// The cache key.
    pub key: String,
    /// The SHA-1 the metadata's `shasum` gave, if any, in lowercase hex.
    pub sha1: Option<String>,
}

/// What `path` (with `query`) names.
///
/// # Errors
///
/// [`Error::NotFound`] for a path of no shape the cache serves, or a dist host not in
/// `allowed`; [`Error::Invalid`] for a dist path the cache will not send upstream.
pub fn target<'a>(
    path: &'a str,
    query: Option<&str>,
    codeload: &str,
    allowed: impl Fn(&str) -> bool,
) -> Result<Target<'a>> {
    if path == "/packages.json" {
        return Ok(Target::Root);
    }
    if let Some(file) = path.strip_prefix("/p2/") {
        let (name, dev) = match file.strip_suffix("~dev.json") {
            Some(name) => (name, true),
            None => (file.strip_suffix(".json").ok_or(Error::NotFound)?, false),
        };
        if !package_name(name) {
            return Err(Error::NotFound);
        }
        return Ok(Target::Metadata { name, dev });
    }
    if let Some(file) = path.strip_prefix("/lists/") {
        let ok = file.strip_suffix(".json").is_some_and(|stem| {
            let mut parts = stem.split('/');
            parts.clone().count() == 2 && parts.all(segment)
        });
        return if ok {
            Ok(Target::List)
        } else {
            Err(Error::NotFound)
        };
    }
    if let Some(rest) = path.strip_prefix("/dists/") {
        return dist(rest, query, codeload, allowed).map(Target::Dist);
    }
    if let Some(file) = path.strip_prefix(Online::Providers.path()) {
        let name = file.strip_suffix(".json").ok_or(Error::NotFound)?;
        return if package_name(name) {
            Ok(Target::Online(Online::Providers))
        } else {
            Err(Error::NotFound)
        };
    }
    for online in [
        Online::Search,
        Online::List,
        Online::Downloads,
        Online::Advisories,
    ] {
        if path == online.path() {
            return Ok(Target::Online(online));
        }
    }
    Err(Error::NotFound)
}

/// `<vendor>/<name>/github/...` or `<vendor>/<name>/url/...`.
fn dist(
    rest: &str,
    query: Option<&str>,
    codeload: &str,
    allowed: impl Fn(&str) -> bool,
) -> Result<Dist> {
    let mut parts = rest.splitn(4, '/');
    let (Some(vendor), Some(name), Some(kind), Some(tail)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Error::NotFound);
    };
    let package = format!("{vendor}/{name}");
    if !package_name(&package) {
        return Err(Error::NotFound);
    }
    match kind {
        "github" => {
            let segments: Vec<&str> = tail.split('/').collect();
            let [owner, repo, file] = segments[..] else {
                return Err(Error::NotFound);
            };
            let commit = file.strip_suffix(".zip").ok_or(Error::NotFound)?;
            if !github_name(owner) || !github_name(repo) || !commit_hash(commit) {
                return Err(Error::NotFound);
            }
            let commit = commit.to_ascii_lowercase();
            Ok(Dist {
                package,
                url: format!("{codeload}/{owner}/{repo}/legacy.zip/{commit}"),
                key: format!(
                    "/dists/github/{}/{}/{commit}",
                    owner.to_ascii_lowercase(),
                    repo.to_ascii_lowercase()
                ),
                sha1: None,
            })
        }
        "url" => {
            let mut parts = tail.splitn(4, '/');
            let (Some(sha1), Some(scheme), Some(authority), Some(below)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return Err(Error::NotFound);
            };
            // A client may quote a port's `:`.
            let authority = authority.to_ascii_lowercase().replace("%3a", ":");
            if !matches!(scheme, "http" | "https") || !allowed(&authority) {
                return Err(Error::NotFound);
            }
            let sha1 = if sha1 == "-" {
                None
            } else if sha1.len() == 40 && sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
                Some(sha1.to_ascii_lowercase())
            } else {
                return Err(Error::NotFound);
            };
            let path = format!("/{below}");
            check_path(&path)?;
            let query = query.filter(|query| !query.is_empty());
            if query.is_some_and(|query| !visible(query)) {
                return Err(Error::Invalid(
                    "the query has a character a URL may not hold".to_owned(),
                ));
            }
            let target = match query {
                Some(query) => format!("{path}?{query}"),
                None => path,
            };
            let digest = sha1.as_deref().unwrap_or("-");
            Ok(Dist {
                package,
                url: format!("{scheme}://{authority}{target}"),
                key: format!("/dists/url/{digest}/{scheme}/{authority}{target}"),
                sha1,
            })
        }
        _ => Err(Error::NotFound),
    }
}

/// The cache's URL for a dist at `url` of `package`, with the metadata's `shasum`; `None` when
/// the cache does not serve it (another host, a URL it would refuse), so the dist keeps its own.
pub fn link(
    base: &str,
    package: &str,
    url: &str,
    shasum: Option<&str>,
    allowed: impl Fn(&str) -> bool,
) -> Option<String> {
    if !package_name(package) {
        return None;
    }
    if let Some(rest) = url.strip_prefix("https://api.github.com/repos/") {
        let segments: Vec<&str> = rest.split('/').collect();
        if let [owner, repo, "zipball", commit] = segments[..]
            && github_name(owner)
            && github_name(repo)
            && commit_hash(commit)
        {
            return Some(format!(
                "{base}/dists/{package}/github/{owner}/{repo}/{commit}.zip"
            ));
        }
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    if !matches!(scheme, "http" | "https") || url.contains('#') {
        return None;
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = rest[..end].to_ascii_lowercase();
    if authority.contains('@') || !allowed(&authority) {
        return None;
    }
    let target = &rest[end..];
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    if !path.starts_with('/') || path.len() < 2 || check_path(path).is_err() {
        return None;
    }
    if query.is_some_and(|query| !visible(query)) {
        return None;
    }
    let sha1 = shasum
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .map_or_else(|| "-".to_owned(), str::to_ascii_lowercase);
    Some(format!(
        "{base}/dists/{package}/url/{sha1}/{scheme}/{authority}{target}"
    ))
}

/// A Composer package name: `<vendor>/<name>`, each lowercase letters and digits, with `_`,
/// `.` and `-` between them (Composer's schema), at most 256 characters.
pub fn package_name(name: &str) -> bool {
    name.len() <= MAX_NAME
        && name
            .split_once('/')
            .is_some_and(|(vendor, project)| segment(vendor) && segment(project))
}

/// A lowercase name segment that starts and ends with a letter or digit.
fn segment(text: &str) -> bool {
    let ends = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    ends(text.as_bytes().first())
        && ends(text.as_bytes().last())
        && text.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

/// A GitHub owner or repository name: letters, digits, `_`, `.` and `-`, never `.` or `..`.
fn github_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 100
        && text != "."
        && text != ".."
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A full git commit hash, SHA-1 (40 hex) or SHA-256 (64 hex).
fn commit_hash(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Refuses a path the cache will not send upstream as given: a `.` or `..` segment, plain or
/// encoded; an encoded `/`, `\` or NUL; a raw `\`; a `%` without two hex digits; anything but
/// visible ASCII.
fn check_path(path: &str) -> Result<()> {
    let invalid = |why: &str| Err(Error::Invalid(format!("the dist path {why}")));
    if !visible(path) {
        return invalid("has a character a URL may not hold");
    }
    if path.contains('\\') {
        return invalid("has a \\");
    }
    let bytes = path.as_bytes();
    for (i, _) in path.match_indices('%') {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match hex {
            None => return invalid("has a % not followed by two hex digits"),
            Some(b'/' | b'\\' | 0) => return invalid("has an encoded /, \\ or NUL"),
            Some(_) => {}
        }
    }
    for segment in path.split('/') {
        let decoded = segment.replace("%2e", ".").replace("%2E", ".");
        if decoded == "." || decoded == ".." {
            return invalid("has a . or .. segment");
        }
    }
    Ok(())
}

/// Visible ASCII: what a URL may hold unescaped.
fn visible(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_graphic())
}
