//! A TUF repository's request paths, below the cache's prefix: metadata files at the top
//! (`timestamp.json`, `<N>.root.json`, `<N>.<role>.json`, `<role>.json`) and target files below
//! `/targets/`, as the clients build them (python-tuf's and go-tuf's `Updater`).

use std::fmt::Write as _;

use cachedaddy_api::{Error, Result};

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// A metadata file: a role, by version or not.
    Metadata {
        /// The role's name, decoded (`root`, `timestamp`, `registry.npmjs.org`).
        role: String,
        /// The version a consistent snapshot names it by, if any.
        version: Option<u64>,
        /// The file name in normal form (`16.root.json`, `registry.npmjs.org.json`), as the key
        /// and the upstream request spell it.
        file: String,
    },
    /// A target file below `/targets/`.
    File {
        /// The path below `/targets/`, in normal form, as the key and the upstream request spell
        /// it (`<sha256>.trusted_root.json`, `registry.npmjs.org/<sha256>.keys.json`).
        path: String,
        /// The digest a consistent snapshot's file name starts with (`<hex>.<name>`), lowercase
        /// hex of 64 or 128 digits.
        hash: Option<String>,
        /// The target's own path, without that digest: its stats group.
        name: String,
    },
}

/// The directory target files are served from, below the cache's prefix.
pub(crate) const TARGETS: &str = "targets";

fn not_found() -> Error {
    Error::NotFound
}

/// Parses a request path (below the cache's prefix, starting with `/`). Every path that is not
/// a metadata or target file a TUF client asks for is [`Error::NotFound`], so it never goes
/// upstream.
pub(crate) fn parse(path: &str) -> Result<Target> {
    let rest = path.strip_prefix('/').ok_or_else(not_found)?;
    match rest.split_once('/') {
        None => metadata(rest),
        Some((TARGETS, below)) => target(below),
        Some(_) => Err(not_found()),
    }
}

/// A metadata file name: `<N>.<role>.json` or `<role>.json`. python-tuf writes the role
/// percent-encoded with nothing kept but letters, digits and `_.-~` (`parse.quote(role, "")`),
/// go-tuf with `url.PathEscape`, which keeps more; both are decoded and written the first way.
fn metadata(segment: &str) -> Result<Target> {
    let name = decode(segment)?;
    let stem = name.strip_suffix(".json").ok_or_else(not_found)?;
    let (version, role) = match stem.split_once('.') {
        Some((digits, role))
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            // The clients write the version as a plain integer, from 1 (`f"{version}"`,
            // `strconv.FormatInt`): `0` or a leading zero names no file they ask for.
            if digits.starts_with('0') {
                return Err(not_found());
            }
            let version = digits.parse::<u64>().map_err(|_| not_found())?;
            (Some(version), role)
        }
        _ => (None, stem),
    };
    if role.is_empty() || role.chars().any(char::is_control) {
        return Err(not_found());
    }
    let mut file = String::with_capacity(segment.len());
    if let Some(version) = version {
        let _ = write!(file, "{version}.");
    }
    encode_all(role, &mut file);
    file.push_str(".json");
    Ok(Target::Metadata {
        role: role.to_owned(),
        version,
        file,
    })
}

/// A target file's path below `/targets/`: one or more segments, none empty, `.` or `..`, each in
/// normal form (unreserved escapes decoded, every other escape in uppercase hex). The clients
/// append the target's path as it is (python-tuf, go-tuf), with `<hash>.` before its file name in
/// a consistent snapshot.
fn target(below: &str) -> Result<Target> {
    let mut path = String::with_capacity(below.len());
    let mut segments = below.split('/').peekable();
    let mut hash = None;
    let mut name = String::with_capacity(below.len());
    while let Some(raw) = segments.next() {
        let segment = normal_segment(raw)?;
        if !path.is_empty() {
            path.push('/');
            name.push('/');
        }
        path.push_str(&segment);
        if segments.peek().is_none() {
            match hash_prefix(&segment) {
                Some((hex, file)) => {
                    hash = Some(hex.to_owned());
                    name.push_str(file);
                }
                None => name.push_str(&segment),
            }
        } else {
            name.push_str(&segment);
        }
    }
    Ok(Target::File { path, hash, name })
}

/// The digest a consistent snapshot's target file name starts with: 64 or 128 lowercase hex
/// digits (SHA-256 or SHA-512, as the clients write them, `hex.EncodeToString` and Python's
/// `hexdigest`), then `.` and a name.
fn hash_prefix(segment: &str) -> Option<(&str, &str)> {
    let (hex, file) = segment.split_once('.')?;
    (matches!(hex.len(), 64 | 128)
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && !file.is_empty())
    .then_some((hex, file))
}

/// One segment of a target path in normal form. Refused: empty, `.` or `..` (plain or encoded),
/// an encoded `/` or `\` (an upstream may decode it into a separator), a raw `\`, `%00`, or a `%`
/// without two hex digits.
fn normal_segment(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    let mut normal = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let byte = escaped(bytes, i)?;
                match byte {
                    b'/' | b'\\' | 0 => return Err(not_found()),
                    b if unreserved(b) => normal.push(char::from(b)),
                    b => {
                        let _ = write!(normal, "%{b:02X}");
                    }
                }
                i += 3;
            }
            b'\\' => return Err(not_found()),
            _ => {
                // The run up to the next escape or backslash as it is: it may be UTF-8.
                let end = bytes[i..]
                    .iter()
                    .position(|&b| b == b'%' || b == b'\\')
                    .map_or(bytes.len(), |at| i + at);
                normal.push_str(&raw[i..end]);
                i = end;
            }
        }
    }
    if normal.is_empty() || normal == "." || normal == ".." {
        return Err(not_found());
    }
    Ok(normal)
}

