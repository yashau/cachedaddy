//! The paths of a Swift package registry (the Swift Package Registry Service specification,
//! *Endpoints*), taken apart and checked.

use cachedaddy_api::{Error, Result};

/// A package: its scope and name as the request spells them, and the key's form of both
/// (lowercase: the specification makes both case-insensitive, 3.6.1 and 3.6.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Package<'a> {
    pub scope: &'a str,
    pub name: &'a str,
}

impl Package<'_> {
    /// `/{scope}/{name}` in lowercase, the key's form.
    pub fn key(&self) -> String {
        format!(
            "/{}/{}",
            self.scope.to_ascii_lowercase(),
            self.name.to_ascii_lowercase()
        )
    }

    /// `/{scope}/{name}` as the request spells it, for the upstream.
    pub fn path(&self) -> String {
        format!("/{}/{}", self.scope, self.name)
    }

    /// `scope.name` in lowercase: the package's identifier, its stats group.
    pub fn id(&self) -> String {
        format!(
            "{}.{}",
            self.scope.to_ascii_lowercase(),
            self.name.to_ascii_lowercase()
        )
    }
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target<'a> {
    /// `/{scope}/{name}[.json]`: the package's releases.
    List(Package<'a>),
    /// `/{scope}/{name}/{version}[.json]`: a release's metadata.
    Release(Package<'a>, String),
    /// `/{scope}/{name}/{version}/Package.swift`: a release's manifest.
    Manifest(Package<'a>, String),
    /// `/{scope}/{name}/{version}.zip`: a release's source archive.
    Archive(Package<'a>, String),
    /// `/identifiers`: the packages registered for a URL.
    Identifiers,
    /// `/availability`: whether the registry is available.
    Availability,
}

/// A scope: letters, digits and single inner hyphens, at most 39 characters (3.6.1).
pub(crate) fn is_scope(text: &str) -> bool {
    word(text, 39, b"-")
}

/// A name: letters, digits and single inner hyphens or underscores, at most 100 characters
/// (3.6.2).
pub(crate) fn is_name(text: &str) -> bool {
    word(text, 100, b"-_")
}

/// `text` is 1 to `max` letters and digits, with any of `joiners` between two of them.
fn word(text: &str, max: usize, joiners: &[u8]) -> bool {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() > max {
        return false;
    }
    let mut after_joiner = true;
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() {
            after_joiner = false;
        } else if joiners.contains(&byte) && !after_joiner {
            after_joiner = true;
        } else {
            return false;
        }
    }
    !after_joiner
}

/// The longest version taken: far beyond any real one.
const MAX_VERSION: usize = 128;

/// A release's version as the key and the upstream request name it: a semantic version's
/// characters (`[0-9A-Za-z.+-]`), its `+` also taken percent-encoded (`%2B`, written back as
/// `+`, which a path may hold as it is). Never `.` or `..`, nor anything else encoded.
fn version(text: &str) -> Option<String> {
    let decoded = text.replace("%2B", "+").replace("%2b", "+");
    let fits = !decoded.is_empty()
        && decoded.len() <= MAX_VERSION
        && decoded.starts_with(|c: char| c.is_ascii_alphanumeric())
        && decoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b));
    fits.then_some(decoded)
}

/// Whether a `POST` to `path` (below the cache's prefix) is a login (`/login` in the
/// specification's `OpenAPI` document, Appendix A): `/login`, or the
/// cache's root, where `swift package-registry login <URL>` posts when the URL has a path, as a
/// cache's URL with a path prefix does.
pub(crate) fn is_login(path: &str) -> bool {
    matches!(path, "" | "/" | "/login")
}

