//! Rewriting the `url` of each file in a simple-repository JSON page (PEP 691), and nothing else.
//!
//! A scanner rather than a parse into a tree: it walks the page's top-level object to its
//! `files` array and, in each file object, finds the `url` value and the few small values the
//! link needs (`hashes`, `core-metadata` and its older names), which it parses on their own. Every
//! other byte is copied as it was, so `yanked`, `requires-python`, `upload-time`, `size`,
//! `provenance`, `versions`, `meta` and any key a later version adds stay exactly as upstream
//! wrote them, in its order, and a large page never becomes a large tree in memory.

use cachedaddy_api::{Digest, Error, Result};
use serde_json::Value;

/// What a file object says that its link needs.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct File {
    /// The `url`, as written (possibly relative).
    pub(crate) url: String,
    /// `hashes.sha256`.
    pub(crate) sha256: Option<Digest>,
    /// The metadata file's `sha256`: from `core-metadata` (PEP 714), else the older
    /// `dist-info-metadata` or `data-dist-info-metadata` (which pypi.org also sends).
    pub(crate) metadata: Option<Digest>,
}

/// Copies `page`, replacing each file's `url` with what `link` returns for it (`None` keeps it).
///
/// # Errors
///
/// [`Error::Invalid`] if the page is not a JSON object, or the `files` it has is malformed.
pub(crate) fn rewrite(
    page: &[u8],
    mut link: impl FnMut(&File) -> Option<String>,
) -> Result<Vec<u8>> {
    let mut scan = Scanner { page, at: 0 };
    let mut out = Vec::with_capacity(page.len() + page.len() / 4);
    let mut copied = 0;
    scan.object(|scan, key| {
        if key != "files" || scan.peek() != Some(b'[') {
            return scan.skip();
        }
        scan.array(|scan| {
            if scan.peek() != Some(b'{') {
                return scan.skip();
            }
            let mut file = File::default();
            let mut url = None;
            let mut metadata = [None, None, None];
            scan.object(|scan, key| {
                let start = scan.at;
                scan.skip()?;
                let value = (start, scan.at);
                match key.as_str() {
                    "url" => url = Some(value),
                    "hashes" => file.sha256 = sha256(&scan.value(value)?),
                    "core-metadata" => metadata[0] = sha256(&scan.value(value)?),
                    "dist-info-metadata" => metadata[1] = sha256(&scan.value(value)?),
                    "data-dist-info-metadata" => metadata[2] = sha256(&scan.value(value)?),
                    _ => {}
                }
                Ok(())
            })?;
            file.metadata = metadata.into_iter().flatten().next();
            if let Some(span) = url
                && let Value::String(text) = scan.value(span)?
            {
                file.url = text;
                if let Some(new) = link(&file) {
                    out.extend_from_slice(&page[copied..span.0]);
                    let quoted = serde_json::to_vec(&new)
                        .map_err(|e| Error::Invalid(format!("cannot write a url: {e}")))?;
                    out.extend_from_slice(&quoted);
                    copied = span.1;
                }
            }
            Ok(())
        })
    })?;
    scan.space();
    if scan.at != page.len() {
        return Err(scan.error("trailing bytes after the page's object"));
    }
    out.extend_from_slice(&page[copied..]);
    Ok(out)
}

/// The `sha256` of a hash dictionary (`{"sha256": "<hex>"}`); `None` for `true`, `false` or a
/// dictionary without one.
fn sha256(value: &Value) -> Option<Digest> {
    value.get("sha256")?.as_str()?.parse().ok()
}

struct Scanner<'a> {
    page: &'a [u8],
    at: usize,
}

