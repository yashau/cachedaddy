//! Rewriting the `dist.url` of every version in a Composer metadata file
//! (`{"packages": {"<name>": [{..., "dist": {"url": ...}}, ...]}}`) in place: every other byte,
//! the layout, the order of keys and the minified form included, stays as upstream sent it.

use serde::de::IgnoredAny;
use serde_json::{Map, Value};

/// Replaces the `url` of each version's `dist` object with what `replace` returns for the
/// package's name (the key under `packages`, as written) and the whole `dist` object (`None`
/// keeps it). A version without a `dist` object (minified files leave out what did not change
/// from the version before) is left alone.
///
/// # Errors
///
/// A message if the document is not JSON.
pub(crate) fn rewrite_dists(
    document: &[u8],
    mut replace: impl FnMut(&str, &Map<String, Value>) -> Option<String>,
) -> Result<Vec<u8>, String> {
    // Checked whole first (JSON is UTF-8, RFC 8259 section 8.1, which serde_json does not check
    // in strings it skips), so the scan below can trust the grammar. The scan recurses, so it
    // bounds the nesting itself: serde_json skipping a value does not.
    let text = std::str::from_utf8(document).map_err(|error| error.to_string())?;
    serde_json::from_str::<IgnoredAny>(text).map_err(|error| error.to_string())?;
    let mut scan = Scan {
        doc: document,
        at: 0,
        edits: Vec::new(),
        levels: 0,
    };
    scan.root(&mut replace)?;
    let mut out = Vec::with_capacity(document.len() + scan.edits.len() * 64);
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
    /// Replacements in document order: the byte range of a string token (quotes included) and
    /// its new token.
    edits: Vec<(usize, usize, String)>,
    /// Objects and arrays open around the scan.
    levels: usize,
}

/// The deepest nesting scanned: `serde_json`'s own limit when it builds values. A metadata file
/// nests six deep.
const MAX_LEVELS: usize = 128;

