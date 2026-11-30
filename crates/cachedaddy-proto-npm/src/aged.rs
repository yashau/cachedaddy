//! A minimum release age for npm: release times from the full packument's `time`, and the
//! packument written again without the versions still held, in the shape the request asks for.
//!
//! Only the full packument has times (`time.<version>`, the registry's package metadata docs);
//! the abbreviated one has `modified` alone. So every request about a package is served from its
//! full packument: the full one filtered; the abbreviated one built from it, with the fields the
//! abbreviated format lists for each version; a version document as its `versions.<version>`; the
//! dist-tags as the packument's, retargeted. One upstream document serves all four.
//!
//! Members are copied as upstream wrote them (each value's JSON text, keys in order); only what is
//! held is left out, and `dist-tags` rewritten.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use cachedaddy_api::{Error, Released, Result, SemVer, rfc3339};
use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize as _};
use serde_json::value::RawValue;

/// What a request is served from the full packument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum View {
    /// The full packument.
    Full,
    /// The abbreviated one (`application/vnd.npm.install-v1+json`).
    Abbreviated,
    /// One version's document, by version or dist-tag (`/<name>/<spec>`).
    Version(String),
    /// The dist-tags (`/-/package/<name>/dist-tags`).
    DistTags,
}

/// The fields of an abbreviated version object (the registry's package metadata docs, the
/// "abbreviated version object"), in the order written; `hasInstallScript` is worked out.
const ABBREVIATED_FIELDS: [&str; 18] = [
    "name",
    "version",
    "deprecated",
    "dependencies",
    "acceptDependencies",
    "optionalDependencies",
    "devDependencies",
    "bundleDependencies",
    "peerDependencies",
    "peerDependenciesMeta",
    "bin",
    "directories",
    "dist",
    "engines",
    "_hasShrinkwrap",
    "funding",
    "cpu",
    "os",
];

/// The dependency maps the registry leaves out of an abbreviated version when they are empty.
const DEPENDENCY_MAPS: [&str; 4] = [
    "dependencies",
    "optionalDependencies",
    "devDependencies",
    "peerDependencies",
];

/// The lifecycle scripts that make a version's `hasInstallScript` true.
const INSTALL_SCRIPTS: [&str; 3] = ["preinstall", "install", "postinstall"];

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

impl Members<'_> {
    fn get(&self, key: &str) -> Option<&RawValue> {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| *value)
    }
}

/// Writes `{"key":value,...}`.
fn object<'a>(out: &mut Vec<u8>, members: impl IntoIterator<Item = (&'a str, &'a str)>) {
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

fn invalid(error: impl fmt::Display) -> Error {
    Error::Invalid(format!("the registry's packument cannot be read: {error}"))
}

fn members(raw: &RawValue) -> Result<Members<'_>> {
    serde_json::from_str(raw.get()).map_err(invalid)
}

/// The release time of every version of a full packument: `time.<version>`, or unknown.
#[expect(
    clippy::zero_sized_map_values,
    reason = "only the versions' names are read"
)]
pub(crate) fn release_times(document: &[u8]) -> Result<Vec<(String, Released)>> {
    #[derive(Deserialize)]
    struct Times {
        #[serde(default)]
        versions: BTreeMap<String, IgnoredAny>,
        #[serde(default)]
        time: BTreeMap<String, serde_json::Value>,
    }
    let times: Times = serde_json::from_slice(document).map_err(invalid)?;
    Ok(times
        .versions
        .into_keys()
        .map(|version| {
            let released = times
                .time
                .get(&version)
                .and_then(serde_json::Value::as_str)
                .and_then(rfc3339)
                .map_or(Released::Unknown, Released::At);
            (version, released)
        })
        .collect())
}

