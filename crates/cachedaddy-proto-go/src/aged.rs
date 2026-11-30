//! A minimum release age for Go modules.
//!
//! The GOPROXY protocol dates a version only in its `.info` (`Time`, "the commit time", optional;
//! the Go modules reference): `@v/list` lists versions alone. So a list is dated by the `.info` of
//! its versions, fetched through the cache (each immutable, fetched once ever), from the newest
//! down: resolving `latest` or an upgrade the go command takes the highest release in the list,
//! else the highest pre-release, so once the newest release old enough is found, nothing below it
//! can be chosen over it, and those versions are listed as they are (asked for by name, they are
//! still judged, as artefacts). A pseudo-version carries its commit time in its name (the
//! reference: "the UTC time the revision was created"), so it needs no `.info`.
//!
//! The time is the commit's, not when the version reached the proxy: a tag pushed today on an old
//! commit counts as old. The protocol gives nothing else.

use std::collections::HashMap;
use std::time::SystemTime;

use cachedaddy_api::{Document, Error, Released, Result, SemVer, Source, Sourced, rfc3339};
use serde::Deserialize;

/// How many `.info` files are asked for at once while walking a list down.
const BATCH: usize = 16;

/// The `.info` document (`{"Version", "Time"}`).
#[derive(Deserialize)]
struct Info {
    #[serde(rename = "Version")]
    version: String,
    #[serde(rename = "Time", default)]
    time: Option<String>,
}

/// A version and its release time, from an `.info` document.
pub(crate) fn info(document: &Document) -> Result<(String, Released)> {
    let info: Info = serde_json::from_slice(&document.body)
        .map_err(|error| Error::Invalid(format!("a version's .info cannot be read: {error}")))?;
    let released = info
        .time
        .as_deref()
        .and_then(rfc3339)
        .map_or(Released::Unknown, Released::At);
    Ok((info.version, released))
}

