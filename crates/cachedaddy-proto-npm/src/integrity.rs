//! A tarball's digests read from its packument: `versions.<version>.dist`, found without
//! building the document. Every other member is skipped as it is read (`IgnoredAny`), so a
//! packument of many megabytes (typescript's abbreviated one is 8.8 MB) costs one pass over its
//! bytes and a few small strings, never a tree of it.

use std::fmt;

use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};

/// What a version's `dist` says of its tarball.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Dist {
    /// The Subresource Integrity value: SHA-512 for everything published since 2017.
    #[serde(default)]
    pub(crate) integrity: Option<String>,
    /// The SHA-1, in hex: the only digest of older versions.
    #[serde(default)]
    pub(crate) shasum: Option<String>,
    /// Where the tarball is.
    #[serde(default)]
    pub(crate) tarball: Option<String>,
}

#[derive(Deserialize)]
struct Version {
    #[serde(default)]
    dist: Option<Dist>,
}

/// The `dist` of `version` in a packument, or `None` when the document is not JSON, has no such
/// version, or its `dist` is not an object of strings.
pub(crate) fn dist(document: &[u8], version: &str) -> Option<Dist> {
    let mut deserializer = serde_json::Deserializer::from_slice(document);
    let found = Packument { version }.deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    found
}

/// The packument: only its `versions` member is entered.
struct Packument<'a> {
    version: &'a str,
}

impl<'de> DeserializeSeed<'de> for Packument<'_> {
    type Value = Option<Dist>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Packument<'_> {
    type Value = Option<Dist>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a packument")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        while let Some(key) = map.next_key::<String>()? {
            if key == "versions" && found.is_none() {
                found = map.next_value_seed(Versions {
                    version: self.version,
                })?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(found)
    }
}

/// The `versions` member: only the one version is read.
struct Versions<'a> {
    version: &'a str,
}

impl<'de> DeserializeSeed<'de> for Versions<'_> {
    type Value = Option<Dist>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Versions<'_> {
    type Value = Option<Dist>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the versions of a packument")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        while let Some(key) = map.next_key::<String>()? {
            if key == self.version && found.is_none() {
                found = map.next_value::<Version>()?.dist;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::{Dist, dist};

    #[test]
    fn the_one_version_is_read_and_everything_else_skipped() {
        let doc = br#"{"name":"a","dist-tags":{"latest":"2.0.0"},"versions":{
            "1.0.0":{"name":"a","dist":{"shasum":"s1","tarball":"t1"},"deps":[1,{"x":null}]},
            "2.0.0":{"dist":{"integrity":"sha512-i2","shasum":"s2","tarball":"t2","signatures":[{"sig":"x"}]}}},
            "time":{"2.0.0":"now"}}"#;
        assert_eq!(
            dist(doc, "2.0.0"),
            Some(Dist {
                integrity: Some("sha512-i2".to_owned()),
                shasum: Some("s2".to_owned()),
                tarball: Some("t2".to_owned()),
            })
        );
        assert_eq!(dist(doc, "1.0.0").unwrap().integrity, None);
        assert_eq!(dist(doc, "3.0.0"), None);
    }

    #[test]
    fn a_document_that_is_not_a_packument_names_nothing() {
        assert_eq!(dist(b"not json", "1.0.0"), None);
        assert_eq!(dist(br#"["versions"]"#, "1.0.0"), None);
        assert_eq!(dist(br#"{"versions":{"1.0.0":{"dist":7}}}"#, "1.0.0"), None);
        assert_eq!(
            dist(br#"{"versions":{"1.0.0":{}}} trailing"#, "1.0.0"),
            None
        );
        // An escaped key is still the version it spells.
        let escaped = br#"{"versions":{"1.0.0-beta":{"dist":{"shasum":"s"}}}}"#;
        assert_eq!(
            dist(escaped, "1.0.0-beta").unwrap().shasum.as_deref(),
            Some("s")
        );
    }
}
