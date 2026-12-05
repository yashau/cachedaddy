//! The paths a `composer` cache serves, and where a dist mirror request's archive comes from.
//!
//! `packages.json` names the cache as the repository's preferred dist mirror, so Composer asks
//! the cache for every archive first, at
//!
//! ```text
//! <base>/dists/<vendor>/<name>/<version>/<reference>.<type>
//! ```
//!
//! (`<base>/dists/%package%/%version%/%reference%.%type%`, filled by Composer's
//! `ComposerMirror::processUrl`: the normalized version, hashed with MD5 when it holds a `/`;
//! the dist reference, hashed with MD5 unless it is lowercase hex). The request does not say
//! where the archive is: that is the `dist.url` of the version with that reference in the
//! package's metadata, `/p2/<vendor>/<name>.json`, or `~dev.json` for a dev version, which the
//! request is planned from ([`cachedaddy_api::Class::Dependent`]). Its origin ([`origin`]) is
//! one of:
//!
//! - a GitHub archive by commit, Packagist's `api.github.com/repos/<owner>/<repo>/zipball/
//!   <commit>`, fetched from `codeload.github.com/<owner>/<repo>/legacy.zip/<commit>` (where
//!   the API redirects), so no request counts against GitHub's API rate limit;
//! - an archive on one of the configured `dist_hosts`, verified against the metadata's `shasum`
//!   when it gives one.
//!
//! The keys leave out the package and the version, so packages built from one repository share
//! their archives.
//!
//! A lock written through another mirror whose template has no version
//! (`<base>/dists/%package%/%reference%.%type%`) asks for
//!
//! ```text
//! <base>/dists/<vendor>/<name>/<reference>.<type>
//! ```
//!
//! ([`Unversioned`]), which is served as the dist mirror request with the version the metadata
//! gives that reference. The two shapes cannot be taken for each other: neither a package name's
//! two segments nor a version (hashed when it holds a `/`) holds a `/`, so one has three
//! segments below `/dists/` and the other four.

use std::fmt::Write as _;

use cachedaddy_api::{Error, Result};
use md5::{Digest as _, Md5};

/// The longest package name taken (Packagist's names are far shorter).
const MAX_NAME: usize = 256;

/// The longest version segment taken: a branch name can be long, a hashed one is 32.
const MAX_VERSION: usize = 256;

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
    },
    /// `/lists/<list>/<file>.json`: a filter list's file (Packagist's malware summary).
    List,
    /// A dist mirror request.
    Mirror(Mirror<'a>),
    /// A dist mirror request without a version.
    Unversioned(Unversioned<'a>),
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

/// A dist mirror request, read back from its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mirror<'a> {
    /// `<vendor>/<name>`.
    pub package: &'a str,
    /// The normalized version, or its MD5.
    pub version: &'a str,
    /// The dist reference: lowercase hex.
    pub reference: &'a str,
    /// The dist type (`zip`, `tar`...).
    pub kind: &'a str,
}

impl Mirror<'_> {
    /// The metadata file the version is in: `~dev.json` for a dev version (a branch), which
    /// Packagist keeps apart from tagged releases. Composer's normalized dev versions start
    /// with `dev-` or end with `-dev` (composer/semver's `VersionParser::parseStability`); only
    /// a branch name holds a `/`, so a version Composer hashed (32 hex digits, no dot) is one.
    pub fn metadata(&self) -> String {
        let version = self.version;
        let hashed = version.len() == 32 && version.bytes().all(|b| b.is_ascii_hexdigit());
        let dev = version.starts_with("dev-")
            || version
                .strip_suffix("dev")
                .is_some_and(|rest| rest.ends_with(['-', '.']))
            || hashed;
        format!(
            "/p2/{}{}",
            self.package,
            if dev { "~dev.json" } else { ".json" }
        )
    }
}

/// A dist mirror request without a version, read back from its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unversioned<'a> {
    /// `<vendor>/<name>`.
    pub package: &'a str,
    /// The dist reference: lowercase hex.
    pub reference: &'a str,
    /// The dist type (`zip`, `tar`...).
    pub kind: &'a str,
}

impl Unversioned<'_> {
    /// The package's metadata of tagged releases, looked in first.
    pub fn metadata(&self) -> String {
        format!("/p2/{}.json", self.package)
    }

    /// Its dev versions (branches), looked in next.
    pub fn dev_metadata(&self) -> String {
        format!("/p2/{}~dev.json", self.package)
    }

    /// The dist mirror request it is served as, for the version `normalized` (its
    /// `version_normalized`), filled in as Composer fills `%version%`: its MD5 when it holds a
    /// `/`. `None` for a version no dist mirror request can name.
    pub fn with_version(&self, normalized: &str) -> Option<String> {
        let version = if normalized.contains('/') {
            Md5::digest(normalized.as_bytes()).iter().fold(
                String::with_capacity(32),
                |mut hex, byte| {
                    let _ = write!(hex, "{byte:02x}");
                    hex
                },
            )
        } else {
            normalized.to_owned()
        };
        let path = format!(
            "/dists/{}/{version}/{}.{}",
            self.package, self.reference, self.kind
        );
        matches!(target(&path), Ok(Target::Mirror(_))).then_some(path)
    }
}

