//! A revision's `conanmanifest.txt` checked against the revision it is served under, and read
//! for the MD5 it names each file of the revision by.
//!
//! The manifest is a line with the time it was made (seconds since the epoch), then one line per
//! file of the recipe or package, `<path>: <md5 of the file>`. Conan computes a recipe revision
//! (in its default `revision_mode = "hash"`) and every package revision as the manifest's summary:
//! the MD5 of its file lines sorted by path, each `<path>: <md5>` and a newline, the time line
//! left out (`FileTreeManifest.summary_hash`). So a revision that is 32 hex digits names its
//! manifest: one whose summary differs is not that revision's. A recipe exported with
//! `revision_mode = "scm"` takes its revision from git (40 or 64 hex digits) and is not checked.

use md5::{Digest as _, Md5};

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Whether `revision` is the kind Conan computes from a manifest: an MD5, 32 lowercase hex digits.
pub(crate) fn names_manifest(revision: &str) -> bool {
    revision.len() == 32
        && revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The MD5 the manifest names `file` by (a path below the revision), if it lists it: the hex as
/// written, for [`cachedaddy_api::Checksum::md5_from_hex`]. None for a manifest that cannot be
/// read.
pub(crate) fn md5_of<'a>(manifest: &'a [u8], file: &str) -> Option<&'a str> {
    files(manifest)
        .ok()?
        .into_iter()
        .find_map(|(path, md5)| (path == file).then_some(md5))
}

/// The manifest's files and their MD5s, each path once (a path listed twice: the later line
/// holds, as when Conan reads it into a dictionary), or why it cannot be read: not UTF-8, or a
/// file line without `: `.
fn files(manifest: &[u8]) -> Result<Vec<(&str, &str)>, String> {
    let text = std::str::from_utf8(manifest).map_err(|_| "not UTF-8".to_owned())?;
    let mut lines = text.split('\n');
    // The time line.
    lines.next();
    let mut files: Vec<(&str, &str)> = Vec::new();
    for line in lines {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let (path, md5) = line
            .rsplit_once(": ")
            .ok_or_else(|| format!("a line without \": \": {line:?}"))?;
        match files.iter_mut().find(|(seen, _)| *seen == path) {
            Some(file) => file.1 = md5,
            None => files.push((path, md5)),
        }
    }
    Ok(files)
}

/// The manifest's summary in hex, or why it cannot be read ([`files`]).
pub(crate) fn summary(manifest: &[u8]) -> Result<String, String> {
    let mut files = files(manifest)?;
    // Sorted as Python sorts strings, by code point: the byte order of UTF-8.
    files.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let mut hasher = Md5::new();
    for (path, md5) in files {
        hasher.update(path.as_bytes());
        hasher.update(b": ");
        hasher.update(md5.as_bytes());
        hasher.update(b"\n");
    }
    let mut hex = String::with_capacity(32);
    for byte in hasher.finalize() {
        hex.push(char::from(HEX[usize::from(byte >> 4)]));
        hex.push(char::from(HEX[usize::from(byte & 15)]));
    }
    Ok(hex)
}

/// Checks the manifest served under `revision`.
///
/// # Errors
///
/// Why it is not that revision's manifest.
pub(crate) fn check(revision: &str, manifest: &[u8]) -> Result<(), String> {
    let summary = summary(manifest)?;
    if summary == revision {
        Ok(())
    } else {
        Err(format!(
            "its files sum to revision {summary}, not to {revision}, the revision it is served under"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{check, md5_of, names_manifest, summary};

    /// A recipe's manifest as `ConanCenter` serves it (zlib 1.3.1's revision
    /// cac0f6daea041b0ccf42934163defb20, checked against `md5sum`).
    const RECIPE: &str = "1765284693\n\
        conandata.yml: 7388d3b9c983326938e00bcdaadb8533\n\
        conanfile.py: 373b2b3b570caa67d7fcce21b9d484c1\n\
        export_source/patches/1.3.1/0001-fix-cmake.patch: 258ad7382f40ea5933cd48a5501f843d\n";
    const REVISION: &str = "cac0f6daea041b0ccf42934163defb20";

    #[test]
    fn a_manifest_sums_to_its_revision() {
        assert_eq!(summary(RECIPE.as_bytes()).unwrap(), REVISION);
        assert_eq!(check(REVISION, RECIPE.as_bytes()), Ok(()));
        // The time line is not summed; the lines' order is not either.
        let other_time = RECIPE.replacen("1765284693", "1", 1);
        assert_eq!(check(REVISION, other_time.as_bytes()), Ok(()));
        let mut lines: Vec<&str> = RECIPE.lines().collect();
        lines[1..].reverse();
        assert_eq!(check(REVISION, lines.join("\n").as_bytes()), Ok(()));
        let crlf = RECIPE.replace('\n', "\r\n");
        assert_eq!(check(REVISION, crlf.as_bytes()), Ok(()));
    }

    #[test]
    fn a_changed_file_or_a_missing_one_is_another_revision() {
        let changed = RECIPE.replace("373b2b3b", "373b2b3c");
        assert!(check(REVISION, changed.as_bytes()).is_err());
        let missing = RECIPE.replace("conandata.yml: 7388d3b9c983326938e00bcdaadb8533\n", "");
        assert!(check(REVISION, missing.as_bytes()).is_err());
        assert!(check(REVISION, b"1\nno separator\n").is_err());
        assert!(check(REVISION, b"1\n\xff: x\n").is_err());
        // An empty package: the summary of nothing.
        assert_eq!(
            summary(b"1765284693\n").unwrap(),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
    }

    #[test]
    fn a_manifest_names_each_of_its_files_by_md5() {
        assert_eq!(
            md5_of(RECIPE.as_bytes(), "conanfile.py"),
            Some("373b2b3b570caa67d7fcce21b9d484c1")
        );
        assert_eq!(
            md5_of(
                RECIPE.as_bytes(),
                "export_source/patches/1.3.1/0001-fix-cmake.patch"
            ),
            Some("258ad7382f40ea5933cd48a5501f843d")
        );
        // The time line is no file; an archive is never listed, and neither is a path's prefix.
        assert_eq!(md5_of(RECIPE.as_bytes(), "1765284693"), None);
        assert_eq!(md5_of(RECIPE.as_bytes(), "conan_export.tgz"), None);
        assert_eq!(md5_of(RECIPE.as_bytes(), "conanfile"), None);
        // A path listed twice: the later line holds.
        let twice = format!("{RECIPE}conanfile.py: 0123456789abcdef0123456789abcdef\r\n");
        assert_eq!(
            md5_of(twice.as_bytes(), "conanfile.py"),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(md5_of(b"1\nno separator\n", "conanfile.py"), None);
    }

    #[test]
    fn only_an_md5_revision_names_a_manifest() {
        assert!(names_manifest(REVISION));
        assert!(!names_manifest(&REVISION.to_uppercase()));
        assert!(!names_manifest("0123456789abcdef0123456789abcdef01234567"));
        assert!(!names_manifest("cac0f6daea041b0ccf42934163defb2"));
        assert!(!names_manifest("cac0f6daea041b0ccf42934163defb2g"));
    }
}