/// What `path` (below the cache's prefix) asks for.
///
/// # Errors
///
/// [`Error::NotFound`] for any other path.
pub(crate) fn target(path: &str) -> Result<Target<'_>> {
    let rest = path.strip_prefix('/').ok_or(Error::NotFound)?;
    let segments: Vec<&str> = rest.split('/').collect();
    match segments.as_slice() {
        ["identifiers"] => Ok(Target::Identifiers),
        ["availability"] => Ok(Target::Availability),
        [scope, name] => {
            let name = name.strip_suffix(".json").unwrap_or(name);
            Ok(Target::List(checked(scope, name)?))
        }
        [scope, name, release] => {
            let package = checked(scope, name)?;
            if let Some(release) = release.strip_suffix(".zip") {
                Ok(Target::Archive(
                    package,
                    version(release).ok_or(Error::NotFound)?,
                ))
            } else {
                let release = release.strip_suffix(".json").unwrap_or(release);
                Ok(Target::Release(
                    package,
                    version(release).ok_or(Error::NotFound)?,
                ))
            }
        }
        [scope, name, release, "Package.swift"] => Ok(Target::Manifest(
            checked(scope, name)?,
            version(release).ok_or(Error::NotFound)?,
        )),
        _ => Err(Error::NotFound),
    }
}

fn checked<'a>(scope: &'a str, name: &'a str) -> Result<Package<'a>> {
    if is_scope(scope) && is_name(name) {
        Ok(Package { scope, name })
    } else {
        Err(Error::NotFound)
    }
}

/// The `swift-version` a manifest request names, if any: a Swift version, digits and dots
/// (`5`, `5.9`, `5.10.1`). Every other parameter of the query is dropped.
///
/// # Errors
///
/// [`Error::Invalid`] for a `swift-version` that is not one.
pub(crate) fn swift_version(query: Option<&str>) -> Result<Option<&str>> {
    let Some(value) = parameter(query, "swift-version") else {
        return Ok(None);
    };
    let fits = !value.is_empty()
        && value.len() <= 16
        && value.split('.').all(|part| {
            !part.is_empty() && part.len() <= 4 && part.bytes().all(|b| b.is_ascii_digit())
        });
    if fits {
        Ok(Some(value))
    } else {
        Err(Error::Invalid(format!(
            "swift-version {value:?} is not a Swift version"
        )))
    }
}

/// The first value of the query parameter `name`, as written (still percent-encoded).
pub(crate) fn parameter<'a>(query: Option<&'a str>, name: &str) -> Option<&'a str> {
    query?
        .split('&')
        .filter_map(|pair| pair.split_once('=').or(Some((pair, ""))))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

/// The longest URL an `/identifiers` lookup is taken for.
const MAX_LOOKUP: usize = 2048;

/// The URL an `/identifiers` lookup names, as written: required (4.5), and a URL's
/// characters, percent-encoded or not.
///
/// # Errors
///
/// [`Error::Invalid`] without one, or for one that is not a URL's text.
pub(crate) fn lookup(query: Option<&str>) -> Result<&str> {
    let value = parameter(query, "url").unwrap_or_default();
    if value.is_empty() {
        return Err(Error::Invalid(
            "an identifiers lookup names a URL: /identifiers?url=<url>".to_owned(),
        ));
    }
    let fits = value.len() <= MAX_LOOKUP
        && value
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"\"<>\\^`{|}#".contains(&b));
    if fits {
        Ok(value)
    } else {
        Err(Error::Invalid(format!("url {value:?} is not a URL")))
    }
}

#[cfg(test)]
mod tests {
    use super::{Package, Target, is_name, is_scope, lookup, swift_version, target};

    fn package<'a>(scope: &'a str, name: &'a str) -> Package<'a> {
        Package { scope, name }
    }

    #[test]
    fn scopes_and_names_follow_the_specification() {
        for good in ["mona", "a", "Mona-Lisa", "a1-b2-c3", &"a".repeat(39)] {
            assert!(is_scope(good), "{good}");
        }
        for bad in [
            "",
            "-mona",
            "mona-",
            "mo--na",
            "mo_na",
            "mo.na",
            &"a".repeat(40),
        ] {
            assert!(!is_scope(bad), "{bad}");
        }
        for good in [
            "LinkedList",
            "swift-argument-parser",
            "a_b-c",
            &"a".repeat(100),
        ] {
            assert!(is_name(good), "{good}");
        }
        for bad in [
            "",
            "_a",
            "a_",
            "a__b",
            "a-_b",
            "a.b",
            "a%2Fb",
            &"a".repeat(101),
        ] {
            assert!(!is_name(bad), "{bad}");
        }
    }

