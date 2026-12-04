//! Path patterns: globs over a normal path's segments.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::path::{segments, segments_of};

/// A path pattern, matched against a request's normal path (see [`crate::path::normalise`])
/// segment by segment, case-sensitively:
///
/// - `*` matches any run of characters within one segment, including none; `?` one character.
/// - `**` as a whole segment matches any number of segments, including none, so `/dl/**` is the
///   prefix `/dl` (it matches `/dl`, `/dl/` and everything below).
/// - `{sha}` matches a full commit id: 40 (SHA-1) or 64 (SHA-256) hex digits.
/// - Everything else is literal. A trailing `/` matches only a path that ends in `/`.
///
/// It starts with `/`; it has no empty segment but a trailing one, no `.` or `..` segment, no
/// `\`, and no `{` or `}` outside `{sha}`, since those could never match a normal path.
#[derive(Clone, PartialEq, Eq)]
pub struct Pattern {
    text: String,
    segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    /// `**`.
    Any,
    /// The tokens of one segment.
    Glob(Vec<Token>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Literal(u8),
    /// `*`.
    Run,
    /// `?`.
    One,
    /// `{sha}`.
    Sha,
}

impl Pattern {
    /// Parses a pattern.
    ///
    /// # Errors
    ///
    /// A message saying what is wrong with it.
    pub fn new(text: &str) -> Result<Self, String> {
        let fail = |why: &str| Err(format!("path pattern {text:?}: {why}"));
        let Some(rest) = text.strip_prefix('/') else {
            return fail("must start with /");
        };
        let parts: Vec<&str> = rest.split('/').collect();
        let mut segments = Vec::with_capacity(parts.len());
        for (i, part) in parts.iter().enumerate() {
            if part.is_empty() && i + 1 < parts.len() {
                return fail("has an empty segment (//), which no normal path has");
            }
            if *part == "." || *part == ".." {
                return fail("has a . or .. segment, which no path may have");
            }
            if *part == "**" {
                segments.push(Segment::Any);
                continue;
            }
            if part.contains("**") {
                return fail("** must be a whole segment");
            }
            if part.contains('\\') {
                return fail("has a \\, which no path may have");
            }
            let mut tokens = Vec::with_capacity(part.len());
            let mut rest = part.as_bytes();
            while let Some((&byte, tail)) = rest.split_first() {
                if let Some(tail) = rest.strip_prefix(b"{sha}") {
                    tokens.push(Token::Sha);
                    rest = tail;
                    continue;
                }
                tokens.push(match byte {
                    b'*' => Token::Run,
                    b'?' => Token::One,
                    b'{' | b'}' => return fail("braces are only for {sha}"),
                    b => Token::Literal(b),
                });
                rest = tail;
            }
            segments.push(Segment::Glob(tokens));
        }
        Ok(Self {
            text: text.to_owned(),
            segments,
        })
    }

    /// The pattern as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether `normal`, a path in normal form, matches.
    #[must_use]
    pub fn matches(&self, normal: &str) -> bool {
        if let [Segment::Any] = self.segments.as_slice() {
            return true;
        }
        // On the stack for any usual depth: matching is per request, for each pattern.
        let mut stack = [""; 32];
        let mut count = 0;
        for segment in segments_of(normal) {
            if count == stack.len() {
                return segments_match(&self.segments, &segments(normal));
            }
            stack[count] = segment;
            count += 1;
        }
        segments_match(&self.segments, &stack[..count])
    }
}

fn segments_match(pattern: &[Segment], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((Segment::Any, rest)) => {
            (0..=path.len()).any(|skip| segments_match(rest, &path[skip..]))
        }
        Some((Segment::Glob(tokens), rest)) => path.split_first().is_some_and(|(first, others)| {
            tokens_match(tokens, first.as_bytes()) && segments_match(rest, others)
        }),
    }
}