/// The full packument `document` without the versions in `held`, as `view` asks.
///
/// # Errors
///
/// [`Error::NotFound`] for a version document whose version is held, or whose tag names no
/// version left; [`Error::Invalid`] if the document is not a packument.
pub(crate) fn withhold(document: &[u8], held: &[String], view: &View) -> Result<Vec<u8>> {
    let held: HashSet<&str> = held.iter().map(String::as_str).collect();
    let text = std::str::from_utf8(document).map_err(invalid)?;
    let top: Members<'_> = serde_json::from_str(text).map_err(invalid)?;
    let versions = match top.get("versions") {
        Some(raw) => members(raw)?,
        None => Members(Vec::new()),
    };
    let kept: Vec<(&str, &RawValue)> = versions
        .0
        .iter()
        .filter(|(version, _)| !held.contains(version.as_str()))
        .map(|(version, raw)| (version.as_str(), *raw))
        .collect();
    let tags = match top.get("dist-tags") {
        Some(raw) => {
            let tags: BTreeMap<String, String> =
                serde_json::from_str(raw.get()).map_err(invalid)?;
            let names: Vec<&str> = kept.iter().map(|(version, _)| *version).collect();
            retarget(&tags, &held, &names)
        }
        None => Vec::new(),
    };
    let tags_json = serde_json::to_string(&tags.iter().cloned().collect::<serde_json::Map<_, _>>())
        .map_err(invalid)?;
    let mut out = Vec::with_capacity(document.len());
    match view {
        View::DistTags => out.extend_from_slice(tags_json.as_bytes()),
        View::Version(spec) => {
            let version = tags
                .iter()
                .find(|(tag, _)| tag == spec)
                .and_then(|(_, version)| version.as_str())
                .unwrap_or(spec);
            let (_, raw) = kept
                .iter()
                .find(|(name, _)| *name == version)
                .ok_or(Error::NotFound)?;
            out.extend_from_slice(raw.get().as_bytes());
        }
        View::Full => {
            let versions_json = joined(&kept);
            let time_json = match top.get("time") {
                Some(raw) => {
                    let time = members(raw)?;
                    let mut out = Vec::new();
                    object(
                        &mut out,
                        time.0
                            .iter()
                            .filter(|(key, _)| !held.contains(key.as_str()))
                            .map(|(key, value)| (key.as_str(), value.get())),
                    );
                    Some(String::from_utf8(out).map_err(invalid)?)
                }
                None => None,
            };
            object(
                &mut out,
                top.0.iter().map(|(key, value)| {
                    let value = match key.as_str() {
                        "versions" => versions_json.as_str(),
                        "dist-tags" => tags_json.as_str(),
                        "time" => time_json.as_deref().unwrap_or(value.get()),
                        _ => value.get(),
                    };
                    (key.as_str(), value)
                }),
            );
        }
        View::Abbreviated => {
            let mut abbreviated = Vec::new();
            for (version, raw) in &kept {
                abbreviated.push((*version, abbreviate(raw)?));
            }
            let versions_json = {
                let mut out = Vec::new();
                object(
                    &mut out,
                    abbreviated.iter().map(|(v, raw)| (*v, raw.as_str())),
                );
                String::from_utf8(out).map_err(invalid)?
            };
            let modified = top
                .get("time")
                .map(members)
                .transpose()?
                .and_then(|time| time.get("modified").map(|raw| raw.get().to_owned()));
            let mut fields: Vec<(&str, &str)> = Vec::new();
            if let Some(name) = top.get("name") {
                fields.push(("name", name.get()));
            }
            if let Some(modified) = &modified {
                fields.push(("modified", modified));
            }
            fields.push(("dist-tags", &tags_json));
            fields.push(("versions", &versions_json));
            object(&mut out, fields);
        }
    }
    Ok(out)
}

fn joined(kept: &[(&str, &RawValue)]) -> String {
    let mut out = Vec::new();
    object(&mut out, kept.iter().map(|(key, raw)| (*key, raw.get())));
    String::from_utf8(out).unwrap_or_default()
}

/// An abbreviated version object from a full one.
#[expect(clippy::zero_sized_map_values, reason = "only the maps' keys are read")]
fn abbreviate(raw: &RawValue) -> Result<String> {
    let version = members(raw)?;
    let mut fields: Vec<(&str, &str)> = Vec::new();
    for field in ABBREVIATED_FIELDS {
        let Some(value) = version.get(field) else {
            continue;
        };
        let empty_map = DEPENDENCY_MAPS.contains(&field)
            && serde_json::from_str::<BTreeMap<String, IgnoredAny>>(value.get())
                .is_ok_and(|map| map.is_empty());
        if !empty_map {
            fields.push((field, value.get()));
        }
    }
    let scripts: BTreeMap<String, IgnoredAny> = version
        .get("scripts")
        .and_then(|raw| serde_json::from_str(raw.get()).ok())
        .unwrap_or_default();
    if INSTALL_SCRIPTS
        .iter()
        .any(|script| scripts.contains_key(*script))
    {
        fields.push(("hasInstallScript", "true"));
    }
    let mut out = Vec::new();
    object(&mut out, fields);
    String::from_utf8(out).map_err(invalid)
}