impl Scanner<'_> {
    fn error(&self, what: &str) -> Error {
        Error::Invalid(format!(
            "not a simple-repository JSON page: {what} at byte {}",
            self.at
        ))
    }

    fn space(&mut self) {
        while self
            .page
            .get(self.at)
            .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            self.at += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.space();
        self.page.get(self.at).copied()
    }

    fn expect(&mut self, byte: u8) -> Result<()> {
        if self.peek() == Some(byte) {
            self.at += 1;
            Ok(())
        } else {
            Err(self.error(&format!("expected {:?}", char::from(byte))))
        }
    }

    /// Parses one small value already skipped over.
    fn value(&self, (start, end): (usize, usize)) -> Result<Value> {
        serde_json::from_slice(&self.page[start..end]).map_err(|e| self.error(&e.to_string()))
    }

    /// Calls `member` with each key of the object here, positioned at its value; `member` must
    /// move past the value.
    fn object(&mut self, mut member: impl FnMut(&mut Self, String) -> Result<()>) -> Result<()> {
        self.expect(b'{')?;
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(());
        }
        loop {
            self.space();
            let start = self.at;
            self.string()?;
            let Value::String(key) = self.value((start, self.at))? else {
                return Err(self.error("expected a key"));
            };
            self.expect(b':')?;
            self.space();
            member(self, key)?;
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    return Ok(());
                }
                _ => return Err(self.error("expected , or }")),
            }
        }
    }

    /// Calls `element` at each element of the array here; `element` must move past it.
    fn array(&mut self, mut element: impl FnMut(&mut Self) -> Result<()>) -> Result<()> {
        self.expect(b'[')?;
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(());
        }
        loop {
            self.space();
            element(self)?;
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    return Ok(());
                }
                _ => return Err(self.error("expected , or ]")),
            }
        }
    }

    /// Moves past a string here.
    fn string(&mut self) -> Result<()> {
        if self.page.get(self.at) != Some(&b'"') {
            return Err(self.error("expected a string"));
        }
        self.at += 1;
        while let Some(&byte) = self.page.get(self.at) {
            self.at += 1;
            match byte {
                b'"' => return Ok(()),
                b'\\' => self.at += 1,
                _ => {}
            }
        }
        Err(self.error("an unterminated string"))
    }

    /// Moves past any value here. Containers are checked only for balance; a value the page
    /// relies on is parsed by [`Scanner::value`].
    fn skip(&mut self) -> Result<()> {
        self.space();
        match self.page.get(self.at) {
            Some(b'"') => self.string(),
            Some(b'{' | b'[') => {
                let mut depth = 0usize;
                while let Some(&byte) = self.page.get(self.at) {
                    match byte {
                        b'"' => {
                            self.string()?;
                            continue;
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                self.at += 1;
                                return Ok(());
                            }
                        }
                        _ => {}
                    }
                    self.at += 1;
                }
                Err(self.error("an unterminated object or array"))
            }
            Some(_) => {
                let start = self.at;
                while self.page.get(self.at).is_some_and(|b| {
                    !matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
                }) {
                    self.at += 1;
                }
                if start == self.at {
                    return Err(self.error("expected a value"));
                }
                Ok(())
            }
            None => Err(self.error("the page ends early")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{File, rewrite};

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn only_file_urls_change_and_every_other_byte_stays() {
        let page = format!(
            r#"{{"meta": {{"api-version": "1.4", "url": "keep"}},
  "name": "t", "versions": ["1.0"],
  "files": [
    {{"filename": "t-1.0.whl", "url": "https://f.example/t-1.0.whl", "hashes": {{"sha256": "{A}", "md5": "00"}},
      "core-metadata": {{"sha256": "{B}"}}, "requires-python": ">=3.8", "yanked": "bad \"build\"",
      "size": 12, "upload-time": "2024-01-01T00:00:00.123456Z", "provenance": null, "x-later": [1, {{"url": "deep"}}]}},
    {{"url": "rel/t-1.0.tar.gz", "filename": "t-1.0.tar.gz", "hashes": {{}}, "dist-info-metadata": true, "yanked": false}}
  ], "project-status": {{"status": "active"}}, "url": "top"}}"#
        );
        let mut seen = Vec::new();
        let out = rewrite(page.as_bytes(), |file| {
            seen.push(File {
                url: file.url.clone(),
                sha256: file.sha256,
                metadata: file.metadata,
            });
            Some(format!("C/{}\"", file.url))
        })
        .unwrap();
        let expected = page
            .replace(
                "\"url\": \"https://f.example/t-1.0.whl\"",
                "\"url\": \"C/https://f.example/t-1.0.whl\\\"\"",
            )
            .replace(
                "\"url\": \"rel/t-1.0.tar.gz\"",
                "\"url\": \"C/rel/t-1.0.tar.gz\\\"\"",
            );
        assert_eq!(String::from_utf8(out).unwrap(), expected);
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].sha256, Some(A.parse().unwrap()));
        assert_eq!(seen[0].metadata, Some(B.parse().unwrap()));
        assert_eq!((seen[1].sha256, seen[1].metadata), (None, None));
    }

    #[test]
    fn pypis_older_metadata_key_counts_and_core_metadata_wins() {
        let page = format!(
            r#"{{"files":[{{"data-dist-info-metadata":{{"sha256":"{A}"}},"url":"u"}},{{"core-metadata":{{"sha256":"{B}"}},"dist-info-metadata":{{"sha256":"{A}"}},"url":"v"}}]}}"#
        );
        let mut metadata = Vec::new();
        rewrite(page.as_bytes(), |file| {
            metadata.push(file.metadata);
            None
        })
        .unwrap();
        assert_eq!(
            metadata,
            [Some(A.parse().unwrap()), Some(B.parse().unwrap())]
        );
    }

    #[test]
    fn escaped_urls_and_pages_without_files_work() {
        let out = rewrite(br#"{"files":[{"url":"a\/b!"}]}"#, |file| {
            assert_eq!(file.url, "a/b!");
            None
        })
        .unwrap();
        assert_eq!(out, br#"{"files":[{"url":"a\/b!"}]}"#);
        let list = br#" {"meta":{"api-version":"1.0"},"projects":[{"name":"a"}]} "#;
        assert_eq!(rewrite(list, |_| unreachable!()).unwrap(), list);
    }

    #[test]
    fn malformed_pages_are_refused() {
        for page in [
            "",
            "[]",
            "<html>",
            r#"{"files":[{"url":"x"}]"#,
            r#"{"files":[{"url":"x}]}"#,
            r#"{"files":[{"url":}]}"#,
            r#"{"files":[{"url":"x" "y":1}]}"#,
            r#"{"a":1} x"#,
        ] {
            assert!(
                rewrite(page.as_bytes(), |_| None).is_err(),
                "{page:?} was accepted"
            );
        }
    }
}
