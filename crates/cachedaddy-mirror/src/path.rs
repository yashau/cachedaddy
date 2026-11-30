//! Request paths: the one spelling a path is keyed by, and the spelling sent upstream.
//!
//! apt percent-encodes `+`, `~` and space in every path it sends, in lowercase hex (its
//! `Acquire::URIEncode`, default `+~ `: the `+` for an S3 bug, LP#1003633), so `g++` arrives as
//! `g%2b%2b`; curl and wget send `g++`. Both must be one object.

use std::fmt::Write as _;

use cachedaddy_api::{Error, Result};

/// A request path split into segments in normal form, and whether it ended in `/` (a directory,
/// which no package manager asks for). Empty segments collapse (`/a//b` is `/a/b`). In each
/// segment an escape of a character that is valid unencoded in a path (RFC 3986's unreserved
/// characters, sub-delims, `:` and `@`) is decoded; every other escape is kept, in uppercase hex.
///
/// # Errors
///
/// [`Error::Invalid`] (400) for a path not starting with `/`; a `.` or `..` segment, plain or
/// encoded; an encoded `/` or `\`, which an upstream may decode into a separator; a raw `\`; an
/// encoded NUL; or a `%` not followed by two hex digits.
pub fn normalise(path: &str) -> Result<(Vec<String>, bool)> {
    let rest = path
        .strip_prefix('/')
        .ok_or_else(|| invalid("the path does not start with /"))?;
    let directory = rest.ends_with('/');
    let segments = rest
        .split('/')
        .filter(|part| !part.is_empty())
        .map(segment)
        .collect::<Result<Vec<_>>>()?;
    Ok((segments, directory))
}

fn segment(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    let mut normal = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let byte = bytes
                    .get(i + 1..i + 3)
                    .and_then(|hex| std::str::from_utf8(hex).ok())
                    .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                    .ok_or_else(|| invalid("a % in the path is not followed by two hex digits"))?;
                match byte {
                    b'/' | b'\\' => return Err(invalid("the path has an encoded / or \\")),
                    0 => return Err(invalid("the path has an encoded NUL")),
                    b if plain(b) => normal.push(char::from(b)),
                    b => {
                        let _ = write!(normal, "%{b:02X}");
                    }
                }
                i += 3;
            }
            b'\\' => return Err(invalid("the path has a \\")),
            _ => {
                // The run up to the next escape or backslash, as it is (it may be UTF-8).
                let end = bytes[i..]
                    .iter()
                    .position(|&b| b == b'%' || b == b'\\')
                    .map_or(bytes.len(), |at| i + at);
                normal.push_str(&raw[i..end]);
                i = end;
            }
        }
    }
    if normal == "." || normal == ".." {
        return Err(invalid("the path has a . or .. segment"));
    }
    Ok(normal)
}

/// A byte that a path may carry unencoded (RFC 3986 `pchar` less `%`).
const fn plain(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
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

/// A segment as sent upstream: `+` and `~` encoded, as apt itself sends them (so an S3-backed
/// repository, which reads a raw `+` as a space, gets what a direct apt client sends).
#[must_use]
pub fn upstream(segment: &str) -> String {
    segment.replace('+', "%2B").replace('~', "%7E")
}

fn invalid(why: &str) -> Error {
    Error::Invalid(format!("bad request path: {why}"))
}

#[cfg(test)]
mod tests {
    use super::{normalise, upstream};

    fn normal(path: &str) -> Vec<String> {
        normalise(path).unwrap().0
    }

    #[test]
    fn apt_and_curl_spellings_are_one_path() {
        let want = [
            "pool",
            "main",
            "g",
            "gcc-13",
            "g++-13_13.3.0-6ubuntu2~24.04_amd64.deb",
        ];
        for path in [
            "/pool/main/g/gcc-13/g%2b%2b-13_13.3.0-6ubuntu2%7e24.04_amd64.deb",
            "/pool/main/g/gcc-13/g++-13_13.3.0-6ubuntu2~24.04_amd64.deb",
            "/pool//main/g/gcc-13/g%2B%2B-13_13.3.0-6ubuntu2~24.04_amd64.deb",
        ] {
            assert_eq!(normal(path), want, "{path}");
        }
        assert_eq!(normal("/a%20b%c3%a9"), ["a%20b%C3%A9"]);
        assert_eq!(
            normalise("/dists/").unwrap(),
            (vec!["dists".to_owned()], true)
        );
        assert_eq!(normalise("/").unwrap(), (Vec::new(), false));
    }

    #[test]
    fn traversal_and_bad_escapes_are_refused() {
        for path in [
            "dists",
            "/a/../b",
            "/a/./b",
            "/a/%2e%2E/b",
            "/a%2fb",
            "/a%2Fb",
            "/a%5cb",
            "/a\\b",
            "/a%00",
            "/a%",
            "/a%g1",
            "/..",
        ] {
            assert!(normalise(path).is_err(), "{path} was accepted");
        }
    }

    #[test]
    fn upstream_paths_encode_plus_and_tilde() {
        assert_eq!(upstream("g++-13_1~2.deb"), "g%2B%2B-13_1%7E2.deb");
        assert_eq!(upstream("Packages.xz"), "Packages.xz");
    }
}
