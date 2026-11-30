//! A minimum release age for a Composer repository: release times from each version's `time` in
//! its package's metadata (`/p2/<vendor>/<name>.json`), and the metadata served without the held
//! versions.
//!
//! Leaving a version out of the metadata, not only refusing its archive, is what keeps Composer
//! off it: Composer tries a preferred mirror, then `dist.url`, then falls back to `source` (a git
//! clone), so a refused archive alone would be fetched from its origin. A version is named by its
//! `version_normalized`, which is also what a dist mirror request names (`%version%`).
//!
//! Packagist writes metadata minified (`"minified": "composer/2.0"`, composer/metadata-minifier:
//! each version lists only what differs from the one before, `"__unset"` for a key it drops), so
//! the list is expanded, filtered, and minified again; dropping a version from the minified list
//! would hand its keys to the next one.

use std::collections::HashSet;

use cachedaddy_api::{Error, Released, Result, rfc3339};
use serde_json::{Map, Value};

/// The value a minified version gives a key the version before it had and it does not.
const UNSET: &str = "__unset";

/// The minified format's name.
const MINIFIED: &str = "composer/2.0";

fn invalid(why: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("the package metadata cannot be read: {why}"))
}

/// The metadata file, its package's versions expanded.
struct Metadata {
    root: Map<String, Value>,
    minified: bool,
    versions: Vec<Map<String, Value>>,
}

fn read(document: &[u8], package: &str) -> Result<Metadata> {
    let root: Map<String, Value> = serde_json::from_slice(document).map_err(invalid)?;
    let minified = root.get("minified").and_then(Value::as_str) == Some(MINIFIED);
    let listed = root
        .get("packages")
        .and_then(|packages| packages.get(package))
        .and_then(Value::as_array)
        .ok_or_else(|| invalid(format!("no versions of {package}")))?;
    let mut versions = Vec::with_capacity(listed.len());
    let mut current: Option<Map<String, Value>> = None;
    for version in listed {
        let Value::Object(version) = version else {
            return Err(invalid("a version that is not an object"));
        };
        let expanded = match (minified, current.take()) {
            (true, Some(mut previous)) => {
                for (key, value) in version {
                    if value.as_str() == Some(UNSET) {
                        previous.remove(key);
                    } else {
                        previous.insert(key.clone(), value.clone());
                    }
                }
                previous
            }
            _ => version.clone(),
        };
        versions.push(expanded.clone());
        current = Some(expanded);
    }
    Ok(Metadata {
        root,
        minified,
        versions,
    })
}

/// Each version's `version_normalized` with its `time`, or unknown.
pub(crate) fn release_times(document: &[u8], package: &str) -> Result<Vec<(String, Released)>> {
    let metadata = read(document, package)?;
    Ok(metadata
        .versions
        .iter()
        .filter_map(|version| {
            let normalized = version.get("version_normalized")?.as_str()?.to_owned();
            let released = version
                .get("time")
                .and_then(Value::as_str)
                .and_then(rfc3339)
                .map_or(Released::Unknown, Released::At);
            Some((normalized, released))
        })
        .collect())
}

/// The metadata without the versions in `held`, minified again if it came minified.
pub(crate) fn withhold(document: &[u8], package: &str, held: &[String]) -> Result<Vec<u8>> {
    let held: HashSet<&str> = held.iter().map(String::as_str).collect();
    let Metadata {
        mut root,
        minified,
        versions,
    } = read(document, package)?;
    let kept: Vec<Map<String, Value>> = versions
        .into_iter()
        .filter(|version| {
            version
                .get("version_normalized")
                .and_then(Value::as_str)
                .is_none_or(|normalized| !held.contains(normalized))
        })
        .collect();
    let listed: Vec<Value> = if minified {
        minify(&kept)
    } else {
        kept.into_iter().map(Value::Object).collect()
    };
    if let Some(Value::Object(packages)) = root.get_mut("packages") {
        packages.insert(package.to_owned(), Value::Array(listed));
    }
    serde_json::to_vec(&root).map_err(|error| Error::Other(Box::new(error)))
}

