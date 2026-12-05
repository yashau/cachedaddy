//! The queries of the two search calls, in one spelling: the Conan client writes them with
//! Python's `urlencode` (`q=zlib%2F%2A`, a space as `+`); the key and the upstream request carry
//! the parameters the server reads, in a fixed order, each value decoded and encoded again, so
//! two spellings of one search are one entry.

/// `query` with only the parameters in `kept`, in that order, each once (its first value),
/// encoded again; `None` when it has none of them.
pub(crate) fn canonical(query: Option<&str>, kept: &[&str]) -> Option<String> {
    let pairs: Vec<(String, String)> = query
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(name), decode(value))
        })
        .collect();
    let mut out = String::new();
    for name in kept {
        let Some((_, value)) = pairs.iter().find(|(seen, _)| seen == name) else {
            continue;
        };
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(name);
        out.push('=');
        encode(value, &mut out);
    }
    (!out.is_empty()).then_some(out)
}

/// A form-encoded value decoded: `+` is a space, `%XX` a byte; a `%` not followed by two hex
/// digits stays. Bytes that are not UTF-8 are replaced.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        let hex = |at: usize| bytes.get(at).and_then(|&b| char::from(b).to_digit(16));
        match (byte, hex(at + 1), hex(at + 2)) {
            (b'+', ..) => out.push(b' '),
            (b'%', Some(high), Some(low)) => {
                out.push(u8::try_from(high << 4 | low).unwrap_or(b'?'));
                at += 2;
            }
            _ => out.push(byte),
        }
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Appends `value` percent-encoded: everything but RFC 3986's unreserved characters.
fn encode(value: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::canonical;

    #[test]
    fn a_search_is_spelled_one_way() {
        let kept = ["q", "ignorecase"];
        assert_eq!(
            canonical(Some("q=zlib%2F%2A"), &kept).as_deref(),
            Some("q=zlib%2F%2A")
        );
        // Unescaped, lowercase escapes, the parameters the other way round, others dropped.
        assert_eq!(
            canonical(Some("ignorecase=False&x=1&q=zlib/%2a"), &kept).as_deref(),
            Some("q=zlib%2F%2A&ignorecase=False")
        );
        // A space as `+` and as `%20` alike; a `+` of a version's build metadata kept apart.
        assert_eq!(
            canonical(Some("q=a+b"), &kept),
            canonical(Some("q=a%20b"), &kept)
        );
        assert_eq!(
            canonical(Some("q=v1%2Bbuild"), &kept).as_deref(),
            Some("q=v1%2Bbuild")
        );
        // The first of a repeated parameter; a stray `%` kept as itself.
        assert_eq!(canonical(Some("q=a&q=b&q"), &kept).as_deref(), Some("q=a"));
        assert_eq!(canonical(Some("q=%"), &kept).as_deref(), Some("q=%25"));
        assert_eq!(canonical(Some("q=%4"), &kept).as_deref(), Some("q=%254"));
        assert_eq!(canonical(Some("other=1"), &kept), None);
        assert_eq!(canonical(None, &kept), None);
        assert_eq!(canonical(Some("q="), &kept).as_deref(), Some("q="));
    }
}
