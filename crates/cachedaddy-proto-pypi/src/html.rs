//! Rewriting the `href` of each anchor in a simple-repository HTML page, and nothing else.
//!
//! A small tokenizer rather than an HTML parser: it finds start tags (skipping comments and the
//! raw text of `<script>` and `<style>`), reads their attributes with HTML's quoting rules, and
//! replaces only the value of an `<a>`'s `href` when the callback gives a new one. Every other
//! byte is copied as it was, so `data-requires-python`, `data-yanked`, `data-dist-info-metadata`,
//! `data-core-metadata`, the text of each anchor and the page's meta tags stay exactly as upstream
//! wrote them. Linear in the page's size: the project list of pypi.org is about 50 MB.

/// One anchor's attributes, values decoded.
#[derive(Debug)]
pub(crate) struct Anchor<'a> {
    attributes: Vec<(String, std::borrow::Cow<'a, str>)>,
}

impl Anchor<'_> {
    /// The decoded value of an attribute, by lowercase name; the first if it is repeated, as HTML
    /// reads it. An attribute with no value is the empty string.
    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(attribute, _)| attribute == name)
            .map(|(_, value)| value.as_ref())
    }
}

/// One attribute of a tag, as positions in the page.
struct Attribute {
    name: String,
    /// Where the value is in the page, quotes included; `None` for an attribute with no value.
    value: Option<(usize, usize)>,
    /// The value without its quotes.
    raw: (usize, usize),
}

