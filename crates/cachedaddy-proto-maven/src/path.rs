//! Request paths in the Maven 2 repository layout.
//!
//! An artefact is `<groupId as directories>/<artifactId>/<baseVersion>/<artifactId>-<version>
//! [-<classifier>].<extension>` (Maven's repository layout reference); a SNAPSHOT's `version`
//! is its base version or `<base without SNAPSHOT><yyyyMMdd.HHmmss>-<build>`. Checksum files
//! (`.md5`, `.sha1`, `.sha256`, `.sha512`) and signatures (`.asc`) sit beside the file they
//! are of. `maven-metadata.xml` is at the group level (plugin prefixes), the artifact level
//! (versions) and a SNAPSHOT's version level (its timestamped files).

use std::fmt::Write as _;

use cachedaddy_api::{Error, Result};

/// The checksum files a repository publishes beside a file, by extension.
pub(crate) const CHECKSUMS: [&str; 4] = ["md5", "sha1", "sha256", "sha512"];

/// The metadata file at every level.
const METADATA: &str = "maven-metadata.xml";

/// What a path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `maven-metadata.xml` (or a checksum of it), in a SNAPSHOT version's directory or not.
    Metadata { snapshot: bool },
    /// A file of a release version, or its checksum or signature.
    Release,
    /// A file of a SNAPSHOT version, or its checksum or signature.
    Snapshot,
    /// `archetype-catalog.xml` or `.meta/prefixes.txt` at the root, or a checksum of either.
    Index,
    /// A directory (the path ends in `/`).
    Listing,
    /// Anything else.
    Other,
}

/// A request path, decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Path {
    /// The segments, percent-decoding undone.
    pub(crate) segments: Vec<String>,
    /// Whether it ends in `/`.
    pub(crate) directory: bool,
}

impl Path {
    /// Decodes a request path.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] (400) for a path not starting with `/`, an empty segment (other than a
    /// trailing `/`), a `.` or `..` segment (plain or encoded), an encoded `/`, `\` or NUL, a raw
    /// `\`, a `%` without two hex digits, or an escape that is not UTF-8.
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let rest = raw
            .strip_prefix('/')
            .ok_or_else(|| invalid("the path does not start with /"))?;
        let directory = rest.is_empty() || rest.ends_with('/');
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let mut segments = Vec::new();
        if !rest.is_empty() {
            for part in rest.split('/') {
                segments.push(segment(part)?);
            }
        }
        Ok(Self {
            segments,
            directory,
        })
    }

    /// The path as stored: `/` and the decoded segments, with the trailing `/` of a directory.
    pub(crate) fn key(&self) -> String {
        let mut key = String::new();
        for segment in &self.segments {
            key.push('/');
            key.push_str(segment);
        }
        if self.directory {
            key.push('/');
        }
        key
    }

    /// The path as sent upstream: each segment percent-encoded where RFC 3986 requires it
    /// (everything but a path segment's own characters, `pchar`).
    pub(crate) fn upstream(&self) -> String {
        let mut path = String::new();
        for segment in &self.segments {
            path.push('/');
            for byte in segment.bytes() {
                if pchar(byte) {
                    path.push(char::from(byte));
                } else {
                    let _ = write!(path, "%{byte:02X}");
                }
            }
        }
        if self.directory {
            path.push('/');
        }
        path
    }

    /// What the path is in the Maven 2 layout.
    pub(crate) fn kind(&self) -> Kind {
        if self.directory {
            return Kind::Listing;
        }
        let segments = &self.segments;
        let Some((file, dirs)) = segments.split_last() else {
            return Kind::Listing;
        };
        let (main, signed) = split_suffixes(file);
        if main == METADATA && !signed && !dirs.is_empty() {
            let snapshot = dirs.len() >= 3 && dirs.last().is_some_and(|v| is_snapshot(v));
            return Kind::Metadata { snapshot };
        }
        if !signed
            && ((dirs.is_empty() && main == "archetype-catalog.xml")
                || (dirs.len() == 1 && dirs[0] == ".meta" && main == "prefixes.txt"))
        {
            return Kind::Index;
        }
        // A group of at least one directory, the artifactId, the base version.
        let [.., _group, artifact, version] = dirs else {
            return Kind::Other;
        };
        if let Some(stem) = snapshot_stem(version) {
            // The base version less its `SNAPSHOT`, then `SNAPSHOT` or a timestamp and build.
            let Some(tail) = main
                .strip_prefix(artifact.as_str())
                .and_then(|rest| rest.strip_prefix('-'))
                .and_then(|rest| rest.strip_prefix(stem))
            else {
                return Kind::Other;
            };
            let tail = match tail.get(..8) {
                Some(word) if word.eq_ignore_ascii_case("SNAPSHOT") => &tail[8..],
                _ => match timestamp(tail) {
                    Some(rest) => rest,
                    None => return Kind::Other,
                },
            };
            if ends_well(tail) {
                Kind::Snapshot
            } else {
                Kind::Other
            }
        } else {
            let tail = main
                .strip_prefix(artifact.as_str())
                .and_then(|rest| rest.strip_prefix('-'))
                .and_then(|rest| rest.strip_prefix(version.as_str()));
            match tail.is_some_and(ends_well) {
                // A directory named by a timestamped version is a SNAPSHOT's all the same.
                true if is_snapshot(version) => Kind::Snapshot,
                true => Kind::Release,
                false => Kind::Other,
            }
        }
    }

    /// The stats group: `groupId:artifactId` for a file of a version or an artifact's metadata
    /// (a group's metadata counts under its last two directories, the same shape); none for
    /// the root's files.
    pub(crate) fn group(&self, kind: Kind) -> Option<String> {
        let dirs = self.segments.split_last()?.1;
        let coordinates = |dirs: &[String]| {
            let (artifact, group) = dirs.split_last()?;
            (!group.is_empty()).then(|| format!("{}:{artifact}", group.join(".")))
        };
        match kind {
            Kind::Release | Kind::Snapshot | Kind::Metadata { snapshot: true } => {
                coordinates(&dirs[..dirs.len() - 1])
            }
            Kind::Metadata { snapshot: false } => coordinates(dirs),
            Kind::Index | Kind::Listing | Kind::Other => None,
        }
    }

    /// The checksum algorithm the file is of (its extension), if it is a checksum file.
    pub(crate) fn checksum(&self) -> Option<&str> {
        let file = self.segments.last()?;
        let (_, ext) = file.rsplit_once('.')?;
        CHECKSUMS.contains(&ext).then_some(ext)
    }

    /// Whether the file is a signature (`.asc`).
    pub(crate) fn signature(&self) -> bool {
        self.segments
            .last()
            .and_then(|file| file.rsplit_once('.'))
            .is_some_and(|(_, ext)| ext == "asc")
    }
}

