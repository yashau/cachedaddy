//! The little XML Route 53 needs: the text of named elements in its answers, and escaping for
//! the change batch. Its answers are flat enough that a tag scan reads them; nothing here parses
//! arbitrary XML.

/// The text of every `<tag>...</tag>` in `xml`, in order, unescaped. Elements of that name must
/// not nest (none in Route 53's answers do).
#[must_use]
pub fn texts(xml: &str, tag: &str) -> Vec<String> {
    elements(xml, tag).into_iter().map(unescape).collect()
}

/// The raw inner XML of every `<tag>...</tag>` in `xml`, in order.
#[must_use]
pub fn elements<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else {
            break;
        };
        found.push(&after[..end]);
        rest = &after[end + close.len()..];
    }
    found
}

/// The first text of `<tag>` in `xml`.
#[must_use]
pub fn text(xml: &str, tag: &str) -> Option<String> {
    texts(xml, tag).into_iter().next()
}

/// Escapes text for an element's content.
#[must_use]
pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Undoes XML's escapes, including numeric ones.
#[must_use]
pub fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let after = &rest[at..];
        let Some(end) = after.find(';') else {
            out.push_str(after);
            return out;
        };
        let entity = &after[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => out.push(c),
            None => out.push_str(&after[..=end]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::{elements, escape, text, texts, unescape};

    #[test]
    fn texts_are_found_in_order_and_unescaped() {
        let xml =
            "<A><Value>&quot;one&quot;</Value><Value>&quot;two&amp;&#34;&#x41;&quot;</Value></A>";
        assert_eq!(texts(xml, "Value"), ["\"one\"", "\"two&\"A\""]);
        assert_eq!(text(xml, "Missing"), None);
        assert_eq!(
            elements("<R><N>a</N></R><R><N>b</N></R>", "R"),
            ["<N>a</N>", "<N>b</N>"]
        );
    }

    #[test]
    fn escaping_round_trips() {
        let raw = "a<b>&\"c\"";
        assert_eq!(unescape(&escape(raw)), raw);
        assert_eq!(unescape("&bogus; &"), "&bogus; &");
    }
}
