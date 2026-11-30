//! A repository's allowlist: path patterns matched segment by segment.

use std::fmt;

use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A path pattern below a repository, such as `/dists/noble*/**`: segments compared
/// case-sensitively, `*` any run within a segment, `?` one character, `**` as a whole segment
/// any number of segments (`/pool/**` is everything under `pool`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    text: String,
    segments: Vec<String>,
}

impl Pattern {
    /// Checks a pattern.
    ///
    /// # Errors
    ///
    /// A message for a pattern not starting with `/`, or with an empty, `.` or `..` segment.
    pub fn new(text: &str) -> Result<Self, String> {
        let rest = text
            .strip_prefix('/')
            .ok_or_else(|| format!("path pattern {text:?} must start with /"))?;
        let segments: Vec<String> = rest.split('/').map(str::to_owned).collect();
        if segments
            .iter()
            .any(|s| s.is_empty() || s == "." || s == "..")
        {
            return Err(format!(
                "path pattern {text:?} has an empty, . or .. segment"
            ));
        }
        Ok(Self {
            text: text.to_owned(),
            segments,
        })
    }

    /// Whether the path's segments match.
    #[must_use]
    pub fn matches(&self, path: &[String]) -> bool {
        segments(&self.segments, path)
    }
}

fn segments(pattern: &[String], path: &[String]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((first, rest)) if first == "**" => {
            (0..=path.len()).any(|skip| segments(rest, &path[skip..]))
        }
        Some((first, rest)) => path.split_first().is_some_and(|(head, tail)| {
            glob(first.as_bytes(), head.as_bytes()) && segments(rest, tail)
        }),
    }
}

fn glob(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|skip| glob(rest, &text[skip..])),
        Some((b'?', rest)) => !text.is_empty() && glob(rest, &text[1..]),
        Some((c, rest)) => text.first() == Some(c) && glob(rest, &text[1..]),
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
        Self::new(&text).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::Pattern;

    fn path(text: &str) -> Vec<String> {
        text.split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn globs_match_by_segment() {
        let pool = Pattern::new("/pool/**").unwrap();
        assert!(pool.matches(&path("/pool/main/a/apt/apt_3.deb")));
        assert!(pool.matches(&path("/pool")));
        assert!(!pool.matches(&path("/dists/pool")));
        let noble = Pattern::new("/dists/noble*/**").unwrap();
        assert!(noble.matches(&path("/dists/noble-updates/InRelease")));
        assert!(!noble.matches(&path("/dists/jammy/InRelease")));
        let one = Pattern::new("/dists/?/x").unwrap();
        assert!(one.matches(&path("/dists/a/x")));
        assert!(!one.matches(&path("/dists/ab/x")));
        assert!(Pattern::new("/**").unwrap().matches(&path("/Packages")));
    }

    #[test]
    fn bad_patterns_are_refused() {
        for text in ["pool/**", "/pool//x", "/pool/../x", "/./x", "/"] {
            assert!(Pattern::new(text).is_err(), "{text}");
        }
    }
}
