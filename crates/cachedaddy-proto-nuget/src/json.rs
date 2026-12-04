//! Rewriting chosen string values of a JSON document in place: every other byte, the layout and
//! the order of keys included, stays as the feed sent it.

use serde::de::IgnoredAny;

/// One step of a path into a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The member of an object with this key.
    Key(&'static str),
    /// Every element of an array.
    Each,
}

/// Replaces each string found at one of `paths` with what `replace` returns for it (`None` keeps
/// it). `replace` gets the index of the path it was found at, the array indices along the way
/// (one per [`Step::Each`]) and the string.
///
/// # Errors
///
/// A message if the document is not JSON.
pub(crate) fn rewrite_strings(
    document: &[u8],
    paths: &[&[Step]],
    mut replace: impl FnMut(usize, &[usize], &str) -> Option<String>,
) -> Result<Vec<u8>, String> {
    // Checked whole first (JSON is UTF-8, RFC 8259 section 8.1, which serde_json does not check
    // in strings it skips), so the scan below can trust the grammar. The scan recurses, so it
    // bounds the nesting itself.
    let text = std::str::from_utf8(document).map_err(|error| error.to_string())?;
    serde_json::from_str::<IgnoredAny>(text).map_err(|error| error.to_string())?;
    let mut scan = Scan {
        doc: document,
        at: 0,
        paths,
        edits: Vec::new(),
        levels: 0,
        indices: Vec::new(),
    };
    let all: Vec<usize> = (0..paths.len()).collect();
    scan.value(&all, 0, &mut replace)?;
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
    paths: &'a [&'a [Step]],
    /// Replacements in document order: the byte range of a string token (quotes included) and
    /// its new token.
    edits: Vec<(usize, usize, String)>,
    /// Objects and arrays open around the scan.
    levels: usize,
    /// The array indices of the elements the scan is in, along the paths still followed.
    indices: Vec<usize>,
}