fn tokens_match(tokens: &[Token], text: &[u8]) -> bool {
    match tokens.split_first() {
        None => text.is_empty(),
        Some((Token::Literal(byte), rest)) => {
            text.first() == Some(byte) && tokens_match(rest, &text[1..])
        }
        Some((Token::One, rest)) => !text.is_empty() && tokens_match(rest, &text[1..]),
        Some((Token::Run, rest)) => (0..=text.len()).any(|skip| tokens_match(rest, &text[skip..])),
        Some((Token::Sha, rest)) => [40, 64].into_iter().any(|len| {
            text.len() >= len
                && text[..len].iter().all(u8::is_ascii_hexdigit)
                && tokens_match(rest, &text[len..])
        }),
    }
}

impl fmt::Debug for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.text)
    }
}

impl fmt::Display for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Serialize for Pattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

impl<'de> Deserialize<'de> for Pattern {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::Pattern;

    fn matches(pattern: &str, path: &str) -> bool {
        Pattern::new(pattern).unwrap().matches(path)
    }

    #[test]
    fn paths_deeper_than_the_stack_still_match() {
        let deep = "/a".repeat(40);
        assert!(matches("/**", &deep));
        assert!(matches("/a/**/a", &deep));
        assert!(matches(&deep, &deep));
        assert!(!matches(&format!("{deep}/b"), &deep));
        assert!(!matches("/a/**/b", &deep));
    }

    #[test]
    fn literals_match_exactly_and_case_counts() {
        assert!(matches("/a/b", "/a/b"));
        assert!(!matches("/a/b", "/a/B"));
        assert!(!matches("/a/b", "/a/b/c"));
        assert!(!matches("/a/b", "/a"));
        assert!(!matches("/a/b", "/a/b/"));
        assert!(matches("/a/b/", "/a/b/"));
        assert!(matches("/", "/"));
        assert!(!matches("/", "/a"));
    }

    #[test]
    fn a_star_stays_within_its_segment() {
        assert!(matches("/*/x", "/a/x"));
        assert!(matches("/*.tar.gz", "/v1.tar.gz"));
        assert!(matches("/*.tar.gz", "/.tar.gz"));
        assert!(!matches("/*/x", "/a/b/x"));
        assert!(!matches("/*.tar.gz", "/a/v1.tar.gz"));
        assert!(matches("/a?c", "/abc"));
        assert!(!matches("/a?c", "/ac"));
    }

    #[test]
    fn a_double_star_spans_segments_and_makes_a_prefix() {
        for path in ["/dl", "/dl/", "/dl/a", "/dl/a/b/c.zip"] {
            assert!(matches("/dl/**", path), "{path}");
        }
        assert!(!matches("/dl/**", "/dlx"));
        assert!(!matches("/dl/**", "/other/dl"));
        assert!(matches("/**/latest", "/latest"));
        assert!(matches("/**/latest", "/a/b/latest"));
        assert!(!matches("/**/latest", "/a/latest/x"));
        assert!(matches("/**", "/"));
        assert!(matches("/a/**/z", "/a/b/c/z"));
    }

    #[test]
    fn sha_matches_a_full_commit_id_only() {
        let sha1 = "0123456789abcdef0123456789ABCDEF01234567";
        let sha256 = "0123456789abcdef".repeat(4);
        assert!(matches("/x/{sha}", &format!("/x/{sha1}")));
        assert!(matches("/x/{sha}", &format!("/x/{sha256}")));
        assert!(matches("/x/{sha}.zip", &format!("/x/{sha1}.zip")));
        assert!(!matches("/x/{sha}", "/x/main"));
        assert!(!matches("/x/{sha}", &format!("/x/{}", &sha1[..39])));
        assert!(!matches("/x/{sha}", &format!("/x/{sha1}0")));
        assert!(!matches("/x/{sha}", &format!("/x/{}g", &sha1[..39])));
    }

    #[test]
    fn malformed_patterns_are_refused() {
        for pattern in [
            "", "a/b", "/a//b", "/a/../b", "/./a", "/a**", "/**b/c", "/{tag}", "/a}", "/a\\b",
        ] {
            assert!(Pattern::new(pattern).is_err(), "{pattern:?} was accepted");
        }
    }
}
