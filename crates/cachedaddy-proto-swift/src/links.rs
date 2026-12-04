//! Pointing a registry's links at the cache: the `Link` field's URIs (RFC 8288) and a release
//! list's `releases.<version>.url`, which name the registry absolutely or relative to the
//! document (4.1, 4.2, 4.3).

use std::fmt;

use cachedaddy_api::{Error, Result};
use serde::de::{Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize as _};
use serde_json::value::RawValue;

/// Where the registry's links are resolved and moved from: the upstream's base URL (its
/// `upstream` setting) and the URL the document was fetched from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rebase<'a> {
    /// The upstream's base URL, without a trailing `/`.
    pub upstream: &'a str,
    /// The URL of the document whose links these are.
    pub document: &'a str,
    /// The cache's URL as the client reached it, without a trailing `/`.
    pub cache: &'a str,
}

impl Rebase<'_> {
    /// `link` resolved against the document's URL, and named below the cache when it is below
    /// the upstream's base; `None` for a link elsewhere (a source repository, a sponsor page, a
    /// mirror), which is kept as written.
    pub fn moved(&self, link: &str) -> Option<String> {
        let absolute = self.resolve(link)?;
        let tail = absolute.strip_prefix(self.upstream)?;
        (tail.is_empty() || tail.starts_with(['/', '?'])).then(|| format!("{}{tail}", self.cache))
    }

    /// `link` as an absolute URL: as it is, or below the document's scheme, origin or
    /// directory. `None` for one with dot segments, which no registry writes.
    fn resolve(&self, link: &str) -> Option<String> {
        if has_scheme(link) {
            return Some(link.to_owned());
        }
        let (scheme, rest) = self.document.split_once("://")?;
        let origin_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let origin = &self.document[..scheme.len() + 3 + origin_end];
        if let Some(authority) = link.strip_prefix("//") {
            return Some(format!("{scheme}://{authority}"));
        }
        if link.starts_with('/') {
            return Some(format!("{origin}{link}"));
        }
        if link
            .split(['/', '?', '#'])
            .any(|part| part == "." || part == "..")
        {
            return None;
        }
        let path = &rest[origin_end..];
        let path = path.split(['?', '#']).next().unwrap_or_default();
        let directory = path.rfind('/').map_or("/", |end| &path[..=end]);
        if link.starts_with('?') {
            return Some(format!("{origin}{path}{link}"));
        }
        Some(format!("{origin}{directory}{link}"))
    }
}

/// Whether `link` starts with a URI scheme (`https:`, `ssh:`).
fn has_scheme(link: &str) -> bool {
    link.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    })
}

/// A `Link` field's value with each URI below the upstream named below the cache; every other
/// byte (the relations and parameters `SwiftPM` reads, such as an alternate manifest's `filename`
/// and `swift-tools-version`) kept.
pub(crate) fn link_field(value: &str, rebase: &Rebase<'_>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..=open]);
        rest = &rest[open + 1..];
        let Some(close) = rest.find('>') else {
            break;
        };
        let link = &rest[..close];
        match rebase.moved(link) {
            Some(moved) => out.push_str(&moved),
            None => out.push_str(link),
        }
        rest = &rest[close..];
    }
    out.push_str(rest);
    out
}

/// An object's members in order, each value as its JSON text.
struct Members<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for Members<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Ordered<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for Ordered<'a> {
            type Value = Members<'a>;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut members = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    members.push((key, map.next_value::<&'de RawValue>()?));
                }
                Ok(Members(members))
            }
        }
        deserializer.deserialize_map(Ordered(std::marker::PhantomData))
    }
}

fn invalid(error: impl fmt::Display) -> Error {
    Error::Invalid(format!(
        "the registry's release list cannot be read: {error}"
    ))
}

fn members(raw: &str) -> Result<Members<'_>> {
    serde_json::from_str(raw).map_err(invalid)
}

/// Writes `{"key":value,...}`.
fn object(out: &mut Vec<u8>, members: &[(String, String)]) {
    out.push(b'{');
    for (index, (key, value)) in members.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        // A string serialises without fail.
        let _ = key.serialize(&mut serde_json::Serializer::new(&mut *out));
        out.push(b':');
        out.extend_from_slice(value.as_bytes());
    }
    out.push(b'}');
}