/// The minified list: the first version whole, each later one what differs from the one
/// before, `"__unset"` for a key it no longer has.
fn minify(versions: &[Map<String, Value>]) -> Vec<Value> {
    let mut out = Vec::with_capacity(versions.len());
    let mut previous: Option<&Map<String, Value>> = None;
    for version in versions {
        let entry = match previous {
            None => version.clone(),
            Some(previous) => {
                let mut diff = Map::new();
                for (key, value) in version {
                    if previous.get(key) != Some(value) {
                        diff.insert(key.clone(), value.clone());
                    }
                }
                for key in previous.keys() {
                    if !version.contains_key(key) {
                        diff.insert(key.clone(), Value::String(UNSET.to_owned()));
                    }
                }
                diff
            }
        };
        out.push(Value::Object(entry));
        previous = Some(version);
    }
    out
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::Released;
    use serde_json::{Value, json};

    use super::{read, release_times, withhold};

    fn minified() -> Vec<u8> {
        json!({
            "minified": "composer/2.0",
            "packages": { "acme/demo": [
                { "name": "acme/demo", "version": "3.0.0", "version_normalized": "3.0.0.0",
                  "time": "2026-11-29T10:00:00+00:00", "require": { "php": ">=8.2" },
                  "extra": { "x": 1 }, "dist": { "reference": "c3" } },
                { "version": "2.1.0", "version_normalized": "2.1.0.0",
                  "time": "2026-11-28T10:00:00+00:00", "dist": { "reference": "b2" } },
                { "version": "2.0.0", "version_normalized": "2.0.0.0",
                  "time": "2020-01-01T00:00:00+00:00", "extra": "__unset",
                  "require": { "php": ">=7.4" }, "dist": { "reference": "a1" } },
                { "version": "1.0.0", "version_normalized": "1.0.0.0",
                  "dist": { "reference": "a0" } }
            ] },
            "security-advisories": []
        })
        .to_string()
        .into_bytes()
    }

    fn expanded(document: &[u8]) -> Vec<Value> {
        read(document, "acme/demo")
            .unwrap()
            .versions
            .into_iter()
            .map(Value::Object)
            .collect()
    }

    #[test]
    fn each_version_is_dated_by_its_time_or_unknown() {
        let times = release_times(&minified(), "acme/demo").unwrap();
        let versions: Vec<&str> = times.iter().map(|(v, _)| v.as_str()).collect();
        assert_eq!(versions, ["3.0.0.0", "2.1.0.0", "2.0.0.0", "1.0.0.0"]);
        assert!(matches!(times[0].1, Released::At(_)));
        // A minified version without its own `time` takes the one before's: still a time.
        assert!(matches!(times[3].1, Released::At(_)));
        assert!(release_times(b"{}", "acme/demo").is_err());
    }

    #[test]
    fn held_versions_go_and_the_rest_expand_as_before() {
        let original = minified();
        let out = withhold(
            &original,
            "acme/demo",
            &["3.0.0.0".to_owned(), "2.1.0.0".to_owned()],
        )
        .unwrap();
        let root: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(root["minified"], "composer/2.0");
        assert_eq!(root["security-advisories"], json!([]));
        // The first version left is written whole, with the keys it inherited.
        let first = &root["packages"]["acme/demo"][0];
        assert_eq!(first["name"], "acme/demo");
        assert_eq!(first["version"], "2.0.0");
        assert!(first.get("extra").is_none());
        // Expanded, what is left is exactly what it was.
        let before = expanded(&original);
        assert_eq!(expanded(&out), before[2..]);
        // Nothing held: the same versions.
        assert_eq!(
            expanded(&withhold(&original, "acme/demo", &[]).unwrap()),
            before
        );
    }

    #[test]
    fn unminified_metadata_stays_unminified() {
        let document = json!({ "packages": { "acme/demo": [
            { "name": "acme/demo", "version": "1.0.0", "version_normalized": "1.0.0.0" },
            { "name": "acme/demo", "version": "0.9.0", "version_normalized": "0.9.0.0" }
        ] } })
        .to_string();
        let out = withhold(document.as_bytes(), "acme/demo", &["1.0.0.0".to_owned()]).unwrap();
        let root: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(root["packages"]["acme/demo"].as_array().unwrap().len(), 1);
        assert!(root.get("minified").is_none());
    }
}
