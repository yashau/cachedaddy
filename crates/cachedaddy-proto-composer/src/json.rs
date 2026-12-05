//! Finding a version's `dist` in a Composer metadata file (`{"packages": {"<name>": [{...,
//! "dist": {"url": ..., "type": ..., "shasum": ..., "reference": ...}}, ...]}}`) by its
//! reference: what a dist mirror request names.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

/// A version's archive, as its metadata gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dist {
    /// `dist.url`.
    pub url: String,
    /// `dist.type` (`zip`, `tar`...), if given.
    pub kind: Option<String>,
    /// `dist.shasum`, if given and not empty.
    pub shasum: Option<String>,
    /// The version's `version_normalized`, or its `version` when it has none.
    pub version: Option<String>,
}

/// Only what the lookup reads; serde skips the rest of each version unbuilt.
#[derive(Deserialize)]
struct Metadata {
    packages: HashMap<String, Vec<Version>>,
}

#[derive(Deserialize)]
struct Version {
    #[serde(default)]
    dist: Option<Value>,
    #[serde(default)]
    version: Option<Value>,
    #[serde(default)]
    version_normalized: Option<Value>,
}

/// The `dist` of the first version of `package` (compared without case) whose
/// `dist.reference` is `reference`; `None` when no version has it.
///
/// A minified file (`"minified": "composer/2.0"`, Composer's `MetadataMinifier`) leaves a key
/// out of a version when its value is the version before's, so a version may have no `dist` of
/// its own; it then has the same reference as the version before, which is found first. Its
/// version is its own: no two versions share one, so each lists it.
///
/// # Errors
///
/// A message if the document is not a metadata file.
pub fn find(document: &[u8], package: &str, reference: &str) -> Result<Option<Dist>, String> {
    let metadata: Metadata = serde_json::from_slice(document).map_err(|error| error.to_string())?;
    let versions = metadata
        .packages
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(package))
        .flat_map(|(_, versions)| versions);
    for version in versions {
        let Some(Value::Object(dist)) = &version.dist else {
            continue;
        };
        if dist.get("reference").and_then(Value::as_str) != Some(reference) {
            continue;
        }
        let Some(url) = dist.get("url").and_then(Value::as_str) else {
            continue;
        };
        let text = |key: &str| {
            dist.get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let named = [&version.version_normalized, &version.version]
            .into_iter()
            .find_map(|named| named.as_ref()?.as_str().filter(|text| !text.is_empty()));
        return Ok(Some(Dist {
            url: url.to_owned(),
            kind: text("type"),
            shasum: text("shasum"),
            version: named.map(str::to_owned),
        }));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::{Dist, find};

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn a_version_is_found_by_its_reference() {
        let doc = format!(
            r#"{{"packages":{{"a/b":[{{"version":"2.0.0","dist":{{"url":"https://x/{B}","type":"zip","shasum":"","reference":"{B}"}}}},{{"version":"1.0.0","dist":{{"url":"https://x/{A}","type":"tar","shasum":"abc","reference":"{A}"}}}}]}},"security-advisories":[]}}"#
        );
        assert_eq!(
            find(doc.as_bytes(), "a/b", A).unwrap(),
            Some(Dist {
                url: format!("https://x/{A}"),
                kind: Some("tar".to_owned()),
                shasum: Some("abc".to_owned()),
                version: Some("1.0.0".to_owned()),
            })
        );
        let b = find(doc.as_bytes(), "A/B", B).unwrap().unwrap();
        assert_eq!(b.shasum, None, "an empty shasum is none");
        assert_eq!(find(doc.as_bytes(), "a/b", "3333").unwrap(), None);
        assert_eq!(find(doc.as_bytes(), "a/c", A).unwrap(), None);
    }

    #[test]
    fn a_minified_file_is_read_and_versions_without_a_dist_are_skipped() {
        let doc = format!(
            r#"{{"minified":"composer/2.0","packages":{{"a/b":[{{"version":"1.0.1"}},{{"version":"1.0.0","dist":"__unset"}},{{"version":"0.9.0","dist":{{"url":"https://x/{A}","reference":"{A}"}}}}]}}}}"#
        );
        let dist = find(doc.as_bytes(), "a/b", A).unwrap().unwrap();
        assert_eq!(dist.kind, None);
        assert_eq!(find(doc.as_bytes(), "a/b", B).unwrap(), None);
    }

    #[test]
    fn a_document_that_is_not_metadata_is_refused() {
        for doc in [
            "{",
            "[]",
            r#"{"packages":[]}"#,
            r#"{"packages":{"a/b":{}}}"#,
        ] {
            assert!(find(doc.as_bytes(), "a/b", A).is_err(), "{doc}");
        }
        assert_eq!(find(br#"{"packages":{}}"#, "a/b", A).unwrap(), None);
    }
}