/// A version with its `!` case encoding (`module.EscapeVersion`): each uppercase letter as `!`
/// and its lowercase.
pub(crate) fn escape_version(version: &str) -> String {
    let mut out = String::with_capacity(version.len());
    for c in version.chars() {
        if c.is_ascii_uppercase() {
            out.push('!');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The `.info` of `version` of the module whose case-encoded path is `escaped`.
pub(crate) fn info_source(escaped: &str, version: &str) -> Source {
    Source::path(format!("/{escaped}/@v/{}.info", escape_version(version)))
}

/// A version's precedence, without its `v` and `+incompatible`.
fn semver(version: &str) -> Option<SemVer<'_>> {
    SemVer::parse(version.strip_prefix('v')?)
}

/// The commit time a pseudo-version names (`v0.0.0-20191109021931-daa7c04131f5`,
/// `v1.2.4-0.20191109021931-daa7c04131f5`, `v1.2.3-pre.0.20191109021931-daa7c04131f5`): the
/// fourteen digits before its revision, in UTC. `None` for any other version.
pub(crate) fn pseudo_time(version: &str) -> Option<SystemTime> {
    let version = version.strip_suffix("+incompatible").unwrap_or(version);
    let (rest, revision) = version.rsplit_once('-')?;
    if revision.len() < 12 || !revision.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let stamp = rest.get(rest.len().checked_sub(14)?..)?;
    let before = rest.as_bytes().get(rest.len().checked_sub(15)?)?;
    let base = &rest[..rest.len() - 15];
    let shape = (*before == b'-' && base.ends_with(".0.0"))
        || (*before == b'.'
            && (base.ends_with("-0") || (base.ends_with(".0") && base.contains('-'))));
    if !shape || !stamp.bytes().all(|b| b.is_ascii_digit()) || semver(version).is_none() {
        return None;
    }
    rfc3339(&format!(
        "{}-{}-{}T{}:{}:{}Z",
        &stamp[0..4],
        &stamp[4..6],
        &stamp[6..8],
        &stamp[8..10],
        &stamp[10..12],
        &stamp[12..14]
    ))
}

/// The versions of a list document, in its order, those that are versions at all.
pub(crate) fn listed(document: &Document) -> Vec<String> {
    String::from_utf8_lossy(&document.body)
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| line.split_whitespace().next().unwrap_or(line).to_owned())
        .collect()
}

/// What the walk down a list has dated, and what it still needs.
pub(crate) struct Walk {
    /// The versions judged, newest first: down to and including the newest release no newer
    /// than the cutoff.
    pub(crate) versions: Vec<(String, Released)>,
    /// The `.info` documents still needed.
    pub(crate) more: Vec<Source>,
}

/// Walks `versions` from the newest down, dating each by its `.info` among `sources`, until the
/// newest release old enough; the first versions with no `.info` yet are asked for, a batch at
/// a time. A version that is not semantic is not judged here.
pub(crate) fn walk(
    escaped: &str,
    versions: &[String],
    sources: &[Sourced],
    cutoff: SystemTime,
) -> Result<Walk> {
    let mut dated: HashMap<String, Released> = HashMap::new();
    for sourced in sources {
        // The list itself is a source of `@latest`'s; only the `.info` files date versions.
        if sourced.source.path.ends_with("/@v/list") {
            continue;
        }
        if let Some(document) = &sourced.document {
            let (version, released) = info(document)?;
            dated.insert(version, released);
        }
    }
    let mut ordered: Vec<(SemVer<'_>, &str)> = versions
        .iter()
        .filter_map(|v| semver(v).map(|parsed| (parsed, v.as_str())))
        .collect();
    ordered.sort_by(|a, b| b.0.cmp(&a.0));
    let mut walk = Walk {
        versions: Vec::new(),
        more: Vec::new(),
    };
    for (parsed, version) in ordered {
        let released = if let Some(released) = dated.get(version) {
            *released
        } else {
            let asked = sources
                .iter()
                .any(|s| s.source.path == info_source(escaped, version).path);
            if !asked {
                walk.more.push(info_source(escaped, version));
                if walk.more.len() == BATCH {
                    return Ok(walk);
                }
                continue;
            }
            // Upstream has no `.info` for a version its list names: no time.
            Released::Unknown
        };
        walk.versions.push((version.to_owned(), released));
        let old_enough = matches!(released, Released::At(at) if at <= cutoff);
        if old_enough && !parsed.is_prerelease() && walk.more.is_empty() {
            break;
        }
    }
    Ok(walk)
}

/// The list without the held versions, in its order.
pub(crate) fn withhold_list(document: &Document, held: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for version in listed(document) {
        if !held.contains(&version) {
            out.extend_from_slice(version.as_bytes());
            out.push(b'\n');
        }
    }
    out
}

/// The `.info` of the version the go command would take from what is left: the highest release,
/// else the highest pre-release, among the dated versions not held (`@latest`'s retarget).
pub(crate) fn newest_left<'a>(
    escaped: &str,
    dated: &[(String, Released)],
    held: &[String],
    sources: &'a [Sourced],
) -> Option<&'a Document> {
    let left: Vec<(SemVer<'_>, &str)> = dated
        .iter()
        .filter(|(version, _)| !held.contains(version))
        .filter_map(|(version, _)| semver(version).map(|parsed| (parsed, version.as_str())))
        .collect();
    let best = left
        .iter()
        .filter(|(parsed, _)| !parsed.is_prerelease())
        .max_by(|a, b| a.0.cmp(&b.0))
        .or_else(|| left.iter().max_by(|a, b| a.0.cmp(&b.0)))?;
    let path = info_source(escaped, best.1).path;
    sources
        .iter()
        .find(|s| s.source.path == path)
        .and_then(|s| s.document.as_ref())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use cachedaddy_api::{Bytes, Document, Headers, Released, Source, Sourced};

    use super::{escape_version, info, listed, newest_left, pseudo_time, walk, withhold_list};

    const DAY: Duration = Duration::from_hours(24);

    fn document(text: &str) -> Document {
        Document {
            headers: Headers::new(),
            body: Bytes::from(text.to_owned()),
        }
    }

    fn info_doc(version: &str, at: SystemTime) -> Document {
        let seconds = at.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        // RFC 3339 by hand: whole days from 1970 are enough here.
        let days = seconds / 86_400;
        assert_eq!(seconds % 86_400, 0);
        let date = civil(days);
        document(&format!(
            "{{\"Version\":\"{version}\",\"Time\":\"{date}T00:00:00Z\"}}"
        ))
    }

    fn civil(days: u64) -> String {
        let mut year = 1970;
        let mut left = days;
        loop {
            let length = if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
                366
            } else {
                365
            };
            if left < length {
                break;
            }
            left -= length;
            year += 1;
        }
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let months = [
            31,
            if leap { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        let mut month = 0;
        while left >= months[month] {
            left -= months[month];
            month += 1;
        }
        format!("{year:04}-{:02}-{:02}", month + 1, left + 1)
    }

    fn sourced(path: &str, document: Option<Document>) -> Sourced {
        Sourced {
            source: Source::path(path),
            document,
        }
    }

    #[test]
    fn pseudo_versions_carry_their_commit_time() {
        let at = |text| cachedaddy_api::rfc3339(text).unwrap();
        assert_eq!(
            pseudo_time("v0.0.0-20191109021931-daa7c04131f5"),
            Some(at("2019-11-09T02:19:31Z"))
        );
        assert_eq!(
            pseudo_time("v1.2.4-0.20191109021931-daa7c04131f5"),
            Some(at("2019-11-09T02:19:31Z"))
        );
        assert_eq!(
            pseudo_time("v1.2.3-pre.0.20191109021931-daa7c04131f5+incompatible"),
            Some(at("2019-11-09T02:19:31Z"))
        );
        for release in [
            "v1.2.3",
            "v1.2.3-rc.1",
            "v1.0.0-20191109021931",
            "v1.2.3-beta-daa7c04131f5",
        ] {
            assert_eq!(pseudo_time(release), None, "{release}");
        }
    }

    #[test]
    fn an_info_names_its_version_and_time() {
        let (version, released) = info(&document(
            r#"{"Version":"v1.2.3","Time":"2026-11-29T00:00:00Z","Origin":{}}"#,
        ))
        .unwrap();
        assert_eq!(version, "v1.2.3");
        assert!(matches!(released, Released::At(_)));
        let (_, released) = info(&document(r#"{"Version":"v1.2.3"}"#)).unwrap();
        assert_eq!(released, Released::Unknown);
        assert_eq!(escape_version("v1.0.0-RC1"), "v1.0.0-!r!c1");
    }

    #[test]
    fn a_list_is_dated_from_the_newest_down_to_the_newest_old_release() {
        let now = SystemTime::UNIX_EPOCH + DAY * 20_000;
        let cutoff = now - DAY * 3;
        let list = document("v1.0.0\nv1.1.0\nv1.2.0\nv1.3.0-rc.1\nv1.2.1\nnot-a-version\n");
        let versions = listed(&list);
        // Nothing dated yet: the newest batch is asked for, newest first.
        let first = walk("example.com/m", &versions, &[], cutoff).unwrap();
        assert_eq!(first.versions.len(), 0);
        let asked: Vec<&str> = first.more.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(
            asked,
            [
                "/example.com/m/@v/v1.3.0-rc.1.info",
                "/example.com/m/@v/v1.2.1.info",
                "/example.com/m/@v/v1.2.0.info",
                "/example.com/m/@v/v1.1.0.info",
                "/example.com/m/@v/v1.0.0.info",
            ]
        );
        // v1.3.0-rc.1 and v1.2.1 are new, v1.2.0 old: the walk stops there.
        let sources = vec![
            sourced(
                "/example.com/m/@v/v1.3.0-rc.1.info",
                Some(info_doc("v1.3.0-rc.1", now - DAY)),
            ),
            sourced(
                "/example.com/m/@v/v1.2.1.info",
                Some(info_doc("v1.2.1", now - DAY)),
            ),
            sourced(
                "/example.com/m/@v/v1.2.0.info",
                Some(info_doc("v1.2.0", now - DAY * 10)),
            ),
            sourced("/example.com/m/@v/v1.1.0.info", None),
            sourced(
                "/example.com/m/@v/v1.0.0.info",
                Some(info_doc("v1.0.0", now - DAY * 100)),
            ),
        ];
        let done = walk("example.com/m", &versions, &sources, cutoff).unwrap();
        assert_eq!(done.more.len(), 0);
        let judged: Vec<&str> = done.versions.iter().map(|(v, _)| v.as_str()).collect();
        assert_eq!(judged, ["v1.3.0-rc.1", "v1.2.1", "v1.2.0"]);
        let held = vec!["v1.3.0-rc.1".to_owned(), "v1.2.1".to_owned()];
        assert_eq!(
            String::from_utf8(withhold_list(&list, &held)).unwrap(),
            "v1.0.0\nv1.1.0\nv1.2.0\nnot-a-version\n"
        );
        // `@latest` moves to the newest release left.
        let latest = newest_left("example.com/m", &done.versions, &held, &sources).unwrap();
        assert_eq!(info(latest).unwrap().0, "v1.2.0");
    }

    #[test]
    fn a_version_whose_info_is_missing_is_of_unknown_time() {
        let now = SystemTime::UNIX_EPOCH + DAY * 20_000;
        let versions = vec!["v2.0.0".to_owned(), "v1.0.0".to_owned()];
        let sources = vec![
            sourced("/example.com/m/@v/v2.0.0.info", None),
            sourced(
                "/example.com/m/@v/v1.0.0.info",
                Some(info_doc("v1.0.0", now - DAY * 10)),
            ),
        ];
        let done = walk("example.com/m", &versions, &sources, now - DAY * 3).unwrap();
        assert_eq!(done.versions[0], ("v2.0.0".to_owned(), Released::Unknown));
        assert_eq!(done.versions.len(), 2);
    }
}