fn string(text: &str) -> String {
    // A string serialises without fail.
    serde_json::to_string(text).unwrap_or_default()
}

/// A release list (`{"releases": {"<version>": {"url": ..., "problem": ...}}}`) with each
/// release's `url` below the upstream named below the cache. Every member, release and
/// `problem` is kept in its order, its value's text as written; only the white space between
/// them goes.
///
/// # Errors
///
/// [`Error::Invalid`] for a document that is not a JSON object, or whose `releases` or a
/// release is not one.
pub(crate) fn release_list(body: &[u8], rebase: &Rebase<'_>) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(body).map_err(invalid)?;
    let top = members(text)?;
    let mut written = Vec::with_capacity(top.0.len());
    for (key, value) in &top.0 {
        let value = if key == "releases" {
            let mut releases = Vec::new();
            for (version, release) in &members(value.get())?.0 {
                releases.push((version.clone(), release_entry(release.get(), rebase)?));
            }
            let mut out = Vec::new();
            object(&mut out, &releases);
            String::from_utf8(out).map_err(invalid)?
        } else {
            value.get().to_owned()
        };
        written.push((key.clone(), value));
    }
    let mut out = Vec::with_capacity(body.len());
    object(&mut out, &written);
    Ok(out)
}

/// One release's object with its `url` moved.
fn release_entry(raw: &str, rebase: &Rebase<'_>) -> Result<String> {
    let release = members(raw)?;
    let mut written = Vec::with_capacity(release.0.len());
    for (key, value) in &release.0 {
        let moved = (key == "url")
            .then(|| serde_json::from_str::<String>(value.get()).ok())
            .flatten()
            .and_then(|url| rebase.moved(&url));
        written.push((
            key.clone(),
            moved.map_or_else(|| value.get().to_owned(), |url| string(&url)),
        ));
    }
    let mut out = Vec::new();
    object(&mut out, &written);
    String::from_utf8(out).map_err(invalid)
}

#[cfg(test)]
mod tests {
    use super::{Rebase, link_field, release_list};

