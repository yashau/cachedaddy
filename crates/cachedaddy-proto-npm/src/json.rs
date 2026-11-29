//! Rewriting chosen string values of a JSON document in place: every other byte, the layout and
//! the order of keys included, stays as upstream sent it.

use serde::de::IgnoredAny;

/// One step of a path into a document: an object member by name, or any member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The member with this key.
    Key(&'static str),
    /// Every member of an object.
    Any,
}

/// Replaces each string found at `path` with what `replace` returns for it (`None` keeps it).
/// Arrays are not entered: no path the npm module rewrites crosses one.
///
/// # Errors
///
/// A message if the document is not JSON.
pub(crate) fn rewrite_strings(
    document: &[u8],
    path: &[Step],
    mut replace: impl FnMut(&str) -> Option<String>,
) -> Result<Vec<u8>, String> {
    // Checked whole first (JSON is UTF-8, RFC 8259 section 8.1, which serde_json does not check
    // in strings it skips), so the scan below can trust the grammar. The scan recurses, so it
    // bounds the nesting itself: serde_json skipping a value does not.
    let text = std::str::from_utf8(document).map_err(|error| error.to_string())?;
    serde_json::from_str::<IgnoredAny>(text).map_err(|error| error.to_string())?;
    let mut scan = Scan {
        doc: document,
        at: 0,
        path,
        edits: Vec::new(),
        levels: 0,
    };
    scan.value(Some(0), &mut replace)?;
    let mut out = Vec::with_capacity(document.len());
    let mut copied = 0;
    for (start, end, text) in scan.edits {
        out.extend_from_slice(&document[copied..start]);
        out.extend_from_slice(text.as_bytes());
        copied = end;
    }
    out.extend_from_slice(&document[copied..]);
    Ok(out)
}

struct Scan<'a> {
    doc: &'a [u8],
    at: usize,
    path: &'a [Step],
    /// Replacements in document order: the byte range of a string token (quotes included) and
    /// its new token.
    edits: Vec<(usize, usize, String)>,
    /// Objects and arrays open around the scan.
    levels: usize,
}

/// The deepest nesting scanned: `serde_json`'s own limit when it builds values. A packument nests
/// five deep.
const MAX_LEVELS: usize = 128;

