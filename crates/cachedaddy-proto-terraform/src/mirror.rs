//! The provider network mirror protocol's two documents, written from the provider registry
//! protocol's: `index.json` from a provider's version listing, `<version>.json` from the
//! version's checksum file (or, when that cannot be had, from the listing's platforms).
//!
//! Each reads its own output again too, so a document already in the mirror's form passes.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::path::{package_file, platform_ok, version_ok};

/// A document that cannot be read.
pub(crate) type Unreadable = String;

/// `index.json` from a registry's `versions` answer (`{"versions": [{"version": ...}]}`), or
/// from an `index.json` (`{"versions": {"<version>": {}}}`).
pub(crate) fn index(body: &[u8]) -> Result<Vec<u8>, Unreadable> {
    let document: Value = serde_json::from_slice(body).map_err(|e| format!("is not JSON: {e}"))?;
    let versions: Vec<String> = match document.get("versions") {
        Some(Value::Array(listed)) => listed
            .iter()
            .filter_map(|entry| entry.get("version")?.as_str())
            .filter(|version| version_ok(version))
            .map(str::to_owned)
            .collect(),
        Some(Value::Object(listed)) => listed
            .keys()
            .filter(|version| version_ok(version))
            .cloned()
            .collect(),
        _ => return Err("has no versions".to_owned()),
    };
    let versions: Map<String, Value> = versions
        .into_iter()
        .map(|version| (version, json!({})))
        .collect();
    Ok(serde_json::to_vec(&json!({ "versions": versions })).unwrap_or_default())
}

/// One package of a version: its platform's link, and its `zh:` hash when known.
fn archive(kind: &str, version: &str, os: &str, arch: &str, sha256: Option<&str>) -> Value {
    let mut entry = Map::new();
    entry.insert(
        "url".to_owned(),
        Value::String(format!(
            "{version}/{}",
            package_file(kind, version, os, arch)
        )),
    );
    if let Some(sha256) = sha256 {
        entry.insert("hashes".to_owned(), json!([format!("zh:{sha256}")]));
    }
    Value::Object(entry)
}

/// The platforms a checksum file (`sha256sum`'s format: a SHA-256 in hex, two spaces or a space
/// and `*`, the file name) lists for `version`, with their SHA-256: the `.zip` files named
/// `<anything>_<version>_<os>_<arch>.zip`.
pub(crate) fn sums(text: &str, version: &str) -> BTreeMap<(String, String), String> {
    let suffix = format!("_{version}_");
    let mut found = BTreeMap::new();
    for line in text.lines() {
        let Some((hex, name)) = line.split_once(' ') else {
            continue;
        };
        let name = name.strip_prefix([' ', '*']).unwrap_or(name).trim_end();
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Some(platform) = name
            .strip_suffix(".zip")
            .and_then(|stem| stem.rsplit_once(&suffix))
            .map(|(_, platform)| platform)
        else {
            continue;
        };
        let Some((os, arch)) = platform.split_once('_') else {
            continue;
        };
        if platform_ok(os) && platform_ok(arch) {
            found
                .entry((os.to_owned(), arch.to_owned()))
                .or_insert_with(|| hex.to_ascii_lowercase());
        }
    }
    found
}

