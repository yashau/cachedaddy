//! Pointing a Supermarket document's API links at the cache. Every document the API serves names
//! its links as absolute URLs: the universe's `location_path` and `download_url` of each version
//! (written with the default port, `https://supermarket.chef.io:443/api/v1`), a cookbook's
//! `latest_version` and `versions`, a version's `file` and `cookbook`. Each string value that is
//! a URL of the upstream's API is rewritten to the same path below the cache; every other byte,
//! the layout and the order of keys included, stays as upstream sent it.

use serde::de::IgnoredAny;

use crate::path::API;

/// The upstream's API as its documents may spell it, and where the cache serves it.
#[derive(Debug)]
pub(crate) struct Links {
    /// `<upstream>/api/v1`, as configured and with the scheme's default port written out
    /// (`https://host:443/api/v1`), as the universe writes it.
    upstream: [String; 2],
}

impl Links {
    /// The links of the Supermarket at `upstream` (checked: a scheme, a host, maybe a path).
    pub(crate) fn new(upstream: &str) -> Self {
        let (scheme, rest) = upstream.split_once("://").unwrap_or(("https", upstream));
        let (authority, path) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
        // A port after the host, not a colon of an IPv6 literal.
        let with_port = if authority
            .rsplit(']')
            .next()
            .is_some_and(|tail| tail.contains(':'))
        {
            upstream.to_owned()
        } else {
            let port = if scheme.eq_ignore_ascii_case("http") {
                80
            } else {
                443
            };
            format!("{scheme}://{authority}:{port}{path}")
        };
        Self {
            upstream: [format!("{upstream}{API}"), format!("{with_port}{API}")],
        }
    }

    /// `link` below the cache at `base`, if it is a URL of the upstream's API.
    pub(crate) fn to_cache(&self, link: &str, base: &str) -> Option<String> {
        self.upstream.iter().find_map(|api| {
            let rest = link.strip_prefix(api.as_str())?;
            (rest.is_empty() || rest.starts_with('/')).then(|| format!("{base}{API}{rest}"))
        })
    }

    /// `document` with every string value that is a URL of the upstream's API pointed at the
    /// cache at `base`.
    ///
    /// # Errors
    ///
    /// A message if the document is not JSON.
    pub(crate) fn rewrite(&self, document: &[u8], base: &str) -> Result<Vec<u8>, String> {
        rewrite_values(document, |text| self.to_cache(text, base))
    }
}