/// A version in the form Maven's equal versions share (`ComparableVersion`): lowercase, without
/// a final release qualifier (`final`, `ga`, `release`) or trailing zero numbers, each after a
/// `.` or a `-`. `1.0.0`, `1.0` and `1-FINAL` are `1`; `1.0-SNAPSHOT` stays itself.
pub(crate) fn normal_version(version: &str) -> String {
    let mut version = version.trim().to_lowercase();
    for qualifier in ["final", "ga", "release"] {
        for separator in ['.', '-'] {
            if let Some(rest) = version.strip_suffix(&format!("{separator}{qualifier}")) {
                version = rest.to_owned();
            }
        }
    }
    while let Some((rest, last)) = version.rsplit_once(['.', '-']) {
        if rest.is_empty() || last.is_empty() || !last.bytes().all(|b| b == b'0') {
            break;
        }
        version = rest.to_owned();
    }
    version
}

/// A base version ending in `SNAPSHOT` (any case), less that word: what its files' names hold
/// before `SNAPSHOT` or their timestamp.
fn snapshot_stem(version: &str) -> Option<&str> {
    let at = version.len().checked_sub("SNAPSHOT".len())?;
    let tail = version.get(at..)?;
    tail.eq_ignore_ascii_case("SNAPSHOT")
        .then(|| &version[..at])
}

/// Maven's rule (`ArtifactUtils.isSnapshot`): a version ending in `SNAPSHOT`, in any case, or a
/// timestamped one (`<base>-<yyyyMMdd.HHmmss>-<build>`).
pub(crate) fn is_snapshot(version: &str) -> bool {
    snapshot_stem(version).is_some()
        || version
            .rsplit_once('-')
            .and_then(|(rest, build)| {
                let digits = !build.is_empty() && build.bytes().all(|b| b.is_ascii_digit());
                let (_, stamp) = rest.rsplit_once('-')?;
                (digits && timestamp(&format!("{stamp}-{build}")) == Some("")).then_some(())
            })
            .is_some()
}

/// What follows a SNAPSHOT file's timestamp and build (`yyyyMMdd.HHmmss-<digits>`), if it starts
/// with one.
fn timestamp(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        bytes
            .get(range)
            .is_some_and(|run| run.iter().all(u8::is_ascii_digit))
    };
    if !(digits(0..8)
        && bytes.get(8) == Some(&b'.')
        && digits(9..15)
        && bytes.get(15) == Some(&b'-'))
    {
        return None;
    }
    let build = bytes[16..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    (build > 0).then(|| &text[16 + build..])
}

/// Whether what follows `<artifactId>-<version>` is a file's tail: `.<extension>`, or
/// `-<classifier>.<extension>`.
fn ends_well(tail: &str) -> bool {
    match tail.as_bytes().first() {
        Some(b'.') => tail.len() > 1,
        Some(b'-') => tail[1..].contains('.') && !tail[1..].starts_with('.'),
        _ => false,
    }
}

/// The file name without its checksum extension, then without `.asc`: whether it was signed.
fn split_suffixes(file: &str) -> (&str, bool) {
    let mut main = file;
    if let Some((rest, ext)) = main.rsplit_once('.')
        && CHECKSUMS.contains(&ext)
    {
        main = rest;
    }
    match main.strip_suffix(".asc") {
        Some(rest) => (rest, true),
        None => (main, false),
    }
}

/// One segment, decoded.
fn segment(raw: &str) -> Result<String> {
    if raw.contains('\\') {
        return Err(invalid("the path has a \\"));
    }
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let byte = bytes
                .get(i + 1..i + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .ok_or_else(|| invalid("a % in the path is not followed by two hex digits"))?;
            match byte {
                b'/' | b'\\' => return Err(invalid("the path has an encoded / or \\")),
                0 => return Err(invalid("the path has an encoded NUL")),
                _ => decoded.push(byte),
            }
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    let decoded =
        String::from_utf8(decoded).map_err(|_| invalid("the path's escapes are not UTF-8"))?;
    match decoded.as_str() {
        "" => Err(invalid("the path has an empty segment")),
        "." | ".." => Err(invalid("the path has a . or .. segment")),
        _ => Ok(decoded),
    }
}

/// A character a path segment holds as it is (RFC 3986 `pchar`: unreserved, sub-delims, `:`
/// and `@`).
const fn pchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
        )
}

fn invalid(why: &str) -> Error {
    Error::Invalid(why.to_owned())
}