/// The byte a `%` at `at` stands for.
fn escaped(bytes: &[u8], at: usize) -> Result<u8> {
    bytes
        .get(at + 1..at + 3)
        .and_then(|hex| std::str::from_utf8(hex).ok())
        .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        .ok_or_else(not_found)
}

/// A segment decoded once: every escape replaced by its byte. The result must be UTF-8. An
/// encoded `/` stays within the segment: python-tuf escapes a role named `a/b` as `a%2Fb`.
fn decode(segment: &str) -> Result<String> {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            decoded.push(escaped(bytes, i)?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| not_found())
}

/// Letters, digits and `-._~`: the characters a URL never needs to escape (RFC 3986 2.3).
const fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

/// Appends `text` with every byte but the unreserved ones escaped, as Python's
/// `urllib.parse.quote(text, safe="")` writes it.
fn encode_all(text: &str, out: &mut String) {
    for &b in text.as_bytes() {
        if unreserved(b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Target, parse};

    const SHA256: &str = "6494e21ea73fa7ee769f85f57d5a3e6a08725eae1e38c755fc3517c9e6bc0b66";

    fn metadata(path: &str) -> (String, Option<u64>, String) {
        match parse(path).unwrap() {
            Target::Metadata {
                role,
                version,
                file,
            } => (role, version, file),
            other @ Target::File { .. } => panic!("{path}: {other:?}"),
        }
    }

    fn file(path: &str) -> (String, Option<String>, String) {
        match parse(path).unwrap() {
            Target::File { path, hash, name } => (path, hash, name),
            other @ Target::Metadata { .. } => panic!("{other:?}"),
        }
    }

    #[test]
    fn metadata_files_by_version_and_by_name() {
        assert_eq!(
            metadata("/16.root.json"),
            ("root".into(), Some(16), "16.root.json".into())
        );
        assert_eq!(
            metadata("/timestamp.json"),
            ("timestamp".into(), None, "timestamp.json".into())
        );
        assert_eq!(
            metadata("/166.snapshot.json"),
            ("snapshot".into(), Some(166), "166.snapshot.json".into())
        );
        // A delegated role whose name has dots.
        assert_eq!(
            metadata("/9.registry.npmjs.org.json"),
            (
                "registry.npmjs.org".into(),
                Some(9),
                "9.registry.npmjs.org.json".into()
            )
        );
        assert_eq!(
            metadata("/registry.npmjs.org.json"),
            (
                "registry.npmjs.org".into(),
                None,
                "registry.npmjs.org.json".into()
            )
        );
        // A role named by digits alone is a role, not a version.
        assert_eq!(metadata("/5.json"), ("5".into(), None, "5.json".into()));
    }

    #[test]
    fn a_role_is_written_as_python_tuf_escapes_it_whoever_asked() {
        // go-tuf's url.PathEscape keeps `:` and `@`, python-tuf's quote escapes them.
        for path in ["/3.a:b@c.json", "/3.a%3Ab%40c.json", "/3.a%3ab%40c.json"] {
            assert_eq!(
                metadata(path),
                ("a:b@c".into(), Some(3), "3.a%3Ab%40c.json".into())
            );
        }
        // A delegated role named with a `/`: one segment, escaped.
        assert_eq!(
            metadata("/2.a%2Fb.json"),
            ("a/b".into(), Some(2), "2.a%2Fb.json".into())
        );
        assert_eq!(metadata("/%74imestamp.json").2, "timestamp.json");
    }

    #[test]
    fn target_files_with_and_without_a_hash() {
        assert_eq!(
            file(&format!("/targets/{SHA256}.trusted_root.json")),
            (
                format!("{SHA256}.trusted_root.json"),
                Some(SHA256.into()),
                "trusted_root.json".into()
            )
        );
        let sha512 = "ab".repeat(64);
        assert_eq!(
            file(&format!("/targets/registry.npmjs.org/{sha512}.keys.json")),
            (
                format!("registry.npmjs.org/{sha512}.keys.json"),
                Some(sha512),
                "registry.npmjs.org/keys.json".into()
            )
        );
        assert_eq!(
            file("/targets/fulcio.crt.pem"),
            ("fulcio.crt.pem".into(), None, "fulcio.crt.pem".into())
        );
        // Not a digest: uppercase, another length, nothing after it.
        for name in [
            SHA256.to_uppercase() + ".x",
            format!("{}.x", &SHA256[1..]),
            format!("{SHA256}."),
            SHA256.to_owned(),
        ] {
            assert_eq!(file(&format!("/targets/{name}")).1, None, "{name}");
        }
        assert_eq!(file("/targets/a%7eb/c%2bd").0, "a~b/c%2Bd");
    }

    #[test]
    fn anything_else_is_not_found() {
        for path in [
            "",
            "/",
            "/root.txt",
            "/robots.txt",
            "/.json",
            "/3..json",
            "/0.root.json",
            "/01.root.json",
            "/99999999999999999999.root.json",
            "/a/b.json",
            "/metadata/1.root.json",
            "/targets",
            "/targets/",
            "/targets/a//b",
            "/targets/a/",
            "/targets/../x",
            "/targets/%2e%2E/x",
            "/targets/a%2Fb",
            "/targets/a%5Cb",
            "/targets/a\\b",
            "/targets/a%00",
            "/targets/a%zz",
            "/a%zz.json",
            "/a%00.json",
            "/%FF.json",
            "/a%0A.json",
        ] {
            assert!(parse(path).is_err(), "{path:?} was accepted");
        }
    }
}