/// Replaces each string value of `document` (an object member's value or an array's item, never
/// a key) with what `replace` returns for it (`None` keeps it).
///
/// # Errors
///
/// A message if the document is not JSON.
pub(crate) fn rewrite_values(
    document: &[u8],
    mut replace: impl FnMut(&str) -> Option<String>,
) -> Result<Vec<u8>, String> {
    // Checked whole first (JSON is UTF-8, RFC 8259 section 8.1, which serde_json does not check
    // in strings it skips), so the scan below can trust the grammar: outside a string, a `"`
    // opens one.
    let text = std::str::from_utf8(document).map_err(|error| error.to_string())?;
    serde_json::from_str::<IgnoredAny>(text).map_err(|error| error.to_string())?;
    let mut out = Vec::with_capacity(document.len());
    let mut copied = 0;
    let mut at = 0;
    while let Some(offset) = document[at..].iter().position(|&byte| byte == b'"') {
        let start = at + offset;
        let mut end = start + 1;
        while document[end] != b'"' {
            end += if document[end] == b'\\' { 2 } else { 1 };
        }
        end += 1;
        at = end;
        // A key is followed by `:`.
        let next = document[end..]
            .iter()
            .find(|byte| !byte.is_ascii_whitespace());
        if next == Some(&b':') {
            continue;
        }
        let token = &text[start..end];
        let value = if token.contains('\\') {
            serde_json::from_str::<String>(token).map_err(|error| error.to_string())?
        } else {
            token[1..token.len() - 1].to_owned()
        };
        if let Some(new) = replace(&value) {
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

#[cfg(test)]
mod tests {
    use super::{Links, rewrite_values};

    const BASE: &str = "http://cache.test/chef";

    #[test]
    fn the_api_in_either_spelling_moves_to_the_cache_and_nothing_else_does() {
        let links = Links::new("https://supermarket.chef.io");
        for (link, moved) in [
            (
                "https://supermarket.chef.io:443/api/v1",
                Some("http://cache.test/chef/api/v1"),
            ),
            (
                "https://supermarket.chef.io/api/v1/cookbooks/apt/versions/1.0.0/download",
                Some("http://cache.test/chef/api/v1/cookbooks/apt/versions/1.0.0/download"),
            ),
            (
                "https://supermarket.chef.io:443/api/v1/cookbooks/apt",
                Some("http://cache.test/chef/api/v1/cookbooks/apt"),
            ),
            // Not the API: the web pages, another host, a longer path or host.
            ("https://supermarket.chef.io/cookbooks/apt", None),
            ("https://supermarket.chef.io/api/v10", None),
            ("https://supermarket.chef.io.example.org/api/v1", None),
            ("https://github.com/sous-chefs/apt", None),
            ("http://supermarket.chef.io/api/v1", None),
        ] {
            assert_eq!(links.to_cache(link, BASE).as_deref(), moved, "{link}");
        }
    }

    #[test]
    fn a_port_or_a_path_of_the_upstream_is_kept() {
        let links = Links::new("http://market.example.org/sm");
        assert_eq!(
            links
                .to_cache("http://market.example.org:80/sm/api/v1/cookbooks/x", BASE)
                .as_deref(),
            Some("http://cache.test/chef/api/v1/cookbooks/x")
        );
        let links = Links::new("https://market.example.org:8443");
        assert_eq!(
            links
                .to_cache("https://market.example.org:8443/api/v1", BASE)
                .as_deref(),
            Some("http://cache.test/chef/api/v1")
        );
        assert_eq!(
            links.to_cache("https://market.example.org/api/v1", BASE),
            None
        );
        let links = Links::new("https://[2001:db8::1]");
        assert_eq!(
            links
                .to_cache("https://[2001:db8::1]:443/api/v1", BASE)
                .as_deref(),
            Some("http://cache.test/chef/api/v1")
        );
    }

    fn upper(text: &str) -> Option<String> {
        text.starts_with('x').then(|| text.to_uppercase())
    }

    #[test]
    fn only_values_change_and_every_other_byte_stays() {
        let document = br#"{ "x1" : "x2", "a": ["x3", 1, "y", {"x4" :"x5"}], "n": null }"#;
        assert_eq!(
            String::from_utf8(rewrite_values(document, upper).unwrap()).unwrap(),
            r#"{ "x1" : "X2", "a": ["X3", 1, "y", {"x4" :"X5"}], "n": null }"#
        );
        // A bare string is a value.
        assert_eq!(rewrite_values(br#""x""#, upper).unwrap(), br#""X""#);
    }

    #[test]
    fn escapes_are_read_and_written_as_json() {
        let document = br#"{"k":"x\"q&\\","l":"x\/"}"#;
        assert_eq!(
            String::from_utf8(rewrite_values(document, upper).unwrap()).unwrap(),
            r#"{"k":"X\"Q&\\","l":"X/"}"#
        );
        // A key ending in an escaped backslash is still a key.
        let document = br#"{"x\\":"x"}"#;
        assert_eq!(rewrite_values(document, upper).unwrap(), br#"{"x\\":"X"}"#);
    }

    #[test]
    fn what_is_not_json_is_refused() {
        for document in [&b"{\"a\":"[..], b"<html>", b"\"x", b"{\"a\":\"\xff\"}"] {
            assert!(rewrite_values(document, upper).is_err(), "{document:?}");
        }
    }
}