/// The dist-tags with none naming a held version: `latest` moves to the newest version left that
/// is not a pre-release and is no newer than the one it named (so a tag never moves forward to
/// a version its maintainers did not tag), else the newest left no newer than it, else it goes;
/// any other tag naming a held version goes, so a client asking for it is told there is none.
fn retarget(
    tags: &BTreeMap<String, String>,
    held: &HashSet<&str>,
    kept: &[&str],
) -> Vec<(String, serde_json::Value)> {
    let mut out = Vec::new();
    for (tag, version) in tags {
        if !held.contains(version.as_str()) {
            out.push((tag.clone(), serde_json::Value::String(version.clone())));
            continue;
        }
        if tag != "latest" {
            continue;
        }
        let Some(ceiling) = SemVer::parse(version) else {
            continue;
        };
        let candidates: Vec<(SemVer<'_>, &str)> = kept
            .iter()
            .copied()
            .filter_map(|v| SemVer::parse(v).map(|parsed| (parsed, v)))
            .filter(|(parsed, _)| *parsed <= ceiling)
            .collect();
        let best = candidates
            .iter()
            .filter(|(parsed, _)| !parsed.is_prerelease())
            .max_by(|a, b| a.0.cmp(&b.0))
            .or_else(|| candidates.iter().max_by(|a, b| a.0.cmp(&b.0)));
        if let Some((_, version)) = best {
            out.push((
                tag.clone(),
                serde_json::Value::String((*version).to_owned()),
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use cachedaddy_api::{Error, Released};
    use serde_json::{Value, json};

    use super::{View, release_times, withhold};

    fn packument() -> Vec<u8> {
        // A full packument as the registry writes one: versions in publish order, `time` with
        // `created` and `modified`, scripts, empty dependency maps.
        json!({
            "_id": "demo",
            "name": "demo",
            "dist-tags": { "latest": "2.1.0", "next": "3.0.0-rc.1", "legacy": "1.0.0" },
            "versions": {
                "1.0.0": { "name": "demo", "version": "1.0.0", "dist": { "tarball": "t1" },
                           "dependencies": {}, "description": "first", "scripts": { "test": "x" } },
                "2.0.0": { "name": "demo", "version": "2.0.0", "dist": { "tarball": "t2" },
                           "dependencies": { "a": "^1" }, "scripts": { "postinstall": "node x" },
                           "engines": { "node": ">=18" } },
                "2.1.0-beta.1": { "name": "demo", "version": "2.1.0-beta.1", "dist": { "tarball": "t3" } },
                "2.1.0": { "name": "demo", "version": "2.1.0", "dist": { "tarball": "t4" },
                           "os": ["linux"], "readme": "long" },
                "3.0.0-rc.1": { "name": "demo", "version": "3.0.0-rc.1", "dist": { "tarball": "t5" } }
            },
            "time": {
                "created": "2020-01-01T00:00:00.000Z",
                "modified": "2026-11-29T00:00:00.000Z",
                "1.0.0": "2020-01-01T00:00:00.000Z",
                "2.0.0": "2024-01-01T00:00:00.000Z",
                "2.1.0-beta.1": "2026-11-01T00:00:00.000Z",
                "2.1.0": "2026-11-28T00:00:00.000Z",
                "3.0.0-rc.1": "2026-11-29T00:00:00.000Z"
            },
            "readme": "long"
        })
        .to_string()
        .into_bytes()
    }

    fn held(names: &[&str]) -> Vec<String> {
        names.iter().map(|&n| n.to_owned()).collect()
    }

    fn parse(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).unwrap()
    }

    #[test]
    fn every_version_is_dated_by_its_time_or_unknown() {
        let mut document = parse(&packument());
        document["time"].as_object_mut().unwrap().remove("2.1.0");
        let times = release_times(&serde_json::to_vec(&document).unwrap()).unwrap();
        let at = |seconds| Released::At(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds));
        assert!(times.contains(&("1.0.0".to_owned(), at(1_577_836_800))));
        assert!(times.contains(&("2.1.0".to_owned(), Released::Unknown)));
        assert_eq!(times.len(), 5);
        assert!(matches!(release_times(b"not json"), Err(Error::Invalid(_))));
    }

    #[test]
    fn the_full_packument_loses_held_versions_and_their_times_and_latest_moves_back() {
        let out = withhold(&packument(), &held(&["2.1.0", "3.0.0-rc.1"]), &View::Full).unwrap();
        let out = parse(&out);
        let versions: Vec<&str> = out["versions"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(versions, ["1.0.0", "2.0.0", "2.1.0-beta.1"]);
        assert!(out["time"].get("2.1.0").is_none());
        assert_eq!(out["time"]["modified"], "2026-11-29T00:00:00.000Z");
        // `latest` moves to the newest release left below it, not the pre-release; `next`,
        // naming a held version, goes; `legacy` stays.
        assert_eq!(
            out["dist-tags"],
            json!({ "latest": "2.0.0", "legacy": "1.0.0" })
        );
        // Everything else as written.
        assert_eq!(out["readme"], "long");
        assert_eq!(out["versions"]["2.0.0"]["scripts"]["postinstall"], "node x");
    }

    #[test]
    fn nothing_held_keeps_every_member_and_value() {
        let original = packument();
        let out = withhold(&original, &[], &View::Full).unwrap();
        assert_eq!(parse(&out), parse(&original));
    }

    #[test]
    fn latest_falls_back_to_a_pre_release_and_goes_when_nothing_is_left_below_it() {
        let out = withhold(
            &packument(),
            &held(&["1.0.0", "2.0.0", "2.1.0"]),
            &View::DistTags,
        )
        .unwrap();
        assert_eq!(
            parse(&out),
            json!({ "latest": "2.1.0-beta.1", "next": "3.0.0-rc.1" })
        );
        let everything = held(&["1.0.0", "2.0.0", "2.1.0-beta.1", "2.1.0", "3.0.0-rc.1"]);
        let out = withhold(&packument(), &everything, &View::DistTags).unwrap();
        assert_eq!(parse(&out), json!({}));
    }

    #[test]
    fn the_abbreviated_shape_has_the_install_fields_alone() {
        let out = withhold(&packument(), &held(&["3.0.0-rc.1"]), &View::Abbreviated).unwrap();
        let out = parse(&out);
        assert_eq!(
            out,
            json!({
                "name": "demo",
                "modified": "2026-11-29T00:00:00.000Z",
                "dist-tags": { "latest": "2.1.0", "legacy": "1.0.0" },
                "versions": {
                    "1.0.0": { "name": "demo", "version": "1.0.0", "dist": { "tarball": "t1" } },
                    "2.0.0": { "name": "demo", "version": "2.0.0", "dependencies": { "a": "^1" },
                               "dist": { "tarball": "t2" }, "engines": { "node": ">=18" },
                               "hasInstallScript": true },
                    "2.1.0-beta.1": { "name": "demo", "version": "2.1.0-beta.1", "dist": { "tarball": "t3" } },
                    "2.1.0": { "name": "demo", "version": "2.1.0", "dist": { "tarball": "t4" }, "os": ["linux"] }
                }
            })
        );
    }

    #[test]
    fn a_version_document_is_the_versions_own_or_not_found_when_held() {
        let out = withhold(
            &packument(),
            &held(&["2.1.0"]),
            &View::Version("2.0.0".into()),
        )
        .unwrap();
        assert_eq!(parse(&out)["version"], "2.0.0");
        // By tag: `latest` as retargeted.
        let out = withhold(
            &packument(),
            &held(&["2.1.0"]),
            &View::Version("latest".into()),
        )
        .unwrap();
        assert_eq!(parse(&out)["version"], "2.0.0");
        for spec in ["2.1.0", "next", "9.9.9"] {
            assert!(matches!(
                withhold(
                    &packument(),
                    &held(&["2.1.0", "3.0.0-rc.1"]),
                    &View::Version(spec.into())
                ),
                Err(Error::NotFound)
            ));
        }
    }
}
