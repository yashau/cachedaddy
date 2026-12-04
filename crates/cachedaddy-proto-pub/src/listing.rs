//! A package's version listing (`/api/packages/<package>`, the repository spec v2's *List all
//! versions of a package*):
//!
//! ```text
//! {"name": ..., "latest": {VERSION}, "versions": [{VERSION}, ...], ...}
//! VERSION = {"version": ..., "archive_url": ..., "archive_sha256": ..., "pubspec": {...}, ...}
//! ```
//!
//! Each `archive_url` is pointed at the cache, every other byte of the listing kept as the
//! repository wrote it; and a version's `archive_sha256` is read for the archive the cache
//! fetches. A deprecated version document (`/api/packages/<package>/versions/<version>`) is one
//! VERSION object, rewritten the same way.

use std::fmt;

use cachedaddy_api::{Checksum, Error, Result};
use serde::de::{Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize as _};
use serde_json::value::RawValue;

use crate::path;

/// An object's members in order, each value as its JSON text.
pub(crate) struct Members<'a>(pub(crate) Vec<(String, &'a RawValue)>);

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

impl Members<'_> {
    /// The value of `key` when it is a JSON string.
    pub(crate) fn string(&self, key: &str) -> Option<String> {
        let (_, raw) = self.0.iter().find(|(name, _)| name == key)?;
        serde_json::from_str::<String>(raw.get()).ok()
    }
}

pub(crate) fn invalid(error: impl fmt::Display) -> Error {
    Error::Invalid(format!(
        "the repository's package listing cannot be read: {error}"
    ))
}

/// Writes `{"key":value,...}`, each value's text as given.
pub(crate) fn object<'a>(out: &mut Vec<u8>, members: impl IntoIterator<Item = (&'a str, &'a str)>) {
    out.push(b'{');
    for (index, (key, value)) in members.into_iter().enumerate() {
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

/// The cache's URL of one version's archive: the repository spec's download path, with the
/// archive's SHA-256 when the listing names one (so a changed archive is a new URL).
pub(crate) fn archive_url(base: &str, name: &str, version: &str, sha256: Option<&str>) -> String {
    let mut url = format!(
        "{base}/packages/{name}/versions/{}.tar.gz",
        path::encoded(version)
    );
    if let Some(hex) = sha256 {
        url.push_str("?sha256=");
        url.push_str(&hex.to_ascii_lowercase());
    }
    url
}

/// Whether `text` is a SHA-256 in hex.
fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// One VERSION object with its `archive_url` pointed at the cache. Left as it is when it has
/// no `archive_url`, or its `version` is not one a URL of the cache can name (the client then
/// fetches that archive from where the repository said).
fn version_object(raw: &RawValue, base: &str, name: &str) -> Result<String> {
    let members: Members<'_> = serde_json::from_str(raw.get()).map_err(invalid)?;
    let version = members.string("version").filter(|v| path::version(v));
    let has_url = members.0.iter().any(|(key, _)| key == "archive_url");
    let (Some(version), true) = (version, has_url) else {
        return Ok(raw.get().to_owned());
    };
    let sha256 = members
        .string("archive_sha256")
        .filter(|hex| is_sha256(hex));
    let url = serde_json::to_string(&archive_url(base, name, &version, sha256.as_deref()))
        .map_err(invalid)?;
    let mut out = Vec::with_capacity(raw.get().len() + url.len());
    object(
        &mut out,
        members.0.iter().map(|(key, value)| {
            let text = if key == "archive_url" {
                url.as_str()
            } else {
                value.get()
            };
            (key.as_str(), text)
        }),
    );
    String::from_utf8(out).map_err(invalid)
}

/// A package's listing with every version's `archive_url`, `latest`'s too, pointed at the
/// cache at `base`.
///
/// # Errors
///
/// [`Error::Invalid`] if it is not a JSON object, or `latest` or an element of `versions` is
/// not one.
pub(crate) fn rewrite(document: &[u8], base: &str, name: &str) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(document).map_err(invalid)?;
    let top: Members<'_> = serde_json::from_str(text).map_err(invalid)?;
    let mut rewritten: Vec<(&str, String)> = Vec::with_capacity(top.0.len());
    for (key, raw) in &top.0 {
        let value = match key.as_str() {
            "latest" if raw.get().trim_start().starts_with('{') => version_object(raw, base, name)?,
            "versions" => {
                let versions: Vec<&RawValue> = serde_json::from_str(raw.get()).map_err(invalid)?;
                let mut joined = String::with_capacity(raw.get().len() + versions.len() * 32);
                joined.push('[');
                for (index, version) in versions.into_iter().enumerate() {
                    if index > 0 {
                        joined.push(',');
                    }
                    joined.push_str(&version_object(version, base, name)?);
                }
                joined.push(']');
                joined
            }
            _ => raw.get().to_owned(),
        };
        rewritten.push((key, value));
    }
    let mut out = Vec::with_capacity(document.len() + document.len() / 8);
    object(
        &mut out,
        rewritten.iter().map(|(key, value)| (*key, value.as_str())),
    );
    Ok(out)
}

