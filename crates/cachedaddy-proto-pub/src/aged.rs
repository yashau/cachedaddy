//! A minimum release age for a pub repository (design.md, *Minimum release age*, *pub*): each
//! version is dated by its `published` time, which pub.dev gives every version of a package's
//! listing and its version document. The repository spec v2 does not name the field, so a
//! repository that sends none dates nothing: a version without `published` is let through,
//! never held. One whose `published` cannot be read is of unknown time, and held.
//!
//! A listing is written again without its held versions, every other byte of each version kept;
//! when `latest` is held, it becomes the newest version left (a release before a pre-release,
//! a version not retracted before one that is). A version document of a held version, and a
//! listing that keeps no version at all, are refused.

use std::time::SystemTime;

use cachedaddy_api::{Error, Released, Result, SemVer, rfc3339};
use serde_json::value::RawValue;

use crate::listing::{Members, invalid, object};

/// The time a version without `published` is taken to be released at: long before any cutoff,
/// so it is never held (the field is pub.dev's own, which other repositories may not send).
const UNDATED: Released = Released::At(SystemTime::UNIX_EPOCH);

/// One VERSION object: its `version`, and when it was published.
fn dated(raw: &RawValue) -> Result<Option<(String, Released)>> {
    let members: Members<'_> = serde_json::from_str(raw.get()).map_err(invalid)?;
    let Some(version) = members.string("version") else {
        return Ok(None);
    };
    let released = match members.0.iter().find(|(key, _)| key == "published") {
        None => UNDATED,
        Some((_, value)) if value.get() == "null" => UNDATED,
        Some(_) => members
            .string("published")
            .and_then(|text| rfc3339(&text))
            .map_or(Released::Unknown, Released::At),
    };
    Ok(Some((version, released)))
}

/// The versions of a listing (`/api/packages/<package>`), each with its release time.
///
/// # Errors
///
/// [`Error::Invalid`] if it is not a listing: a JSON object whose `versions` is an array of
/// objects.
pub(crate) fn listing_times(document: &[u8]) -> Result<Vec<(String, Released)>> {
    let top: Members<'_> = serde_json::from_slice(document).map_err(invalid)?;
    let Some((_, versions)) = top.0.iter().find(|(key, _)| key == "versions") else {
        return Ok(Vec::new());
    };
    let versions: Vec<&RawValue> = serde_json::from_str(versions.get()).map_err(invalid)?;
    let mut times = Vec::with_capacity(versions.len());
    for version in versions {
        times.extend(dated(version)?);
    }
    Ok(times)
}

/// The version a version document (`/api/packages/<package>/versions/<version>`) is, with its
/// release time.
///
/// # Errors
///
/// [`Error::Invalid`] if it is not a JSON object.
pub(crate) fn version_times(document: &[u8]) -> Result<Vec<(String, Released)>> {
    let raw: &RawValue = serde_json::from_slice(document).map_err(invalid)?;
    Ok(dated(raw)?.into_iter().collect())
}

/// A version left in a listing, for choosing `latest`: its `version` and whether it is
/// retracted.
fn named(raw: &RawValue) -> Result<Option<(String, bool)>> {
    let members: Members<'_> = serde_json::from_str(raw.get()).map_err(invalid)?;
    let retracted = members
        .0
        .iter()
        .any(|(key, value)| key == "retracted" && value.get() == "true");
    Ok(members
        .string("version")
        .map(|version| (version, retracted)))
}

/// How a version ranks as `latest`: one not retracted above one that is, a release above a
/// pre-release, then by semantic version; `None`, below all, for one semantic versioning cannot
/// read.
fn rank(named: Option<&(String, bool)>) -> Option<(bool, bool, SemVer<'_>)> {
    let (version, retracted) = named?;
    let semver = SemVer::parse(version)?;
    Some((!retracted, !semver.is_prerelease(), semver))
}

/// A listing without the versions in `held`, `latest` moved to the newest version left when it
/// is held.
///
/// # Errors
///
/// [`Error::NotFound`] when every version is held. [`Error::Invalid`] if it is not a listing.
pub(crate) fn withhold_listing(document: &[u8], held: &[String]) -> Result<Vec<u8>> {
    let top: Members<'_> = serde_json::from_slice(document).map_err(invalid)?;
    let is_held = |raw: &RawValue| -> Result<bool> {
        let members: Members<'_> = serde_json::from_str(raw.get()).map_err(invalid)?;
        Ok(members
            .string("version")
            .is_some_and(|version| held.contains(&version)))
    };
    let mut kept: Vec<&RawValue> = Vec::new();
    let mut versions_text = None;
    for (key, raw) in &top.0 {
        if key == "versions" {
            let versions: Vec<&RawValue> = serde_json::from_str(raw.get()).map_err(invalid)?;
            for version in versions {
                if !is_held(version)? {
                    kept.push(version);
                }
            }
            let mut joined = String::with_capacity(raw.get().len());
            joined.push('[');
            for (index, version) in kept.iter().enumerate() {
                if index > 0 {
                    joined.push(',');
                }
                joined.push_str(version.get());
            }
            joined.push(']');
            versions_text = Some(joined);
        }
    }
    if versions_text.is_some() && kept.is_empty() {
        return Err(Error::NotFound);
    }
    // `latest` when it is held: the newest version left, as the repository would name it.
    let mut latest = None;
    for (key, raw) in &top.0 {
        if key == "latest" && raw.get().trim_start().starts_with('{') && is_held(raw)? {
            let names = kept
                .iter()
                .copied()
                .map(named)
                .collect::<Result<Vec<_>>>()?;
            let mut best: Option<usize> = None;
            for (index, name) in names.iter().enumerate() {
                // Later in the listing wins a tie, as the repository lists versions in order.
                if best.is_none_or(|other| rank(name.as_ref()) >= rank(names[other].as_ref())) {
                    best = Some(index);
                }
            }
            let index = best.ok_or(Error::NotFound)?;
            latest = Some(kept[index].get().to_owned());
        }
    }
    let mut out = Vec::with_capacity(document.len());
    object(
        &mut out,
        top.0.iter().filter_map(|(key, raw)| {
            let value = match key.as_str() {
                "versions" => versions_text.as_deref()?,
                "latest" => latest.as_deref().unwrap_or(raw.get()),
                _ => raw.get(),
            };
            Some((key.as_str(), value))
        }),
    );
    Ok(out)
}

#[cfg(test)]
#[path = "aged_tests.rs"]
mod tests;
