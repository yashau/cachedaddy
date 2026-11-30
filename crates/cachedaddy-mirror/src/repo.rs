//! A repository's place below the cache, its upstream mirrors, and which repository a request is
//! for.

use std::collections::BTreeSet;

use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A repository's path below the cache: `/`, or segments of letters, digits and `-._~+`.
/// Kept without a trailing `/`, `/` as the empty path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoPath {
    text: String,
    segments: Vec<String>,
}

impl RepoPath {
    /// Checks a repository path.
    ///
    /// # Errors
    ///
    /// A message saying what is wrong with it.
    pub fn new(text: &str) -> Result<Self, String> {
        let rest = text
            .strip_prefix('/')
            .ok_or_else(|| format!("repository path {text:?} must start with /"))?;
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.is_empty() {
            return Ok(Self {
                text: String::new(),
                segments: Vec::new(),
            });
        }
        let segments: Vec<String> = rest.split('/').map(str::to_owned).collect();
        let valid = |s: &String| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~+".contains(&b))
        };
        if !segments.iter().all(valid) {
            return Err(format!(
                "repository path {text:?}: segments of letters, digits and -._~+ only"
            ));
        }
        Ok(Self {
            text: format!("/{rest}"),
            segments,
        })
    }

    /// The path, `""` for the cache's root.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Its segments.
    #[must_use]
    pub fn segments(&self) -> &[String] {
        &self.segments
    }
}

impl Serialize for RepoPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(if self.text.is_empty() {
            "/"
        } else {
            &self.text
        })
    }
}

impl<'de> Deserialize<'de> for RepoPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).map_err(de::Error::custom)
    }
}

/// A repository's upstream root: `http` or `https`, a host, an optional path; no query, fragment
/// or credentials (those go in the cache's `fetch.headers`). Kept without a trailing `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    base: String,
    host: String,
    port: Option<u16>,
    segments: Vec<String>,
}

impl Upstream {
    /// Checks and normalises a base URL.
    ///
    /// # Errors
    ///
    /// A message saying what is wrong with it.
    pub fn new(text: &str) -> Result<Self, String> {
        let fail = |why: &str| Err(format!("upstream {text:?}: {why}"));
        let Ok(uri) = text.parse::<http::Uri>() else {
            return fail("not a URL");
        };
        let default = match uri.scheme_str() {
            Some("http") => 80,
            Some("https") => 443,
            _ => return fail("must be an http:// or https:// URL"),
        };
        let Some(authority) = uri.authority() else {
            return fail("has no host");
        };
        if authority.as_str().contains('@') {
            return fail("must not hold credentials; put them in fetch.headers");
        }
        if authority.host().is_empty() {
            return fail("has no host");
        }
        if uri.query().is_some() || text.contains('#') {
            return fail("must not have a query or fragment");
        }
        let segments = uri
            .path()
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        Ok(Self {
            base: text.trim_end_matches('/').to_owned(),
            host: authority.host().to_ascii_lowercase(),
            port: authority.port_u16().filter(|&port| port != default),
            segments,
        })
    }

    /// The base URL, without a trailing `/`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.base
    }

    /// Whether a request's authority (`host[:port]`, from its base URL with `scheme`) names this
    /// upstream's host and port, either scheme's default port written or not.
    #[must_use]
    pub fn is_host(&self, authority: &str, scheme_default: u16) -> bool {
        let Ok(authority) = authority.parse::<http::uri::Authority>() else {
            return false;
        };
        let port = authority.port_u16().filter(|&port| port != scheme_default);
        authority.host().eq_ignore_ascii_case(&self.host) && port == self.port
    }

    /// The segments of its path.
    #[must_use]
    pub fn segments(&self) -> &[String] {
        &self.segments
    }
}

/// One upstream or an ordered list of mirrors; written as a string or a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstreams(pub Vec<Upstream>);

impl Serialize for Upstreams {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => serializer.serialize_str(one.as_str()),
            all => serializer.collect_seq(all.iter().map(Upstream::as_str)),
        }
    }
}

impl<'de> Deserialize<'de> for Upstreams {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Given {
            One(String),
            Many(Vec<String>),
        }
        let texts = match Given::deserialize(deserializer)? {
            Given::One(text) => vec![text],
            Given::Many(texts) => texts,
        };
        if texts.is_empty() {
            return Err(de::Error::custom("upstream: give at least one URL"));
        }
        texts
            .iter()
            .map(|text| Upstream::new(text))
            .collect::<Result<_, _>>()
            .map(Self)
            .map_err(de::Error::custom)
    }
}

/// A repository served below the cache: its path there and its upstream mirrors.
pub trait Mirrored {
    /// Where it is served below the cache.
    fn path(&self) -> &RepoPath;
    /// Its upstream root and mirrors, in order.
    fn upstreams(&self) -> &Upstreams;
}

/// Checks a cache's repositories: at least one, each path once. `kind` names the cache type in
/// the message (`an apt cache`).
///
/// # Errors
///
/// A message saying what is wrong.
pub fn check<R: Mirrored>(kind: &str, repositories: &[R]) -> Result<(), String> {
    if repositories.is_empty() {
        return Err(format!(
            "{kind} needs at least one [[cache.repository]] (path and upstream)"
        ));
    }
    let mut seen = BTreeSet::new();
    for repository in repositories {
        if !seen.insert(repository.path().as_str()) {
            return Err(format!(
                "repository path {:?} is configured twice",
                repository.path().as_str()
            ));
        }
    }
    Ok(())
}