/// A deprecated version document with its `archive_url` pointed at the cache.
///
/// # Errors
///
/// [`Error::Invalid`] if it is not a JSON object.
pub(crate) fn rewrite_version(document: &[u8], base: &str, name: &str) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(document).map_err(invalid)?;
    let raw: &RawValue = serde_json::from_str(text).map_err(invalid)?;
    if !raw.get().trim_start().starts_with('{') {
        return Err(invalid("not a JSON object"));
    }
    version_object(raw, base, name).map(String::into_bytes)
}

/// The `archive_sha256` the listing gives `version`, if it gives one.
pub(crate) fn checksum(document: &[u8], version: &str) -> Option<Checksum> {
    #[derive(Deserialize)]
    struct Listing {
        #[serde(default)]
        versions: Vec<Version>,
    }
    #[derive(Deserialize)]
    struct Version {
        version: Option<String>,
        archive_sha256: Option<String>,
    }
    let listing: Listing = serde_json::from_slice(document).ok()?;
    listing
        .versions
        .into_iter()
        .find(|entry| entry.version.as_deref() == Some(version))?
        .archive_sha256
        .filter(|hex| is_sha256(hex))
        .as_deref()
        .and_then(Checksum::from_hex)
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::{Algorithm, Checksum};
    use serde_json::{Value, json};

    use super::{checksum, rewrite, rewrite_version};

    const BASE: &str = "https://cache.example.org/pub";
    const SHA: &str = "75cca69d1490965be98c73ceaea117e8a04dd21217b37b292c9ddbec0d955bc5";
    const OLD_SHA: &str = "A15C1B87035A06DF5F8D44D1AD4F291E7CAB8F7E059DFD7FFC15F03D76648AB3";

    /// A listing as pub.dev serves it, with the spec's optional fields and one of its own.
    fn listing() -> String {
        concat!(
            r#"{"name":"path","isDiscontinued":false,"advisoriesUpdated":"2026-01-02T03:04:05.000Z","#,
            r#""latest":{"version":"1.9.1","pubspec":{"name":"path","version":"1.9.1","environment":{"sdk":"^3.4.0"}},"#,
            r#""archive_url":"https://pub.dev/api/archives/path-1.9.1.tar.gz","#,
            r#""archive_sha256":"75cca69d1490965be98c73ceaea117e8a04dd21217b37b292c9ddbec0d955bc5","published":"2024-10-17T08:37:58.135322Z"},"#,
            r#""versions":[{"version":"0.6.5","pubspec":{"name":"path"},"#,
            r#""archive_url":"https://pub.dev/api/archives/path-0.6.5.tar.gz","#,
            r#""archive_sha256":"A15C1B87035A06DF5F8D44D1AD4F291E7CAB8F7E059DFD7FFC15F03D76648AB3"},"#,
            r#"{"version":"1.4.3+1","retracted":true,"pubspec":{},"archive_url":"https://blobs.example.org/x?sig=1"},"#,
            r#"{"version":"1.9.1","pubspec":{"name":"path","version":"1.9.1","environment":{"sdk":"^3.4.0"}},"#,
            r#""archive_url":"https://pub.dev/api/archives/path-1.9.1.tar.gz","#,
            r#""archive_sha256":"75cca69d1490965be98c73ceaea117e8a04dd21217b37b292c9ddbec0d955bc5","published":"2024-10-17T08:37:58.135322Z"}]}"#
        )
        .to_owned()
    }

    #[test]
    fn every_archive_url_names_the_cache_and_nothing_else_changes() {
        let original: Value = serde_json::from_str(&listing()).unwrap();
        let out = rewrite(listing().as_bytes(), BASE, "path").unwrap();
        let text = String::from_utf8(out).unwrap();
        let rewritten: Value = serde_json::from_str(&text).unwrap();
        let latest = format!("{BASE}/packages/path/versions/1.9.1.tar.gz?sha256={SHA}");
        assert_eq!(rewritten["latest"]["archive_url"], json!(latest));
        let urls: Vec<&Value> = rewritten["versions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|version| &version["archive_url"])
            .collect();
        assert_eq!(
            urls,
            [
                &json!(format!(
                    "{BASE}/packages/path/versions/0.6.5.tar.gz?sha256={}",
                    OLD_SHA.to_ascii_lowercase()
                )),
                // No digest given: the plain download path, verified by the listing.
                &json!(format!("{BASE}/packages/path/versions/1.4.3%2B1.tar.gz")),
                &json!(latest),
            ]
        );
        // Every other member as it was, in the order it was.
        let mut expected = original;
        expected["latest"]["archive_url"] = rewritten["latest"]["archive_url"].clone();
        for (index, url) in urls.iter().enumerate() {
            expected["versions"][index]["archive_url"] = (*url).clone();
        }
        assert_eq!(rewritten, expected);
        assert!(text.starts_with(r#"{"name":"path","isDiscontinued":false,"advisoriesUpdated""#));
        assert!(text.contains(r#""archive_sha256":"75cca69d"#), "{text}");
        // Rewriting what was rewritten changes nothing more.
        assert_eq!(
            rewrite(text.as_bytes(), BASE, "path").unwrap(),
            text.as_bytes()
        );
    }

    #[test]
    fn a_version_the_cache_cannot_name_keeps_its_url_and_bad_documents_are_refused() {
        let odd = r#"{"name":"x","versions":[{"version":"../1","archive_url":"https://a.example/1"},{"archive_url":"https://a.example/2"},{"version":"1.0.0"}]}"#;
        assert_eq!(rewrite(odd.as_bytes(), BASE, "x").unwrap(), odd.as_bytes());
        for bad in [
            "",
            "[]",
            "{\"versions\":{}}",
            "{\"versions\":[1]}",
            "{\"latest\":{",
            "{\"name\":\"\u{0}\"",
        ] {
            assert!(rewrite(bad.as_bytes(), BASE, "x").is_err(), "{bad:?}");
        }
        assert!(rewrite(b"{\"a\":\"\xff\"}", BASE, "x").is_err());
    }

    #[test]
    fn a_deprecated_version_document_is_rewritten_alike() {
        let document = r#"{"version":"1.4.3+1","archive_url":"https://pub.dev/packages/path/versions/1.4.3+1.tar.gz","pubspec":{}}"#;
        let out = rewrite_version(document.as_bytes(), BASE, "path").unwrap();
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            value["archive_url"],
            json!(format!("{BASE}/packages/path/versions/1.4.3%2B1.tar.gz"))
        );
        assert!(rewrite_version(b"[1]", BASE, "path").is_err());
    }

    #[test]
    fn a_version_s_digest_is_read_from_its_listing() {
        let digest = |hex: &str| Checksum {
            algorithm: Algorithm::Sha256,
            value: (0..32)
                .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
                .collect(),
        };
        let document = listing();
        assert_eq!(checksum(document.as_bytes(), "1.9.1"), Some(digest(SHA)));
        assert_eq!(
            checksum(document.as_bytes(), "0.6.5"),
            Some(digest(&OLD_SHA.to_ascii_lowercase()))
        );
        assert_eq!(checksum(document.as_bytes(), "1.4.3+1"), None);
        assert_eq!(checksum(document.as_bytes(), "2.0.0"), None);
        assert_eq!(checksum(b"not json", "1.9.1"), None);
        assert_eq!(
            checksum(
                br#"{"versions":[{"version":"1.0.0","archive_sha256":"abc"}]}"#,
                "1.0.0"
            ),
            None
        );
    }
}