/// `<version>.json` for `kind`'s `version` from a checksum file, a registry's `versions`
/// answer, or a `<version>.json`.
pub(crate) fn version(body: &[u8], kind: &str, version: &str) -> Result<Vec<u8>, Unreadable> {
    let text = std::str::from_utf8(body).map_err(|_| "is not UTF-8".to_owned())?;
    let mut archives = Map::new();
    if text.trim_start().starts_with('{') {
        let document: Value =
            serde_json::from_str(text).map_err(|e| format!("is not JSON: {e}"))?;
        if let Some(Value::Object(listed)) = document.get("archives") {
            // A mirror document already: its packages, as the cache links them.
            for (platform, entry) in listed {
                let Some((os, arch)) = platform.split_once('_') else {
                    continue;
                };
                if !platform_ok(os) || !platform_ok(arch) {
                    continue;
                }
                let sha256 = entry
                    .get("hashes")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter_map(|hash| hash.strip_prefix("zh:"))
                    .find(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
                archives.insert(platform.clone(), archive(kind, version, os, arch, sha256));
            }
        } else {
            // A version listing: the version's platforms, without hashes.
            let listed = document
                .get("versions")
                .and_then(Value::as_array)
                .ok_or_else(|| "has no versions".to_owned())?;
            let entry = listed
                .iter()
                .find(|entry| entry.get("version").and_then(Value::as_str) == Some(version))
                .ok_or_else(|| format!("does not list version {version}"))?;
            for platform in entry
                .get("platforms")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let os = platform.get("os").and_then(Value::as_str).unwrap_or("");
                let arch = platform.get("arch").and_then(Value::as_str).unwrap_or("");
                if platform_ok(os) && platform_ok(arch) {
                    archives.insert(
                        format!("{os}_{arch}"),
                        archive(kind, version, os, arch, None),
                    );
                }
            }
        }
    } else {
        for ((os, arch), sha256) in sums(text, version) {
            archives.insert(
                format!("{os}_{arch}"),
                archive(kind, version, &os, &arch, Some(&sha256)),
            );
        }
        if archives.is_empty() {
            return Err(format!("names no package of version {version}"));
        }
    }
    Ok(serde_json::to_vec(&json!({ "archives": archives })).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{index, sums, version};

    const SUMS: &str = "\
7b9c7b16f118fbc2b05a983817b8ce2f86df125857966ad356353baf4bff5c0a  terraform-provider-null_3.2.4_darwin_amd64.zip
c43723e8cc65bcdf5e0c92581dcbbdcbdcf18b8d2037406a5f2033b1e22de442  terraform-provider-null_3.2.4_darwin_arm64.zip
9d32ac3619cfc93eb3c4f423492a8e0f79db05fec58e449dee9b2d5873d5f69f  terraform-provider-null_3.2.4_linux_amd64.zip
78d5eefdd9e494defcb3c68d282b8f96630502cac21d1ea161f53cfe9bb483b3  terraform-provider-null_3.2.4_manifest.json
ED0FE2ACDB61330B01841FA790BE00EC6BEAAC91D41F311FB8254F74EB6A711F *terraform-provider-null_3.2.4_windows_amd64.zip
0000000000000000000000000000000000000000000000000000000000000000  terraform-provider-null_3.2.5_linux_arm64.zip
short  terraform-provider-null_3.2.4_linux_arm.zip
";

    fn parsed(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).unwrap()
    }

    #[test]
    fn index_lists_every_version_and_reads_itself() {
        let listing = br#"{"id":"hashicorp/null","versions":[
            {"version":"3.2.4","protocols":["5.0"],"platforms":[{"os":"linux","arch":"amd64"}]},
            {"version":"3.3.0-alpha1","protocols":["5.0"],"platforms":[]},
            {"version":"bad/one"},{"nothing":1}],"warnings":null}"#;
        let written = index(listing).unwrap();
        assert_eq!(
            parsed(&written),
            json!({"versions": {"3.2.4": {}, "3.3.0-alpha1": {}}})
        );
        assert_eq!(index(&written).unwrap(), written);
        assert!(index(b"[]").is_err());
        assert!(index(b"{\"versions\": 1}").is_err());
        assert!(index(b"not json").is_err());
    }

    #[test]
    fn a_checksum_file_names_each_platform_s_zip() {
        let found = sums(SUMS, "3.2.4");
        let platforms: Vec<String> = found
            .keys()
            .map(|(os, arch)| format!("{os}_{arch}"))
            .collect();
        assert_eq!(
            platforms,
            [
                "darwin_amd64",
                "darwin_arm64",
                "linux_amd64",
                "windows_amd64"
            ]
        );
        assert_eq!(
            found[&("windows".to_owned(), "amd64".to_owned())],
            "ed0fe2acdb61330b01841fa790be00ec6beaac91d41f311fb8254f74eb6a711f"
        );
    }

    #[test]
    fn version_documents_link_the_cache_and_carry_zh_hashes() {
        let written = version(SUMS.as_bytes(), "null", "3.2.4").unwrap();
        let document = parsed(&written);
        assert_eq!(
            document["archives"]["linux_amd64"],
            json!({
                "url": "3.2.4/terraform-provider-null_3.2.4_linux_amd64.zip",
                "hashes": ["zh:9d32ac3619cfc93eb3c4f423492a8e0f79db05fec58e449dee9b2d5873d5f69f"]
            })
        );
        assert_eq!(document["archives"].as_object().unwrap().len(), 4);
        assert_eq!(version(&written, "null", "3.2.4").unwrap(), written);
        assert!(version(SUMS.as_bytes(), "null", "9.9.9").is_err());
        assert!(version(b"\xff", "null", "3.2.4").is_err());
    }

    #[test]
    fn a_version_listing_gives_the_platforms_without_hashes() {
        let listing = br#"{"versions":[{"version":"3.2.4","platforms":[
            {"os":"linux","arch":"amd64"},{"os":"darwin","arch":"arm64"},{"os":"Bad","arch":"x"}]}]}"#;
        let document = parsed(&version(listing, "null", "3.2.4").unwrap());
        assert_eq!(
            document,
            json!({"archives": {
                "darwin_arm64": {"url": "3.2.4/terraform-provider-null_3.2.4_darwin_arm64.zip"},
                "linux_amd64": {"url": "3.2.4/terraform-provider-null_3.2.4_linux_amd64.zip"}
            }})
        );
        assert!(version(listing, "null", "1.0.0").is_err());
    }
}