/// Copies `page`, replacing each anchor's `href` with what `link` returns for it (`None` keeps
/// it). A page that is not UTF-8 is read lossily for the callback, but bytes outside the
/// replaced values are still copied as they were.
pub(crate) fn rewrite(page: &[u8], mut link: impl FnMut(&Anchor<'_>) -> Option<String>) -> Vec<u8> {
    let mut out = Vec::with_capacity(page.len() + page.len() / 4);
    let mut copied = 0;
    tags(page, |name, attributes, _| {
        if name == "a"
            && let Some(href) = attributes.iter().find(|a| a.name == "href")
            && let Some((start, stop)) = href.value
        {
            let anchor = Anchor {
                attributes: attributes
                    .iter()
                    .map(|a| (a.name.clone(), decode(&page[a.raw.0..a.raw.1])))
                    .collect(),
            };
            if let Some(new) = link(&anchor) {
                out.extend_from_slice(&page[copied..start]);
                out.push(b'"');
                escape(&new, &mut out);
                out.push(b'"');
                copied = stop;
            }
        }
        false
    });
    out.extend_from_slice(&page[copied..]);
    out
}

/// Copies `page` without each anchor whose `href` `drop` says to leave out: the `<a>` start tag,
/// its text, its `</a>`, and a `<br>` right after it (how PEP 503 pages end each line). Every other
/// byte is copied as it was.
pub(crate) fn remove_anchors(page: &[u8], mut drop: impl FnMut(&str) -> bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(page.len());
    let mut copied = 0;
    tags(page, |name, attributes, (start, end)| {
        if name != "a" || start < copied {
            return false;
        }
        let Some(href) = attributes
            .iter()
            .find(|a| a.name == "href" && a.value.is_some())
        else {
            return false;
        };
        if !drop(&decode(&page[href.raw.0..href.raw.1])) {
            return false;
        }
        let close = find_ignore_case(page, end, b"</a")
            .and_then(|at| find(page, at, b">").map(|gt| gt + 1))
            .unwrap_or(page.len());
        let mut stop = close;
        if page
            .get(stop..stop + 3)
            .is_some_and(|br| br.eq_ignore_ascii_case(b"<br"))
        {
            stop = find(page, stop, b">").map_or(page.len(), |gt| gt + 1);
        }
        if page.get(stop) == Some(&b'\n') {
            stop += 1;
        }
        out.extend_from_slice(&page[copied..start]);
        copied = stop;
        false
    });
    out.extend_from_slice(&page[copied.min(page.len())..]);
    out
}

/// The decoded `href` of the page's first anchor that `wanted` accepts.
pub(crate) fn find_href(page: &[u8], mut wanted: impl FnMut(&str) -> bool) -> Option<String> {
    let mut found = None;
    tags(page, |name, attributes, _| {
        if name == "a"
            && let Some(href) = attributes
                .iter()
                .find(|a| a.name == "href" && a.value.is_some())
        {
            let href = decode(&page[href.raw.0..href.raw.1]);
            if wanted(&href) {
                found = Some(href.into_owned());
                return true;
            }
        }
        false
    });
    found
}

/// The `href` of the page's first `<base>` that has one, decoded: what pip, uv and Poetry resolve
/// every relative link against instead of the page's URL.
pub(crate) fn base(page: &[u8]) -> Option<String> {
    let mut found = None;
    tags(page, |name, attributes, _| {
        if name == "base"
            && let Some(href) = attributes
                .iter()
                .find(|a| a.name == "href" && a.value.is_some())
        {
            found = Some(decode(&page[href.raw.0..href.raw.1]).into_owned());
            return true;
        }
        false
    });
    found
}

/// Calls `visit` with each start tag's lowercase name, attributes and where it is (from its `<`
/// to after its `>`), in order, until it returns `true`. Comments and the raw text of `<script>`
/// and `<style>` hold no tags.
fn tags(page: &[u8], mut visit: impl FnMut(&str, &[Attribute], (usize, usize)) -> bool) {
    let mut i = 0;
    while let Some(at) = find(page, i, b"<") {
        if page[at..].starts_with(b"<!--") {
            i = find(page, at + 4, b"-->").map_or(page.len(), |end| end + 3);
            continue;
        }
        if !page.get(at + 1).is_some_and(u8::is_ascii_alphabetic) {
            i = at + 1;
            continue;
        }
        let (name, attributes, end) = tag(page, at + 1);
        if visit(&name, &attributes, (at, end)) {
            return;
        }
        i = end;
        if name == "script" || name == "style" {
            let close = format!("</{name}");
            i = find_ignore_case(page, i, close.as_bytes()).unwrap_or(page.len());
        }
    }
}

/// Reads a start tag whose name begins at `at`: its lowercase name, its attributes, and where it
/// ends (after its `>`, or the page's end).
fn tag(page: &[u8], mut at: usize) -> (String, Vec<Attribute>, usize) {
    let start = at;
    while at < page.len() && !page[at].is_ascii_whitespace() && !matches!(page[at], b'>' | b'/') {
        at += 1;
    }
    let name = String::from_utf8_lossy(&page[start..at]).to_ascii_lowercase();
    let mut attributes = Vec::new();
    loop {
        while at < page.len() && (page[at].is_ascii_whitespace() || page[at] == b'/') {
            at += 1;
        }
        if at >= page.len() {
            return (name, attributes, page.len());
        }
        if page[at] == b'>' {
            return (name, attributes, at + 1);
        }
        let name_start = at;
        // An attribute name may start with `=` (HTML's rule); it ends at space, `/`, `>` or `=`.
        at += 1;
        while at < page.len()
            && !page[at].is_ascii_whitespace()
            && !matches!(page[at], b'/' | b'>' | b'=')
        {
            at += 1;
        }
        let attribute = String::from_utf8_lossy(&page[name_start..at]).to_ascii_lowercase();
        let mut after = at;
        while after < page.len() && page[after].is_ascii_whitespace() {
            after += 1;
        }
        if page.get(after) != Some(&b'=') {
            attributes.push(Attribute {
                name: attribute,
                value: None,
                raw: (at, at),
            });
            continue;
        }
        at = after + 1;
        while at < page.len() && page[at].is_ascii_whitespace() {
            at += 1;
        }
        let value_start = at;
        let (raw, value_end) = if let Some(&quote @ (b'"' | b'\'')) = page.get(at) {
            let close = find(page, at + 1, &[quote]).unwrap_or(page.len());
            ((at + 1, close), (close + 1).min(page.len()))
        } else {
            while at < page.len() && !page[at].is_ascii_whitespace() && page[at] != b'>' {
                at += 1;
            }
            ((value_start, at), at)
        };
        at = value_end;
        attributes.push(Attribute {
            name: attribute,
            value: Some((value_start, value_end)),
            raw,
        });
    }
}

fn find(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| from + at)
}

fn find_ignore_case(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
        .map(|at| from + at)
}

