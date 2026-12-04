//! The paths a hosted pub repository answers (the repository spec v2), and what a package's name
//! and a version may hold.

use cachedaddy_api::{Error, Result};

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target<'a> {
    /// `/api/packages/<package>`: every version of a package, with each archive's URL and
    /// SHA-256 (*List all versions of a package*).
    Listing(&'a str),
    /// `/api/packages/<package>/advisories`: the security advisories that affect a package
    /// (*List security advisories for a package*).
    Advisories(&'a str),
    /// `/api/packages/<package>/versions/<version>`: one version's document, for clients older
    /// than Dart 2.8 (*(Deprecated) Inspect a specific version of a package*).
    Version(Archive<'a>),
    /// `/packages/<package>/versions/<version>.tar.gz`: a version's archive (*(Deprecated)
    /// Download a specific version of a package*), the URL the cache's listings give, with the
    /// archive's SHA-256 as `?sha256=<hex>` when the listing names one.
    Archive(Archive<'a>),
}

/// One version of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Archive<'a> {
    /// The package's name.
    pub name: &'a str,
    /// The version, `+` decoded from `%2B`.
    pub version: String,
    /// The archive's SHA-256 in lowercase hex, when the request names it.
    pub sha256: Option<String>,
}

impl Archive<'_> {
    /// The path of the archive's listing.
    pub(crate) fn listing(&self) -> String {
        format!("/api/packages/{}", self.name)
    }
}

/// The longest name or version taken; the cache's own bound, so a key stays small.
const MAX_LEN: usize = 128;

/// Whether `name` is a package's name as the `dart pub` client allows it: dot-separated Dart
/// identifiers (`[a-zA-Z_]\w*`), dots being for private repositories (pub.dev publishes none).
/// One path segment, never `.` or `..`.
pub(crate) fn name(name: &str) -> bool {
    name.len() <= MAX_LEN
        && name.split('.').all(|part| {
            let mut bytes = part.bytes();
            bytes
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

/// Whether `version` may be a version: a semantic version's characters (digits, letters, `.`,
/// `-` for a pre-release and `+` for build metadata), starting with a digit. One path segment.
pub(crate) fn version(version: &str) -> bool {
    version.len() <= MAX_LEN
        && version.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// A version as it goes in a URL's path: `+` as `%2B`, as pub.dev writes its own archive URLs.
pub(crate) fn encoded(version: &str) -> String {
    version.replace('+', "%2B")
}

/// A version from a path segment: `%2B` (either case) decoded to `+`; any other escape refused.
fn decoded(segment: &str) -> Option<String> {
    let text = segment.replace("%2B", "+").replace("%2b", "+");
    version(&text).then_some(text)
}

/// The SHA-256 a query names: exactly `sha256=<64 hex digits>`, lowercased.
fn sha256(query: Option<&str>) -> Option<String> {
    let hex = query?.strip_prefix("sha256=")?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

/// The target of a path (and query) below the cache's prefix.
///
/// # Errors
///
/// [`Error::NotFound`] for anything a pub repository does not serve here (publishing among
/// them: `/api/packages/versions/new` is no package's path).
pub(crate) fn target<'a>(path: &'a str, query: Option<&str>) -> Result<Target<'a>> {
    let found = if let Some(rest) = path.strip_prefix("/api/packages/") {
        api(rest)
    } else if let Some(rest) = path.strip_prefix("/packages/") {
        archive(rest, query)
    } else {
        None
    };
    found.ok_or(Error::NotFound)
}

fn api(rest: &str) -> Option<Target<'_>> {
    let mut segments = rest.split('/');
    let package = segments.next().filter(|package| name(package))?;
    Some(match (segments.next(), segments.next(), segments.next()) {
        (None, _, _) => Target::Listing(package),
        (Some("advisories"), None, _) => Target::Advisories(package),
        (Some("versions"), Some(segment), None) => Target::Version(Archive {
            name: package,
            version: decoded(segment)?,
            sha256: None,
        }),
        _ => return None,
    })
}

fn archive<'a>(rest: &'a str, query: Option<&str>) -> Option<Target<'a>> {
    let (package, file) = rest.split_once("/versions/")?;
    if !name(package) {
        return None;
    }
    Some(Target::Archive(Archive {
        name: package,
        version: decoded(file.strip_suffix(".tar.gz")?)?,
        sha256: sha256(query),
    }))
}

#[cfg(test)]
mod tests {
    use super::{Archive, Target, name, target, version};

    #[test]
    fn names_are_dotted_identifiers_and_versions_semver_characters() {
        for good in [
            "path",
            "_private",
            "flutter_lints",
            "a1",
            "com.example.pkg",
            "Upper",
        ] {
            assert!(name(good), "{good}");
        }
        for bad in [
            "", ".", "..", "1path", "a-b", "a..b", ".a", "a.", "a%2Fb", "a b",
        ] {
            assert!(!name(bad), "{bad}");
        }
        assert!(!name(&"a".repeat(129)));
        for good in [
            "1.9.1",
            "1.0.0-nullsafety.0",
            "1.4.3+1",
            "0.0.1-dev.1+build.7",
        ] {
            assert!(version(good), "{good}");
        }
        for bad in ["", "v1.0.0", "1.0.0/x", "..", "1.0 0", "1.0.0%2F"] {
            assert!(!version(bad), "{bad}");
        }
    }

    #[test]
    fn paths_map_to_their_targets() {
        let archive = |version: &str, sha256: Option<&str>| Archive {
            name: "path",
            version: version.to_owned(),
            sha256: sha256.map(str::to_owned),
        };
        let hex = "75CCA69D1490965BE98C73CEAEA117E8A04DD21217B37B292C9DDBEC0D955BC5";
        for (path, query, expected) in [
            ("/api/packages/path", None, Target::Listing("path")),
            (
                "/api/packages/path/advisories",
                None,
                Target::Advisories("path"),
            ),
            (
                "/api/packages/path/versions/1.4.3%2B1",
                None,
                Target::Version(archive("1.4.3+1", None)),
            ),
            (
                "/packages/path/versions/1.9.1.tar.gz",
                None,
                Target::Archive(archive("1.9.1", None)),
            ),
            (
                "/packages/path/versions/1.4.3%2b1.tar.gz",
                Some("x=1"),
                Target::Archive(archive("1.4.3+1", None)),
            ),
            (
                "/packages/path/versions/1.4.3+1.tar.gz",
                Some(&*format!("sha256={hex}")),
                Target::Archive(archive("1.4.3+1", Some(&hex.to_ascii_lowercase()))),
            ),
        ] {
            assert_eq!(target(path, query).unwrap(), expected, "{path}");
        }
    }

    #[test]
    fn anything_else_is_not_found() {
        for path in [
            "/",
            "/api/packages",
            "/api/packages/",
            "/api/packages/versions/new",
            "/api/packages/path/",
            "/api/packages/path/advisories/x",
            "/api/packages/path/versions",
            "/api/packages/path/versions/1.0.0/x",
            "/api/packages/../x",
            "/api/archives/path-1.9.1.tar.gz",
            "/packages/path/versions/1.9.1",
            "/packages/path/versions/1.9.1.zip",
            "/packages/path/versions/..%2F.tar.gz",
            "/packages/a-b/versions/1.0.0.tar.gz",
            "/packages/path/x/versions/1.0.0.tar.gz",
            "/api/package-name-completion-data",
        ] {
            assert!(target(path, None).is_err(), "{path} was accepted");
        }
    }
}