    #[test]
    fn each_endpoint_is_told_apart() {
        let mona = package("mona", "LinkedList");
        assert_eq!(
            target("/mona/LinkedList").ok(),
            Some(Target::List(mona.clone()))
        );
        assert_eq!(
            target("/mona/LinkedList.json").ok(),
            Some(Target::List(mona.clone()))
        );
        assert_eq!(
            target("/mona/LinkedList/1.1.1").ok(),
            Some(Target::Release(mona.clone(), "1.1.1".to_owned()))
        );
        assert_eq!(
            target("/mona/LinkedList/1.1.1.json").ok(),
            Some(Target::Release(mona.clone(), "1.1.1".to_owned()))
        );
        assert_eq!(
            target("/mona/LinkedList/1.1.1/Package.swift").ok(),
            Some(Target::Manifest(mona.clone(), "1.1.1".to_owned()))
        );
        assert_eq!(
            target("/mona/LinkedList/1.1.1.zip").ok(),
            Some(Target::Archive(mona.clone(), "1.1.1".to_owned()))
        );
        assert_eq!(
            target("/mona/LinkedList/2.0.0-beta.1%2Bexp.sha.5114f85.zip").ok(),
            Some(Target::Archive(
                mona,
                "2.0.0-beta.1+exp.sha.5114f85".to_owned()
            ))
        );
        assert_eq!(target("/identifiers").ok(), Some(Target::Identifiers));
        assert_eq!(target("/availability").ok(), Some(Target::Availability));
    }

    #[test]
    fn other_paths_are_not_found() {
        for path in [
            "",
            "/",
            "/mona",
            "/mona/",
            "/mona/LinkedList/",
            "/mona/LinkedList/1.1.1/",
            "/mona/LinkedList/1.1.1/Package@swift-5.swift",
            "/mona/LinkedList/1.1.1/Package.swift/x",
            "/mona/LinkedList/..",
            "/mona/LinkedList/.",
            "/mona/LinkedList/%2E%2E",
            "/mona/LinkedList/1.0%2F..",
            "/mona/LinkedList/.zip",
            "/mona/Linked%4cist",
            "/-mona/LinkedList",
            "/mona/Linked.List",
            "/login",
            "/identifiers/",
        ] {
            assert!(target(path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn the_key_is_lowercase_and_the_upstream_keeps_the_spelling() {
        let package = package("Mona", "LinkedList");
        assert_eq!(package.key(), "/mona/linkedlist");
        assert_eq!(package.path(), "/Mona/LinkedList");
        assert_eq!(package.id(), "mona.linkedlist");
    }

    #[test]
    fn a_swift_version_is_digits_and_dots() {
        assert_eq!(swift_version(None).ok(), Some(None));
        assert_eq!(swift_version(Some("a=b")).ok(), Some(None));
        assert_eq!(
            swift_version(Some("swift-version=5.9")).ok(),
            Some(Some("5.9"))
        );
        assert_eq!(
            swift_version(Some("x=1&swift-version=4")).ok(),
            Some(Some("4"))
        );
        for bad in [
            "swift-version=",
            "swift-version=5.",
            "swift-version=five",
            "swift-version=5%2F9",
        ] {
            assert!(swift_version(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_lookup_names_a_url() {
        assert_eq!(
            lookup(Some("url=https://example.org/mona/LinkedList")).ok(),
            Some("https://example.org/mona/LinkedList")
        );
        assert_eq!(
            lookup(Some(
                "url=https%3A%2F%2Fexample.org%2Fmona%2FLinkedList.git"
            ))
            .ok(),
            Some("https%3A%2F%2Fexample.org%2Fmona%2FLinkedList.git")
        );
        for bad in [
            None,
            Some(""),
            Some("url="),
            Some("x=1"),
            Some("url=a b"),
            Some("url=a<b"),
        ] {
            assert!(lookup(bad).is_err(), "{bad:?}");
        }
    }
}