/// What `path` names.
///
/// # Errors
///
/// [`Error::NotFound`] for a path of no shape the cache serves.
pub fn target(path: &str) -> Result<Target<'_>> {
    if path == "/packages.json" {
        return Ok(Target::Root);
    }
    if let Some(file) = path.strip_prefix("/p2/") {
        let name = file
            .strip_suffix("~dev.json")
            .or_else(|| file.strip_suffix(".json"))
            .ok_or(Error::NotFound)?;
        if !package_name(name) {
            return Err(Error::NotFound);
        }
        return Ok(Target::Metadata { name });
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
        return dist(rest).ok_or(Error::NotFound);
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

/// `<vendor>/<name>/<version>/<reference>.<type>`, or `<vendor>/<name>/<reference>.<type>`.
fn dist(rest: &str) -> Option<Target<'_>> {
    let segments: Vec<&str> = rest.split('/').collect();
    let (vendor, name, version, file) = match segments[..] {
        [vendor, name, version, file] => (vendor, name, Some(version), file),
        [vendor, name, file] => (vendor, name, None, file),
        _ => return None,
    };
    let package = &rest[..vendor.len() + 1 + name.len()];
    let (reference, kind) = file.rsplit_once('.')?;
    let version_ok = version.is_none_or(|version| {
        !version.is_empty()
            && version.len() <= MAX_VERSION
            && version != "."
            && version != ".."
            && visible(version)
    });
    let reference_ok = (1..=128).contains(&reference.len())
        && reference
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let kind_ok = (1..=16).contains(&kind.len())
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if !(package_name(package) && version_ok && reference_ok && kind_ok) {
        return None;
    }
    Some(match version {
        Some(version) => Target::Mirror(Mirror {
            package,
            version,
            reference,
            kind,
        }),
        None => Target::Unversioned(Unversioned {
            package,
            reference,
            kind,
        }),
    })
}

/// Where an archive at a version's `dist.url` is fetched from, and its key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// The upstream URL.
    pub url: String,
    /// The cache key.
    pub key: String,
}

/// The origin of the archive at `url` (a version's `dist.url`, with its `shasum`), or `None`
/// when the cache does not serve it: another host, or a URL it would refuse.
///
/// ```text
/// /dists/github/<owner>/<repo>/<commit>                 <codeload>/<owner>/<repo>/legacy.zip/<commit>
/// /dists/url/<sha1 | ->/<scheme>/<authority><path>[?q]  the URL, on one of dist_hosts
/// ```
///
/// A GitHub key is lowercase (GitHub's names are case-insensitive). A `dist_hosts` key holds
/// the SHA-1 the archive is verified against, so a wrong one can only fail its own fetch.
pub fn origin(
    url: &str,
    shasum: Option<&str>,
    codeload: &str,
    allowed: impl Fn(&str) -> bool,
) -> Option<Origin> {
    if let Some(rest) = url.strip_prefix("https://api.github.com/repos/") {
        let segments: Vec<&str> = rest.split('/').collect();
        let [owner, repo, "zipball", commit] = segments[..] else {
            return None;
        };
        if !github_name(owner) || !github_name(repo) || !commit_hash(commit) {
            return None;
        }
        let commit = commit.to_ascii_lowercase();
        return Some(Origin {
            url: format!("{codeload}/{owner}/{repo}/legacy.zip/{commit}"),
            key: format!(
                "/dists/github/{}/{}/{commit}",
                owner.to_ascii_lowercase(),
                repo.to_ascii_lowercase()
            ),
        });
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
    if !path.starts_with('/') || path.len() < 2 || !visible(path) {
        return None;
    }
    if query.is_some_and(|query| !visible(query)) {
        return None;
    }
    let sha1 = shasum
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .map_or_else(|| "-".to_owned(), str::to_ascii_lowercase);
    Some(Origin {
        url: format!("{scheme}://{authority}{target}"),
        key: format!("/dists/url/{sha1}/{scheme}/{authority}{target}"),
    })
}

/// The SHA-1 a `dist_hosts` archive's key names, if any, in lowercase hex.
pub fn key_sha1(key: &str) -> Option<&str> {
    let sha1 = key.strip_prefix("/dists/url/")?.split('/').next()?;
    (sha1.len() == 40).then_some(sha1)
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

/// Visible ASCII: what a URL may hold unescaped.
fn visible(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_graphic())
}