/// The repository a request is for, and the segments below it. A request naming one of the
/// upstreams' hosts (a proxy request, or a name pointed at the cache) is matched against those
/// upstreams' paths and nothing else; any other against the repositories' own paths. The
/// longest match wins.
pub fn find<'r, 'a, R: Mirrored>(
    repositories: &'r [R],
    base_url: &str,
    segments: &'a [String],
) -> Option<(&'r R, &'a [String])> {
    if let Some(found) = proxied(repositories, base_url, segments) {
        return found;
    }
    repositories
        .iter()
        .filter(|repository| segments.starts_with(repository.path().segments()))
        .max_by_key(|repository| repository.path().segments().len())
        .map(|repository| (repository, &segments[repository.path().segments().len()..]))
}

/// `Some` if the base URL is one of the upstreams' hosts: then the match by that upstream's
/// path, if any.
#[expect(
    clippy::option_option,
    reason = "not a proxy request, or a proxy request's match"
)]
fn proxied<'r, 'a, R: Mirrored>(
    repositories: &'r [R],
    base_url: &str,
    segments: &'a [String],
) -> Option<Option<(&'r R, &'a [String])>> {
    let (default, rest) = if let Some(rest) = base_url.strip_prefix("https://") {
        (443, rest)
    } else {
        (80, base_url.strip_prefix("http://")?)
    };
    // A cache below a path prefix is reached by its own name, never as a proxy.
    if rest.contains('/') {
        return None;
    }
    let mut named = false;
    let mut best: Option<(&R, usize)> = None;
    for repository in repositories {
        for upstream in &repository.upstreams().0 {
            if !upstream.is_host(rest, default) {
                continue;
            }
            named = true;
            let len = upstream.segments().len();
            if segments.starts_with(upstream.segments()) && best.is_none_or(|(_, l)| len > l) {
                best = Some((repository, len));
            }
        }
    }
    named.then(|| best.map(|(repository, len)| (repository, &segments[len..])))
}

#[cfg(test)]
mod tests {
    use super::{Mirrored, RepoPath, Upstream, Upstreams, check, find};

    #[derive(Debug)]
    struct Repo(RepoPath, Upstreams);

    impl Mirrored for Repo {
        fn path(&self) -> &RepoPath {
            &self.0
        }
        fn upstreams(&self) -> &Upstreams {
            &self.1
        }
    }

    fn repo(path: &str, upstreams: &[&str]) -> Repo {
        Repo(
            RepoPath::new(path).unwrap(),
            Upstreams(
                upstreams
                    .iter()
                    .map(|u| Upstream::new(u).unwrap())
                    .collect(),
            ),
        )
    }

    fn segments(path: &str) -> Vec<String> {
        path.split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn an_upstream_names_its_host_with_or_without_default_ports() {
        let ubuntu = Upstream::new("http://Archive.Ubuntu.com/ubuntu").unwrap();
        assert!(ubuntu.is_host("archive.ubuntu.com", 80));
        assert!(ubuntu.is_host("ARCHIVE.ubuntu.com:80", 80));
        assert!(!ubuntu.is_host("archive.ubuntu.com:8080", 80));
        assert!(!ubuntu.is_host("security.ubuntu.com", 80));
        let secure = Upstream::new("https://deb.example.org:8443/x").unwrap();
        assert!(secure.is_host("deb.example.org:8443", 80));
        assert!(!secure.is_host("deb.example.org", 80));
        assert_eq!(secure.segments(), ["x"]);
    }

    #[test]
    fn bad_paths_and_upstreams_are_refused() {
        for text in ["ubuntu", "/ub untu", "/a/../b", "/a//b"] {
            assert!(RepoPath::new(text).is_err(), "{text}");
        }
        assert_eq!(RepoPath::new("/").unwrap().as_str(), "");
        assert_eq!(RepoPath::new("/a/b/").unwrap().as_str(), "/a/b");
        for text in [
            "x.test/u",
            "ftp://x.test/u",
            "http://me:pw@x.test/u",
            "http://x.test/u?a=1",
            "http://x.test/u#a",
        ] {
            assert!(Upstream::new(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_longest_repository_path_wins_and_proxy_requests_match_upstream_paths() {
        let repositories = [
            repo("/", &["http://root.test"]),
            repo("/fedora", &["http://mirror.test/pub/fedora/linux"]),
            repo("/fedora/epel", &["http://mirror.test/pub/epel"]),
        ];
        let path = segments("/fedora/epel/10/x");
        let (found, rest) = find(&repositories, "http://cache.test", &path).unwrap();
        assert_eq!(found.path().as_str(), "/fedora/epel");
        assert_eq!(rest, ["10", "x"]);
        let path = segments("/other/x");
        let (found, _) = find(&repositories, "http://cache.test", &path).unwrap();
        assert_eq!(found.path().as_str(), "");
        let path = segments("/pub/epel/10/x");
        let (found, rest) = find(&repositories, "http://mirror.test", &path).unwrap();
        assert_eq!(found.path().as_str(), "/fedora/epel");
        assert_eq!(rest, ["10", "x"]);
        let path = segments("/elsewhere/x");
        assert!(find(&repositories, "http://mirror.test", &path).is_none());
        // Below a path prefix, never a proxy.
        let path = segments("/pub/epel/x");
        let (found, _) = find(&repositories, "http://mirror.test/prefix", &path).unwrap();
        assert_eq!(found.path().as_str(), "");
    }

    #[test]
    fn repositories_must_be_given_each_once() {
        assert!(check::<Repo>("an rpm cache", &[]).is_err());
        let twice = [
            repo("/a", &["http://x.test"]),
            repo("/a/", &["http://y.test"]),
        ];
        assert!(check("an rpm cache", &twice).is_err());
        assert!(check("an rpm cache", &twice[..1]).is_ok());
    }
}
