//! A gem's info file (`/info/<gem>`, the compact index guide's *info File Format*): opaque lines
//! up to `---`, then one line per version,
//!
//! ```text
//! VERSION[-SUFFIX] [DEPENDENCY[,DEPENDENCY...]]|REQUIREMENT[,REQUIREMENT...]
//! ```
//!
//! whose requirements always hold `checksum:<sha256 of the .gem>`, and in the format's version 2
//! (RubyGems.org's) `created_at:<UTC time the version was published>`. Read here for the
//! checksum of a gem the cache fetches, for the release times of a minimum release age, and
//! written again without the held versions' lines, every other byte kept.

use std::collections::HashSet;
use std::time::SystemTime;

use base64::Engine as _;
use cachedaddy_api::{Checksum, Error, Released, Result, rfc3339};
use md5::Digest as _;

/// One version's line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Line<'a> {
    /// `VERSION[-SUFFIX]`, as the gem's file name has it after `<name>-`.
    pub version: &'a str,
    /// The `checksum` requirement, if the line has one.
    pub checksum: Option<&'a str>,
    /// The `created_at` requirement, if the line has one.
    pub created_at: Option<&'a str>,
}

/// Reads one version's line.
fn line(text: &str) -> Result<Line<'_>> {
    let bad = || Error::Invalid(format!("an info line cannot be read: {text:?}"));
    // The version ends at the first space; the requirements follow the `|`, which neither a
    // version nor a dependency holds.
    let (version, rest) = text.split_once(' ').ok_or_else(bad)?;
    let (_, requirements) = rest.split_once('|').ok_or_else(bad)?;
    if version.is_empty() {
        return Err(bad());
    }
    let mut found = Line {
        version,
        checksum: None,
        created_at: None,
    };
    for requirement in requirements.split(',') {
        // A value may hold `:` (a time does), never a key.
        match requirement.split_once(':') {
            Some(("checksum", value)) => found.checksum = Some(value),
            Some(("created_at", value)) => found.created_at = Some(value),
            _ => {}
        }
    }
    Ok(found)
}

/// The file split at its `---` line: the opaque head (with that line) and each version's line,
/// with its line ending.
fn parts(document: &[u8]) -> Result<(&str, Vec<&str>)> {
    let text = std::str::from_utf8(document)
        .map_err(|error| Error::Invalid(format!("the info file is not UTF-8: {error}")))?;
    let mut head = 0;
    let mut found = false;
    for line in text.split_inclusive('\n') {
        head += line.len();
        if line.trim_end() == "---" {
            found = true;
            break;
        }
    }
    if !found {
        return Err(Error::Invalid("the info file has no `---` line".to_owned()));
    }
    let lines = text[head..]
        .split_inclusive('\n')
        .filter(|line| !line.trim().is_empty())
        .collect();
    Ok((&text[..head], lines))
}

/// Each version's line of an info file.
///
/// # Errors
///
/// [`Error::Invalid`] if it is not an info file.
pub(crate) fn lines(document: &[u8]) -> Result<Vec<Line<'_>>> {
    parts(document)?
        .1
        .into_iter()
        .map(|text| line(text.trim_end()))
        .collect()
}

/// The checksum the info file gives the gem of `version` (`VERSION[-SUFFIX]`), if it lists it
/// with one.
pub(crate) fn checksum(document: &[u8], version: &str) -> Option<Checksum> {
    lines(document)
        .ok()?
        .into_iter()
        .find(|line| line.version == version)
        .and_then(|line| line.checksum)
        .filter(|hex| hex.len() == 64)
        .and_then(Checksum::from_hex)
}

/// Each version with its `created_at`, or unknown when it has none (the format's version 1, as
/// some gem servers still serve it).
///
/// # Errors
///
/// [`Error::Invalid`] if it is not an info file.
pub(crate) fn release_times(document: &[u8]) -> Result<Vec<(String, Released)>> {
    Ok(lines(document)?
        .into_iter()
        .map(|line| {
            let released: Option<SystemTime> = line.created_at.and_then(rfc3339);
            (
                line.version.to_owned(),
                released.map_or(Released::Unknown, Released::At),
            )
        })
        .collect())
}

/// The info file without the lines of the versions in `held`; its head and every other line
/// kept byte for byte.
///
/// # Errors
///
/// [`Error::Invalid`] if it is not an info file.
pub(crate) fn withhold(document: &[u8], held: &[String]) -> Result<Vec<u8>> {
    let held: HashSet<&str> = held.iter().map(String::as_str).collect();
    let (opaque, lines) = parts(document)?;
    let mut out = Vec::with_capacity(document.len());
    out.extend_from_slice(opaque.as_bytes());
    for text in lines {
        if !held.contains(line(text.trim_end())?.version) {
            out.extend_from_slice(text.as_bytes());
        }
    }
    Ok(out)
}

/// The `ETag` a compact index file is served with: the MD5 of its bytes in lowercase hex,
/// quoted, as RubyGems.org serves it and as Bundler 2.4 checks it.
pub(crate) fn etag(body: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut etag = String::with_capacity(34);
    etag.push('"');
    for byte in md5::Md5::digest(body) {
        let _ = write!(etag, "{byte:02x}");
    }
    etag.push('"');
    etag
}

/// The `Repr-Digest` of a compact index file (RFC 9530): its SHA-256, base64 in a structured
/// field byte sequence, which Bundler checks a file it appended to against.
pub(crate) fn repr_digest(body: &[u8]) -> String {
    format!(
        "sha-256=:{}:",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(body))
    )
}
