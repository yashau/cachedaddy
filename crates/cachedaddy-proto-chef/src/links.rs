//! Pointing a Supermarket document's API links at the cache. Every document the API serves names
//! its links as absolute URLs: the universe's `location_path` and `download_url` of each version
//! (written with the default port, `https://supermarket.chef.io:443/api/v1`), a cookbook's
//! `latest_version` and `versions`, a version's `file` and `cookbook`. Each string value that is
//! a URL of the upstream's API is rewritten to the same path below the cache; every other byte,
//! the layout and the order of keys included, stays as upstream sent it.

use cachedaddy_api::links;

use crate::path::API;

/// The upstream's API, and where the cache serves it.
#[derive(Debug)]
pub(crate) struct Links {
    /// `<upstream>/api/v1`, matched in any spelling of the upstream's URL ([`links::below`]): the
    /// universe writes it with the scheme's default port (`https://host:443/api/v1`).
    upstream: String,
}

impl Links {
    /// The links of the Supermarket at `upstream` (checked: a scheme, a host, maybe a path).
    pub(crate) fn new(upstream: &str) -> Self {
        Self {
            upstream: format!("{upstream}{API}"),
        }
    }

    /// `link` below the cache at `base`, if it is a URL of the upstream's API.
    pub(crate) fn to_cache(&self, link: &str, base: &str) -> Option<String> {
        links::below(link, &self.upstream).map(|rest| format!("{base}{API}{rest}"))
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
/// a key) with what `replace` returns for it (`None` keeps it), every other byte kept
/// ([`links::rewrite_values`]).
///
/// # Errors
///
/// A message if the document is not JSON.
pub(crate) fn rewrite_values(
    document: &[u8],
    mut replace: impl FnMut(&str) -> Option<String>,
) -> Result<Vec<u8>, String> {
    links::rewrite_values(document, |_, value| replace(value))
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