/// An attribute value with its character references decoded: the named ones a URL or a digest
/// may hold (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`) and numeric ones. Anything else is kept
/// as written.
fn decode(raw: &[u8]) -> std::borrow::Cow<'_, str> {
    let text = String::from_utf8_lossy(raw);
    if !text.contains('&') {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest: &str = &text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let reference = rest.find(';').map(|end| (&rest[1..end], end));
        let decoded = reference.and_then(|(name, end)| {
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => name.strip_prefix('#').and_then(|number| {
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => number.parse().ok(),
                    };
                    code.and_then(char::from_u32)
                }),
            };
            c.map(|c| (c, end))
        });
        if let Some((c, end)) = decoded {
            out.push(c);
            rest = &rest[end + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

/// Writes `text` as the inside of a double-quoted attribute value.
fn escape(text: &str, out: &mut Vec<u8>) {
    for byte in text.bytes() {
        match byte {
            b'&' => out.extend_from_slice(b"&amp;"),
            b'"' => out.extend_from_slice(b"&quot;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'>' => out.extend_from_slice(b"&gt;"),
            _ => out.push(byte),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{base, remove_anchors, rewrite};

    #[test]
    fn anchors_are_removed_with_their_text_and_line_break() {
        let page = "<html><body>\n<a href=\"/f/a-1.0.tar.gz#sha256=aa\">a-1.0.tar.gz</a><br />\n<A HREF='/f/a-1.1.tar.gz'>a-1.1.tar.gz</A><br/>\n<!-- <a href=\"/f/a-1.1.tar.gz\">x</a> -->\n<a href=\"/f/a-1.2.tar.gz\" data-yanked=\"\">a-1.2.tar.gz</a>\n</body></html>";
        let out = remove_anchors(page.as_bytes(), |href| {
            href.contains("a-1.1") || href.contains("a-1.2")
        });
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "<html><body>\n<a href=\"/f/a-1.0.tar.gz#sha256=aa\">a-1.0.tar.gz</a><br />\n<!-- <a href=\"/f/a-1.1.tar.gz\">x</a> -->\n</body></html>"
        );
        // Nothing to drop: the page as it was.
        assert_eq!(remove_anchors(page.as_bytes(), |_| false), page.as_bytes());
    }

    fn upper(page: &str) -> String {
        String::from_utf8(rewrite(page.as_bytes(), |a| {
            a.get("href").map(str::to_uppercase)
        }))
        .unwrap()
    }

    #[test]
    fn only_hrefs_of_anchors_change() {
        let page = "<!DOCTYPE html>\n<html><head><meta name=\"pypi:repository-version\" content=\"1.4\"><link href=\"x\"></head>\n<body><A HREF='a.whl#sha256=00' data-requires-python=\"&gt;=3.8\" data-yanked>a.whl</A><br/>\n<a class=x href=b.whl data-core-metadata=\"sha256=11\">b.whl</a></body></html>";
        assert_eq!(
            upper(page),
            "<!DOCTYPE html>\n<html><head><meta name=\"pypi:repository-version\" content=\"1.4\"><link href=\"x\"></head>\n<body><A HREF=\"A.WHL#SHA256=00\" data-requires-python=\"&gt;=3.8\" data-yanked>a.whl</A><br/>\n<a class=x href=\"B.WHL\" data-core-metadata=\"sha256=11\">b.whl</a></body></html>"
        );
    }

    #[test]
    fn values_are_decoded_for_the_callback_and_escaped_back() {
        let page = r#"<a href="x?a=1&amp;b=&#50;" data-requires-python="&gt;=3.8,&lt;4" data-yanked="bad &quot;build&quot;">x</a>"#;
        let mut seen = Vec::new();
        let out = rewrite(page.as_bytes(), |a| {
            seen.push((
                a.get("href").unwrap().to_owned(),
                a.get("data-requires-python").unwrap().to_owned(),
                a.get("data-yanked").unwrap().to_owned(),
            ));
            Some(format!("{}&\"", a.get("href").unwrap()))
        });
        assert_eq!(
            seen,
            [(
                "x?a=1&b=2".to_owned(),
                ">=3.8,<4".to_owned(),
                "bad \"build\"".to_owned()
            )]
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            r#"<a href="x?a=1&amp;b=2&amp;&quot;" data-requires-python="&gt;=3.8,&lt;4" data-yanked="bad &quot;build&quot;">x</a>"#
        );
    }

    #[test]
    fn comments_scripts_and_other_tags_are_left_alone() {
        let page = "<!-- <a href=\"c\"> --><script>var s = '<a href=\"s\">';</script><p title='<a href=q>'>t</p><a href=\"a\">a</a>< a href=\"no\"><a>none</a>";
        assert_eq!(
            upper(page),
            "<!-- <a href=\"c\"> --><script>var s = '<a href=\"s\">';</script><p title='<a href=q>'>t</p><a href=\"A\">a</a>< a href=\"no\"><a>none</a>"
        );
    }

    #[test]
    fn a_link_kept_and_truncated_pages_are_copied_exactly() {
        for page in [
            "<a href=\"x\">",
            "<a href=\"x",
            "<a href",
            "<a",
            "<",
            "text &amp; <b",
        ] {
            let out = rewrite(page.as_bytes(), |_| None);
            assert_eq!(out, page.as_bytes());
        }
        assert_eq!(upper("<a href=\"x"), "<a href=\"X\"");
    }

    #[test]
    fn the_first_base_with_an_href_is_found() {
        assert_eq!(
            base(b"<html><head><base target=x><BASE HREF='/a/?x=1&amp;y'><base href=b></head>")
                .as_deref(),
            Some("/a/?x=1&y")
        );
        assert_eq!(base(b"<!-- <base href=c> --><a href=x>"), None);
    }

    #[test]
    fn bytes_that_are_not_utf8_survive() {
        let page = b"<p>\xff</p><a href=\"x\">\xfe</a>";
        let out = rewrite(page, |_| Some("y".to_owned()));
        assert_eq!(out, b"<p>\xff</p><a href=\"y\">\xfe</a>");
    }
}
