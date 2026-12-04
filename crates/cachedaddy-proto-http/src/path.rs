//! Path normalisation: the one form a request path is matched, keyed and fetched by.

use std::fmt::Write as _;

use cachedaddy_api::{Error, Result};

/// A request path in normal form: starts with `/`; no empty segments except a trailing `/`
/// (`/a//b` is `/a/b`, `/a/` stays `/a/`); percent-encoded unreserved characters
/// (`A-Z a-z 0-9 - . _ ~`, RFC 3986 section 2.3) decoded, and every other escape in uppercase
/// hex (section 6.2.2), so `/a%7eb` and `/a~b` are one key.
///
/// # Errors
///
/// [`Error::Invalid`] (the client gets 400) for a path that does not start with `/`; a `.` or
/// `..` segment, written plainly or encoded (`%2e%2E`); an encoded `/` or `\` (`%2F`, `%5C`),
/// which an upstream may decode into a separator; a raw `\`; an encoded NUL; or a `%` not
/// followed by two hex digits.
pub(crate) fn normalise(path: &str) -> Result<String> {
    let rest = path
        .strip_prefix('/')
        .ok_or_else(|| invalid("the path does not start with /"))?;
    // Written into one string as it is checked: a hit's path costs one allocation.
    let mut normal = String::with_capacity(path.len());
    let mut any = false;
    // `split` always yields at least one part; the last is empty when the path ends in `/`.
    let mut parts = rest.split('/').peekable();
    let mut trailing = false;
    while let Some(part) = parts.next() {
        if part.is_empty() {
            trailing = parts.peek().is_none() && any;
            continue;
        }
        normal.push('/');
        segment(part, &mut normal)?;
        any = true;
    }
    if trailing || !any {
        normal.push('/');
    }
    Ok(normal)
}

/// Appends one segment in normal form to `normal`.
fn segment(raw: &str, normal: &mut String) -> Result<()> {
    let bytes = raw.as_bytes();
    let start = normal.len();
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
                    b if unreserved(b) => normal.push(char::from(b)),
                    b => {
                        let _ = write!(normal, "%{b:02X}");
                    }
                }
                i += 3;
            }
            b'\\' => return Err(invalid("the path has a \\")),
            _ => {
                // Copy the run up to the next escape or backslash as it is: it may be UTF-8.
                let end = bytes[i..]
                    .iter()
                    .position(|&b| b == b'%' || b == b'\\')
                    .map_or(bytes.len(), |at| i + at);
                normal.push_str(&raw[i..end]);
                i = end;
            }
        }
    }
    if matches!(&normal[start..], "." | "..") {
        return Err(invalid("the path has a . or .. segment"));
    }
    Ok(())
}

const fn unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

fn invalid(message: &str) -> Error {
    Error::Invalid(message.to_owned())
}

/// The segments of a normal path, after its leading `/`: `/` is `[""]`, `/a/` is `["a", ""]`.
pub(crate) fn segments(normal: &str) -> Vec<&str> {
    segments_of(normal).collect()
}

/// [`segments`], one at a time.
pub(crate) fn segments_of(normal: &str) -> std::str::Split<'_, char> {
    normal.strip_prefix('/').unwrap_or(normal).split('/')
}

#[cfg(test)]
mod tests {
    use super::{normalise, segments};

    #[test]
    fn normal_paths_stay_as_they_are() {
        for path in ["/", "/a", "/a/", "/a/b.tar.gz", "/a/%20b", "/caf\u{e9}"] {
            assert_eq!(normalise(path).unwrap(), path);
        }
    }

    #[test]
    fn empty_segments_collapse_and_a_trailing_slash_stays() {
        assert_eq!(normalise("//").unwrap(), "/");
        assert_eq!(normalise("/a//b").unwrap(), "/a/b");
        assert_eq!(normalise("//a///b//").unwrap(), "/a/b/");
    }

    #[test]
    fn unreserved_escapes_decode_and_others_go_uppercase() {
        assert_eq!(normalise("/a%7eb").unwrap(), "/a~b");
        assert_eq!(normalise("/%41%2d%5f").unwrap(), "/A-_");
        assert_eq!(normalise("/a%2bb%3a").unwrap(), "/a%2Bb%3A");
        assert_eq!(normalise("/v%2E1").unwrap(), "/v.1");
    }

    #[test]
    fn traversal_and_encoded_separators_are_refused() {
        for path in [
            "/..",
            "/a/../b",
            "/a/.",
            "/./a",
            "/%2e%2e/x",
            "/a/%2E%2e",
            "/a/.%2e/b",
            "/%2e",
            "/a%2fb",
            "/a%2Fb",
            "/a%5cb",
            "/a\\b",
            "/a%00",
            "/a%zz",
            "/a%4",
            "/a%",
            "a/b",
            "",
        ] {
            assert!(normalise(path).is_err(), "{path:?} was accepted");
        }
    }

    #[test]
    fn dots_inside_a_segment_are_fine() {
        assert_eq!(normalise("/a/..b/c.").unwrap(), "/a/..b/c.");
        assert_eq!(normalise("/.well-known/x").unwrap(), "/.well-known/x");
    }

    #[test]
    fn segments_follow_the_leading_slash() {
        assert_eq!(segments("/"), [""]);
        assert_eq!(segments("/a/b"), ["a", "b"]);
        assert_eq!(segments("/a/"), ["a", ""]);
    }
}