impl Scan<'_> {
    fn ws(&mut self) {
        while self
            .doc
            .get(self.at)
            .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            self.at += 1;
        }
    }

    fn peek(&self) -> u8 {
        self.doc.get(self.at).copied().unwrap_or(0)
    }

    /// A string token starting at `self.at`; returns its range, quotes included.
    fn string(&mut self) -> (usize, usize) {
        let start = self.at;
        self.at += 1;
        while let Some(&b) = self.doc.get(self.at) {
            self.at += 1;
            match b {
                b'\\' => self.at += 1,
                b'"' => break,
                _ => {}
            }
        }
        (start, self.at)
    }

    fn text(&self, (start, end): (usize, usize)) -> Result<String, String> {
        let token = &self.doc[start..end];
        let inner = &token[1..token.len() - 1];
        if inner.contains(&b'\\') {
            serde_json::from_slice(token).map_err(|error| error.to_string())
        } else {
            std::str::from_utf8(inner)
                .map(str::to_owned)
                .map_err(|error| error.to_string())
        }
    }

    /// One value. `depth` is how many steps of the path lead here, or `None` off the path.
    fn value(
        &mut self,
        depth: Option<usize>,
        replace: &mut impl FnMut(&str) -> Option<String>,
    ) -> Result<(), String> {
        self.ws();
        if !matches!(self.peek(), b'{' | b'[') {
            return self.token(depth, replace);
        }
        self.levels += 1;
        if self.levels > MAX_LEVELS {
            return Err(format!("nested deeper than {MAX_LEVELS}"));
        }
        let scanned = self.token(depth, replace);
        self.levels -= 1;
        scanned
    }

    /// The value at `self.at`, past any whitespace.
    fn token(
        &mut self,
        depth: Option<usize>,
        replace: &mut impl FnMut(&str) -> Option<String>,
    ) -> Result<(), String> {
        match self.peek() {
            b'{' => {
                self.at += 1;
                self.ws();
                if self.peek() == b'}' {
                    self.at += 1;
                    return Ok(());
                }
                loop {
                    self.ws();
                    let key = self.string();
                    let child = match depth.and_then(|d| self.path.get(d).map(|step| (d, step))) {
                        Some((d, Step::Any)) => Some(d + 1),
                        Some((d, Step::Key(name))) if self.text(key)? == *name => Some(d + 1),
                        _ => None,
                    };
                    self.ws();
                    self.at += 1; // ':'
                    self.value(child, replace)?;
                    self.ws();
                    let next = self.peek();
                    self.at += 1;
                    if next == b'}' {
                        return Ok(());
                    }
                }
            }
            b'[' => {
                self.at += 1;
                self.ws();
                if self.peek() == b']' {
                    self.at += 1;
                    return Ok(());
                }
                loop {
                    self.value(None, replace)?;
                    self.ws();
                    let next = self.peek();
                    self.at += 1;
                    if next == b']' {
                        return Ok(());
                    }
                }
            }
            b'"' => {
                let token = self.string();
                if depth == Some(self.path.len())
                    && let Some(new) = replace(&self.text(token)?)
                {
                    let encoded = serde_json::to_string(&new).map_err(|e| e.to_string())?;
                    self.edits.push((token.0, token.1, encoded));
                }
                Ok(())
            }
            _ => {
                // A number, true, false or null: up to the next delimiter.
                while self.doc.get(self.at).is_some_and(|b| {
                    !matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
                }) {
                    self.at += 1;
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Step, rewrite_strings};

    const TARBALLS: [Step; 4] = [
        Step::Key("versions"),
        Step::Any,
        Step::Key("dist"),
        Step::Key("tarball"),
    ];

    #[expect(
        clippy::unnecessary_wraps,
        reason = "a replacer returns an Option, None keeping the string"
    )]
    fn upper(text: &str) -> Option<String> {
        Some(text.to_uppercase())
    }

    #[test]
    fn only_the_strings_on_the_path_change_and_every_other_byte_stays() {
        let doc = br#"{ "name":"a","versions" : {"1.0.0":{"dist":{"tarball":"x/1","shasum":"s"},"n":[1,2.5e3,true,null,{"tarball":"no"}]},
  "2.0.0" : { "tarball": "no", "dist" : { "integrity":"i", "tarball" : "x/2" } } },
  "dist":{"tarball":"no"}, "time":{"1.0.0":"t"} }"#;
        let out = rewrite_strings(doc, &TARBALLS, upper).unwrap();
        let expected = String::from_utf8_lossy(doc)
            .replace(r#""x/1""#, r#""X/1""#)
            .replace(r#""x/2""#, r#""X/2""#);
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }

    #[test]
    fn escapes_are_read_and_written_as_json() {
        // `~` stands for a backslash, so the escapes are written out here as upstream would.
        let doc = r#"{"versions":{"1":{"dist":{"tarball":"https:~/~/r~u002eexample~/a ~"q~""}}},"k~u0065y":"~ud83d~ude00"}"#
            .replace('~', "\\");
        let mut seen = Vec::new();
        let out = rewrite_strings(doc.as_bytes(), &TARBALLS, |text| {
            seen.push(text.to_owned());
            Some(format!("{text}\u{e9}"))
        })
        .unwrap();
        assert_eq!(seen, [r#"https://r.example/a "q""#]);
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            value["versions"]["1"]["dist"]["tarball"],
            "https://r.example/a \"q\"\u{e9}"
        );
        assert_eq!(value["key"], "\u{1f600}");
    }

    #[test]
    fn a_kept_string_and_a_value_of_another_type_are_left_alone() {
        let doc = br#"{"versions":{"1":{"dist":{"tarball":"keep"}},"2":{"dist":{"tarball":7}},"3":{"dist":[]},"4":"x"}}"#;
        let out = rewrite_strings(doc, &TARBALLS, |_| None).unwrap();
        assert_eq!(out, doc);
        let out = rewrite_strings(doc, &TARBALLS, upper).unwrap();
        assert_eq!(
            out,
            br#"{"versions":{"1":{"dist":{"tarball":"KEEP"}},"2":{"dist":{"tarball":7}},"3":{"dist":[]},"4":"x"}}"#
        );
    }

    #[test]
    fn a_short_path_and_empty_containers() {
        let doc = br#"{"dist":{},"x":[],"y":{}, "dist" : {"tarball":"a"}}"#;
        let out = rewrite_strings(doc, &[Step::Key("dist"), Step::Key("tarball")], upper).unwrap();
        assert_eq!(
            out,
            br#"{"dist":{},"x":[],"y":{}, "dist" : {"tarball":"A"}}"#
        );
    }

    #[test]
    fn what_is_not_json_is_refused() {
        for doc in [
            &b""[..],
            b"{",
            b"{\"versions\":}",
            b"<html>",
            b"{\"a\":1} x",
            b"\"\xff\"",
        ] {
            assert!(rewrite_strings(doc, &TARBALLS, upper).is_err(), "{doc:?}");
        }
        // Nesting is bounded, so a hostile document cannot exhaust the stack.
        let nested = |levels| format!("{}{}", "[".repeat(levels), "]".repeat(levels));
        assert!(rewrite_strings(nested(128).as_bytes(), &TARBALLS, upper).is_ok());
        // Under Miri a thousand levels stand for a hundred thousand: past the bound either way,
        // and the full depth took Miri two minutes of the job's ten.
        let hostile = if cfg!(miri) { 1_000 } else { 100_000 };
        for levels in [129, hostile] {
            let deep = nested(levels);
            assert!(rewrite_strings(deep.as_bytes(), &TARBALLS, upper).is_err());
        }
    }
}