/// The deepest nesting scanned: `serde_json`'s own limit when it builds values. A registration
/// index nests seven deep.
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

    /// The paths of `active` whose next step at `depth` is `matches`.
    fn next(&self, active: &[usize], depth: usize, matches: impl Fn(Step) -> bool) -> Vec<usize> {
        active
            .iter()
            .copied()
            .filter(|&path| {
                self.paths[path]
                    .get(depth)
                    .is_some_and(|&step| matches(step))
            })
            .collect()
    }

    /// One value, `depth` steps down every path in `active`.
    fn value(
        &mut self,
        active: &[usize],
        depth: usize,
        replace: &mut impl FnMut(usize, &[usize], &str) -> Option<String>,
    ) -> Result<(), String> {
        self.ws();
        if !matches!(self.peek(), b'{' | b'[') {
            return self.token(active, depth, replace);
        }
        self.levels += 1;
        if self.levels > MAX_LEVELS {
            return Err(format!("nested deeper than {MAX_LEVELS}"));
        }
        let scanned = self.token(active, depth, replace);
        self.levels -= 1;
        scanned
    }

    /// The value at `self.at`, past any whitespace.
    fn token(
        &mut self,
        active: &[usize],
        depth: usize,
        replace: &mut impl FnMut(usize, &[usize], &str) -> Option<String>,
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
                    let child = if active.is_empty() {
                        Vec::new()
                    } else {
                        let key = self.text(key)?;
                        self.next(
                            active,
                            depth,
                            |step| matches!(step, Step::Key(name) if name == key),
                        )
                    };
                    self.ws();
                    self.at += 1; // ':'
                    self.value(&child, depth + 1, replace)?;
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
                let child = self.next(active, depth, |step| step == Step::Each);
                let mut index = 0;
                loop {
                    self.indices.push(index);
                    let scanned = self.value(&child, depth + 1, replace);
                    self.indices.pop();
                    scanned?;
                    index += 1;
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
                let found = active.iter().find(|&&path| self.paths[path].len() == depth);
                if let Some(&path) = found {
                    // Only the indices of the arrays this path steps through.
                    let arrays = self.paths[path]
                        .iter()
                        .filter(|&&step| step == Step::Each)
                        .count();
                    let indices = &self.indices[self.indices.len() - arrays..];
                    if let Some(new) = replace(path, indices, &self.text(token)?) {
                        let encoded = serde_json::to_string(&new).map_err(|e| e.to_string())?;
                        self.edits.push((token.0, token.1, encoded));
                    }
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

    const ITEM_IDS: [Step; 3] = [Step::Key("items"), Step::Each, Step::Key("@id")];
    const TOP_ID: [Step; 1] = [Step::Key("@id")];

    #[test]
    fn only_the_strings_on_the_paths_change_and_every_other_byte_stays() {
        let doc = br#"{ "@id":"a", "items" : [ {"@id":"b","n":[1,2.5e3,true,null,{"@id":"no"}]},
  {"x":{"@id":"no"}, "@id" : "c"} ], "other":{"@id":"no"}, "count": 2 }"#;
        let mut seen = Vec::new();
        let out = rewrite_strings(doc, &[&ITEM_IDS, &TOP_ID], |path, indices, text| {
            seen.push((path, indices.to_vec(), text.to_owned()));
            Some(text.to_uppercase())
        })
        .unwrap();
        let expected = String::from_utf8_lossy(doc)
            .replace(r#""@id":"a""#, r#""@id":"A""#)
            .replace(r#""@id":"b""#, r#""@id":"B""#)
            .replace(r#""@id" : "c""#, r#""@id" : "C""#);
        assert_eq!(String::from_utf8(out).unwrap(), expected);
        assert_eq!(
            seen,
            [
                (1, vec![], "a".to_owned()),
                (0, vec![0], "b".to_owned()),
                (0, vec![1], "c".to_owned()),
            ]
        );
    }

    #[test]
    fn a_root_array_and_nested_arrays_give_their_indices() {
        let doc = br#"[{"@id":"x"},{"items":[{"@id":"y"},{"@id":"z"}]}]"#;
        let nested: [Step; 4] = [Step::Each, Step::Key("items"), Step::Each, Step::Key("@id")];
        let root: [Step; 2] = [Step::Each, Step::Key("@id")];
        let mut seen = Vec::new();
        rewrite_strings(doc, &[&root, &nested], |path, indices, text| {
            seen.push((path, indices.to_vec(), text.to_owned()));
            None
        })
        .unwrap();
        assert_eq!(
            seen,
            [
                (0, vec![0], "x".to_owned()),
                (1, vec![1, 0], "y".to_owned()),
                (1, vec![1, 1], "z".to_owned()),
            ]
        );
    }

    #[test]
    fn escapes_are_read_and_written_as_json() {
        // `~` stands for a backslash, so the escapes are written out here as a feed would.
        let doc = r#"{"@id":"https:~/~/r~u002eexample~/a ~"q~"","k~u0065y":"~ud83d~ude00"}"#
            .replace('~', "\\");
        let mut seen = Vec::new();
        let out = rewrite_strings(doc.as_bytes(), &[&TOP_ID], |_, _, text| {
            seen.push(text.to_owned());
            Some(format!("{text}\u{e9}"))
        })
        .unwrap();
        assert_eq!(seen, [r#"https://r.example/a "q""#]);
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["@id"], "https://r.example/a \"q\"\u{e9}");
        assert_eq!(value["key"], "\u{1f600}");
    }

    #[test]
    fn a_kept_string_and_a_value_of_another_type_are_left_alone() {
        let doc = br#"{"items":[{"@id":"keep"},{"@id":7},{"@id":[]},"x",{}],"@id":{"a":"b"}}"#;
        let out = rewrite_strings(doc, &[&ITEM_IDS, &TOP_ID], |_, _, _| None).unwrap();
        assert_eq!(out, doc);
        let out = rewrite_strings(doc, &[&ITEM_IDS, &TOP_ID], |_, _, text| {
            Some(text.to_uppercase())
        })
        .unwrap();
        assert_eq!(
            out,
            br#"{"items":[{"@id":"KEEP"},{"@id":7},{"@id":[]},"x",{}],"@id":{"a":"b"}}"#
        );
    }

    #[test]
    fn what_is_not_json_is_refused() {
        let upper = |_: usize, _: &[usize], text: &str| Some(text.to_uppercase());
        for doc in [
            &b""[..],
            b"{",
            b"{\"items\":}",
            b"<html>",
            b"{\"a\":1} x",
            b"\"\xff\"",
        ] {
            assert!(
                rewrite_strings(doc, &[&ITEM_IDS], upper).is_err(),
                "{doc:?}"
            );
        }
        // Nesting is bounded, so a hostile document cannot exhaust the stack.
        let nested = |levels| format!("{}{}", "[".repeat(levels), "]".repeat(levels));
        assert!(rewrite_strings(nested(128).as_bytes(), &[&ITEM_IDS], upper).is_ok());
        let hostile = if cfg!(miri) { 1_000 } else { 100_000 };
        for levels in [129, hostile] {
            let deep = nested(levels);
            assert!(rewrite_strings(deep.as_bytes(), &[&ITEM_IDS], upper).is_err());
        }
    }
}
