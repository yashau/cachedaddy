//! Pointing the links in an upstream's JSON documents at the cache: whether a URL is below an
//! upstream's base URL however the document spells it ([`below`]), and a JSON document's string
//! values replaced in place, every other byte (the layout, the order of keys, numbers as written)
//! kept as upstream sent it ([`rewrite_values`], and [`rewrite_links`] for the common case of
//! every URL below one base moved below the cache).
//!
//! For a protocol whose documents name the upstream absolutely in string values, wherever they
//! are. A protocol that rewrites values at known paths of a document, or builds its links from
//! other members, keeps its own walk.

use std::borrow::Cow;

use serde::de::IgnoredAny;

/// What of `url` follows `base` when `url` is at or below it: `""` for the base itself, else the
/// rest of its path, its query or its fragment (starting with `/`, `?` or `#`). `None` for a URL
/// elsewhere, including a longer host or a longer last segment of the base's path
/// (`https://host/api/v10` is not below `https://host/api/v1`).
///
/// `base` is an absolute URL without query or fragment; a trailing `/` is ignored. The scheme and
/// host are compared ignoring case and the path exactly. A port equal to the scheme's default
/// (`:443` for `https`, `:80` for `http`) is the same as none, on either side, as RFC 3986
/// section 6.2.3 says; some servers write it into their links.
#[must_use]
pub fn below<'a>(url: &'a str, base: &str) -> Option<&'a str> {
    let base = Parts::of(base.trim_end_matches('/'))?;
    let link = Parts::of(url)?;
    if !link.scheme.eq_ignore_ascii_case(base.scheme)
        || !link.host.eq_ignore_ascii_case(base.host)
        || !link.same_port(&base)
    {
        return None;
    }
    let rest = link.rest.strip_prefix(base.rest)?;
    (rest.is_empty() || rest.starts_with(['/', '?', '#'])).then_some(rest)
}

/// `url` named below `cache` (the cache's URL for the upstream, without a trailing `/`) when it
/// is below `upstream` ([`below`]).
#[must_use]
pub fn moved(url: &str, upstream: &str, cache: &str) -> Option<String> {
    below(url, upstream).map(|rest| format!("{cache}{rest}"))
}

/// `document` with every string value that is a URL below `upstream` named below `cache`
/// ([`moved`]); every other byte kept.
///
/// # Errors
///
/// A message if the document is not JSON.
pub fn rewrite_links(document: &[u8], upstream: &str, cache: &str) -> Result<Vec<u8>, String> {
    rewrite_values(document, |_, value| moved(value, upstream, cache))
}

/// Replaces each string value of `document` (an object member's value or an array's item, never
/// a key) with what `replace` returns for it (`None` keeps it). `replace` gets the member's key
/// when the string is an object member's value, `None` for an array's item or the document
/// itself, and the string, both unescaped. A replacement is written as JSON writes it; every
/// byte outside the replaced strings is kept.
///
/// # Errors
///
/// A message if the document is not JSON.
pub fn rewrite_values(
    document: &[u8],
    mut replace: impl FnMut(Option<&str>, &str) -> Option<String>,
) -> Result<Vec<u8>, String> {
    // Checked whole first (JSON is UTF-8, RFC 8259 section 8.1, which serde_json does not check
    // in strings it skips), so the scan below can trust the grammar: outside a string, a `"`
    // opens one.
    let text = std::str::from_utf8(document).map_err(|error| error.to_string())?;
    serde_json::from_str::<IgnoredAny>(text).map_err(|error| error.to_string())?;
    let mut out = Vec::with_capacity(document.len());
    let mut copied = 0;
    let mut at = 0;
    // The key whose value is the string starting at this offset.
    let mut member: Option<(usize, Cow<'_, str>)> = None;
    while let Some(offset) = document[at..].iter().position(|&byte| byte == b'"') {
        let start = at + offset;
        let mut end = start + 1;
        while document[end] != b'"' {
            end += if document[end] == b'\\' { 2 } else { 1 };
        }
        end += 1;
        at = end;
        let token = &text[start..end];
        // A key is followed by `:`, then its value.
        let mut after = (end..document.len()).filter(|&i| !document[i].is_ascii_whitespace());
        if after.next().is_some_and(|colon| document[colon] == b':') {
            member = match after.next() {
                Some(value) if document[value] == b'"' => Some((value, unescape(token)?)),
                _ => None,
            };
            continue;
        }
        let key = match member.take() {
            Some((value, key)) if value == start => Some(key),
            _ => None,
        };
        if let Some(new) = replace(key.as_deref(), &unescape(token)?) {
            out.extend_from_slice(&document[copied..start]);
            out.extend_from_slice(
                serde_json::to_string(&new)
                    .map_err(|error| error.to_string())?
                    .as_bytes(),
            );
            copied = end;
        }
    }
    out.extend_from_slice(&document[copied..]);
    Ok(out)
}

/// A JSON string token (quotes included) as the text it stands for.
fn unescape(token: &str) -> Result<Cow<'_, str>, String> {
    if token.contains('\\') {
        serde_json::from_str::<String>(token)
            .map(Cow::Owned)
            .map_err(|error| error.to_string())
    } else {
        Ok(Cow::Borrowed(&token[1..token.len() - 1]))
    }
}

/// An absolute URL cut where [`below`] compares it.
struct Parts<'a> {
    scheme: &'a str,
    host: &'a str,
    /// The port as written after the host, if any (maybe empty: `host:`).
    port: Option<&'a str>,
    /// Everything after the authority: the path, query and fragment.
    rest: &'a str,
}

impl<'a> Parts<'a> {
    fn of(url: &'a str) -> Option<Self> {
        let (scheme, after) = url.split_once("://")?;
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let (authority, rest) = after.split_at(end);
        // A port after the host, not a colon of an IPv6 literal.
        let tail = authority.rfind(']').map_or(0, |close| close + 1);
        let (host, port) = match authority[tail..].rfind(':') {
            Some(colon) => (
                &authority[..tail + colon],
                Some(&authority[tail + colon + 1..]),
            ),
            None => (authority, None),
        };
        Some(Self {
            scheme,
            host,
            port,
            rest,
        })
    }

    /// The port, the scheme's default when none is written (or an empty one); `None` for one
    /// that is not a number, or none at all for a scheme without a default.
    fn port(&self) -> Option<u16> {
        match self.port {
            Some(port) if !port.is_empty() => port.parse().ok(),
            _ if self.scheme.eq_ignore_ascii_case("https") => Some(443),
            _ if self.scheme.eq_ignore_ascii_case("http") => Some(80),
            _ => None,
        }
    }

    /// Whether both name the same port: the same number, or the same text when either is not
    /// one.
    fn same_port(&self, other: &Self) -> bool {
        match (self.port(), other.port()) {
            (Some(one), Some(two)) => one == two,
            _ => self.port == other.port,
        }
    }
}

#[cfg(test)]
mod tests;