    const ABSOLUTE: Rebase<'static> = Rebase {
        upstream: "https://packages.example.com",
        document: "https://packages.example.com/mona/LinkedList",
        cache: "https://cache.example.org/swift",
    };

    /// A registry below a path, whose links are relative to its origin.
    const BELOW: Rebase<'static> = Rebase {
        upstream: "https://registry.example.org/api/registry/swift",
        document: "https://registry.example.org/api/registry/swift/mona/LinkedList/1.1.1/Package.swift",
        cache: "http://cache.example.org:8080",
    };

    #[test]
    fn links_below_the_upstream_move_and_others_stay() {
        assert_eq!(
            ABSOLUTE
                .moved("https://packages.example.com/mona/LinkedList/1.1.1")
                .as_deref(),
            Some("https://cache.example.org/swift/mona/LinkedList/1.1.1")
        );
        assert_eq!(
            ABSOLUTE
                .moved("https://packages.example.com/mona/HashMap?page=2")
                .as_deref(),
            Some("https://cache.example.org/swift/mona/HashMap?page=2")
        );
        assert_eq!(
            ABSOLUTE.moved("/mona/LinkedList/1.0.0").as_deref(),
            Some("https://cache.example.org/swift/mona/LinkedList/1.0.0")
        );
        assert_eq!(
            ABSOLUTE.moved("LinkedList?page=3").as_deref(),
            Some("https://cache.example.org/swift/mona/LinkedList?page=3")
        );
        assert_eq!(
            ABSOLUTE.moved("?page=3").as_deref(),
            Some("https://cache.example.org/swift/mona/LinkedList?page=3")
        );
        assert_eq!(
            BELOW
                .moved("/api/registry/swift/mona/LinkedList/1.1.1/Package.swift?swift-version=5.8")
                .as_deref(),
            Some(
                "http://cache.example.org:8080/mona/LinkedList/1.1.1/Package.swift?swift-version=5.8"
            )
        );
        assert_eq!(
            BELOW
                .moved("//registry.example.org/api/registry/swift/a/b")
                .as_deref(),
            Some("http://cache.example.org:8080/a/b")
        );
        for elsewhere in [
            "https://github.example.com/mona/LinkedList",
            "ssh://git@github.example.com:mona/LinkedList.git",
            "https://packages.example.com.evil.example/mona",
            "https://packages.example.comx/mona",
            "http://packages.example.com/mona/LinkedList",
            "../../../mona/LinkedList",
        ] {
            assert_eq!(ABSOLUTE.moved(elsewhere), None, "{elsewhere}");
            assert_eq!(BELOW.moved(elsewhere), None, "{elsewhere}");
        }
        // Below the registry's origin but not its path.
        assert_eq!(BELOW.moved("/other/mona/LinkedList"), None);
    }

    #[test]
    fn a_link_field_keeps_its_relations_and_parameters() {
        let field = "<https://github.example.com/mona/LinkedList>; rel=\"canonical\",\n      \
                     <ssh://git@github.example.com:mona/LinkedList.git>; rel=\"alternate\",\n      \
                     <https://packages.example.com/mona/LinkedList/1.1.1>; rel=\"latest-version\",\n      \
                     <https://github.example.com/sponsors/mona>; rel=\"payment\"";
        assert_eq!(
            link_field(field, &ABSOLUTE),
            field.replace(
                "https://packages.example.com/mona",
                "https://cache.example.org/swift/mona"
            )
        );
        let manifest = "</api/registry/swift/mona/LinkedList/1.1.1/Package.swift?swift-version=4>; rel=\"alternate\"; filename=\"Package@swift-4.swift\"; swift-tools-version=\"4.0\"";
        assert_eq!(
            link_field(manifest, &BELOW),
            "<http://cache.example.org:8080/mona/LinkedList/1.1.1/Package.swift?swift-version=4>; rel=\"alternate\"; filename=\"Package@swift-4.swift\"; swift-tools-version=\"4.0\""
        );
        for odd in ["", "no links", "<unclosed", "a>b<c"] {
            assert_eq!(link_field(odd, &ABSOLUTE), odd);
        }
    }

    #[test]
    fn a_release_list_keeps_everything_but_its_urls() {
        let list = br#"{
    "releases": {
        "1.1.1": {
            "url": "https://packages.example.com/mona/LinkedList/1.1.1"
        },
        "1.1.0": {
            "url": "https://packages.example.com/mona/LinkedList/1.1.0",
            "problem": {
                "status": 410,
                "title": "Gone",
                "detail": "this release was removed from the registry"
            }
        },
        "1.0.0": {},
        "0.9.0": {"url": "https://mirror.example.net/mona/LinkedList/0.9.0", "x-extra": [1, "\u00e9"]}
    },
    "extra": {"kept": true}
}"#;
        let written = release_list(list, &ABSOLUTE).unwrap();
        assert_eq!(
            String::from_utf8(written).unwrap(),
            r#"{"releases":{"1.1.1":{"url":"https://cache.example.org/swift/mona/LinkedList/1.1.1"},"1.1.0":{"url":"https://cache.example.org/swift/mona/LinkedList/1.1.0","problem":{
                "status": 410,
                "title": "Gone",
                "detail": "this release was removed from the registry"
            }},"1.0.0":{},"0.9.0":{"url":"https://mirror.example.net/mona/LinkedList/0.9.0","x-extra":[1, "\u00e9"]}},"extra":{"kept": true}}"#
        );
        let relative = br#"{"releases":{"1.6.0":{"url":"/api/registry/swift/apple/swift-argument-parser/1.6.0"}}}"#;
        let below = Rebase {
            document: "https://registry.example.org/api/registry/swift/apple/swift-argument-parser",
            ..BELOW
        };
        assert_eq!(
            release_list(relative, &below).unwrap(),
            br#"{"releases":{"1.6.0":{"url":"http://cache.example.org:8080/apple/swift-argument-parser/1.6.0"}}}"#
        );
    }

    #[test]
    fn a_release_list_that_is_not_one_is_refused() {
        for bad in [
            &b"[]"[..],
            b"not json",
            b"{\"releases\": []}",
            b"{\"releases\": {\"1.0.0\": \"x\"}}",
            b"\xff",
        ] {
            assert!(release_list(bad, &ABSOLUTE).is_err(), "{bad:?}");
        }
        assert_eq!(release_list(b"{}", &ABSOLUTE).unwrap(), b"{}");
    }
}