type Replace<'r> = dyn FnMut(&str, &Map<String, Value>) -> Option<String> + 'r;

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

    /// A string token at `self.at`; its range, quotes included.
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
        serde_json::from_slice(&self.doc[start..end]).map_err(|error| error.to_string())
    }

    /// Calls `member` for each member of the object at `self.at` with its key, positioned at
    /// its value, which `member` must consume; skips a value of any other type.
    fn object(
        &mut self,
        member: &mut dyn FnMut(&mut Self, String) -> Result<(), String>,
    ) -> Result<(), String> {
        self.ws();
        if self.peek() != b'{' {
            return self.skip();
        }
        self.enter()?;
        let scanned = self.members(member);
        self.levels -= 1;
        scanned
    }

    /// Opens a container, refusing one nested too deep.
    fn enter(&mut self) -> Result<(), String> {
        self.levels += 1;
        if self.levels > MAX_LEVELS {
            return Err(format!("nested deeper than {MAX_LEVELS}"));
        }
        Ok(())
    }

    fn members(
        &mut self,
        member: &mut dyn FnMut(&mut Self, String) -> Result<(), String>,
    ) -> Result<(), String> {
        self.at += 1;
        self.ws();
        if self.peek() == b'}' {
            self.at += 1;
            return Ok(());
        }
        loop {
            self.ws();
            let key = self.string();
            let key = self.text(key)?;
            self.ws();
            self.at += 1; // ':'
            self.ws();
            member(self, key)?;
            self.ws();
            let next = self.peek();
            self.at += 1;
            if next == b'}' {
                return Ok(());
            }
        }
    }

    /// Calls `element` for each element of the array at `self.at`, positioned at it; skips a
    /// value of any other type.
    fn array(
        &mut self,
        element: &mut dyn FnMut(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        self.ws();
        if self.peek() != b'[' {
            return self.skip();
        }
        self.enter()?;
        let scanned = self.elements(element);
        self.levels -= 1;
        scanned
    }

    fn elements(
        &mut self,
        element: &mut dyn FnMut(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        self.at += 1;
        self.ws();
        if self.peek() == b']' {
            self.at += 1;
            return Ok(());
        }
        loop {
            self.ws();
            element(self)?;
            self.ws();
            let next = self.peek();
            self.at += 1;
            if next == b']' {
                return Ok(());
            }
        }
    }

    /// Skips one value.
    fn skip(&mut self) -> Result<(), String> {
        self.ws();
        match self.peek() {
            b'{' => self.object(&mut |scan, _| scan.skip()),
            b'[' => self.array(&mut Self::skip),
            b'"' => {
                self.string();
                Ok(())
            }
            _ => {
                while self.doc.get(self.at).is_some_and(|b| {
                    !matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
                }) {
                    self.at += 1;
                }
                Ok(())
            }
        }
    }

    fn root(&mut self, replace: &mut Replace<'_>) -> Result<(), String> {
        self.object(&mut |scan, key| {
            if key != "packages" {
                return scan.skip();
            }
            scan.object(&mut |scan, package| {
                scan.array(&mut |scan| {
                    scan.object(&mut |scan, key| {
                        if key == "dist" {
                            scan.dist(&package, replace)
                        } else {
                            scan.skip()
                        }
                    })
                })
            })
        })
    }

    /// A version's `dist`: its `url` replaced if `replace` says so.
    fn dist(&mut self, package: &str, replace: &mut Replace<'_>) -> Result<(), String> {
        self.ws();
        let start = self.at;
        let mut url = None;
        self.object(&mut |scan, key| {
            if key == "url" && scan.peek() == b'"' {
                url = Some(scan.string());
                Ok(())
            } else {
                scan.skip()
            }
        })?;
        let Some(url) = url else {
            return Ok(());
        };
        let Ok(Value::Object(dist)) = serde_json::from_slice(&self.doc[start..self.at]) else {
            return Ok(());
        };
        if let Some(new) = replace(package, &dist) {
            let encoded = serde_json::to_string(&new).map_err(|e| e.to_string())?;
            self.edits.push((url.0, url.1, encoded));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value};

    use super::rewrite_dists;

    fn upper(package: &str, dist: &Map<String, Value>) -> Option<String> {
        let url = dist.get("url")?.as_str()?;
        Some(format!("{package}:{}", url.to_uppercase()))
    }

    #[test]
    fn only_dist_urls_change_and_every_other_byte_stays() {
        let doc = br#"{"minified":"composer/2.0","packages":{"a/b":[{"name":"a/b","url":"no","dist":{"url":"x/1","type":"zip","shasum":""},"source":{"url":"no"}},
  {"version":"2"} , { "dist" : { "type":"zip", "url" : "x/2" } }, {"dist":"__unset"}, {"dist":{"type":"zip"}}],
  "c/d":[{"dist":{"url":"x/3"}}]},"dist":{"url":"no"},"security-advisories":[{"url":"no"}]}"#;
        let out = rewrite_dists(doc, upper).unwrap();
        let expected = String::from_utf8_lossy(doc)
            .replace(r#""x/1""#, r#""a/b:X/1""#)
            .replace(r#""x/2""#, r#""a/b:X/2""#)
            .replace(r#""x/3""#, r#""c/d:X/3""#);
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }

    #[test]
    fn the_replacer_sees_the_whole_dist_and_escapes_are_json() {
        let doc = r#"{"packages":{"a~u002fb":[{"dist":{"shasum":"s","url":"https:~/~/h~/a ~"q~"","reference":"r"}}]}}"#
            .replace('~', "\\");
        let mut seen = Vec::new();
        let out = rewrite_dists(doc.as_bytes(), |package, dist| {
            seen.push((package.to_owned(), Value::Object(dist.clone())));
            Some("\u{e9}\"".to_owned())
        })
        .unwrap();
        assert_eq!(seen[0].0, "a/b");
        assert_eq!(seen[0].1["url"], "https://h/a \"q\"");
        assert_eq!(seen[0].1["shasum"], "s");
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["packages"]["a/b"][0]["dist"]["url"], "\u{e9}\"");
    }

    #[test]
    fn kept_urls_and_other_shapes_are_left_alone() {
        let doc = br#"{"packages":{"a/b":[{"dist":{"url":7}},{"dist":[]},"x",{"dist":{"url":"k"}}],"c/d":{},"e/f":[]},"packages2":[]}"#;
        assert_eq!(rewrite_dists(doc, |_, _| None).unwrap(), doc);
        let doc = br#"{"packages":[],"x":{}}"#;
        assert_eq!(rewrite_dists(doc, upper).unwrap(), doc);
        assert_eq!(rewrite_dists(b"[1,2]", upper).unwrap(), b"[1,2]");
    }

    #[test]
    fn what_is_not_json_is_refused() {
        for doc in [
            &b""[..],
            b"{",
            b"{\"packages\":}",
            b"<html>",
            b"{} x",
            b"\"\xff\"",
        ] {
            assert!(rewrite_dists(doc, upper).is_err(), "{doc:?}");
        }
        let nested = |levels| format!("{}{}", "[".repeat(levels), "]".repeat(levels));
        assert!(rewrite_dists(nested(128).as_bytes(), upper).is_ok());
        for levels in [129, 100_000] {
            assert!(rewrite_dists(nested(levels).as_bytes(), upper).is_err());
        }
    }
}
