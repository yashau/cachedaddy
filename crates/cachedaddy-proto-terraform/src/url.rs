//! The few URL operations the protocol needs: an absolute `http` or `https` URL in parts, and a
//! reference resolved against one (RFC 3986 section 5), as the clients resolve a registry's
//! relative `download_url` and a module location starting with `/`, `./` or `../`.

use std::fmt::Write as _;

/// An absolute `http` or `https` URL, its fragment dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Url {
    /// `http` or `https`.
    pub(crate) scheme: String,
    /// The host and an optional port, as written.
    pub(crate) authority: String,
    /// From its `/`; at least `/`.
    pub(crate) path: String,
    /// Without its `?`.
    pub(crate) query: Option<String>,
}

/// Whether every byte of a URL part may travel as it is in a request target: visible ASCII, not
/// `#`.
pub(crate) fn visible(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
}

/// `text`, a path or (with `query`) a query, with every byte RFC 3986 does not allow there
/// percent-encoded, as a client's URL library sends it: a document may name a URL with a
/// backtick or a `|`, which no request target may hold. `None` for a `%` that starts no
/// escape, which that library refuses.
pub(crate) fn escaped(text: &str, query: bool) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    for (at, &byte) in bytes.iter().enumerate() {
        if byte == b'%' {
            let escape = bytes.get(at + 1..at + 3)?;
            if !escape.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            out.push('%');
        } else if byte.is_ascii_alphanumeric()
            || b"-._~!$&'()*+,;=:@/".contains(&byte)
            || (query && byte == b'?')
        {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    Some(out)
}

/// Whether a path is one the cache will fetch: visible, from `/`, no `.` or `..` segment, no
/// `\`.
fn path_ok(path: &str) -> bool {
    path.starts_with('/')
        && visible(path)
        && !path.contains('\\')
        && path[1..]
            .split('/')
            .all(|segment| segment != "." && segment != "..")
}

/// Whether an authority is a host and an optional port: a name (letters, digits, `-`, `.`,
/// `_`), or an IPv6 literal in brackets (`[2001:db8::1]`, which a cache link carries as it is);
/// no credentials.
fn authority_ok(authority: &str) -> bool {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((address, port)) = rest.split_once(']') else {
            return false;
        };
        return address.parse::<std::net::Ipv6Addr>().is_ok()
            && (port.is_empty()
                || port.strip_prefix(':').is_some_and(|port| {
                    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
                }));
    }
    !authority.is_empty()
        && !authority.starts_with([':', '.'])
        && authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.:_".contains(&b))
}

/// `path` without its `.` and `..` segments (RFC 3986 5.2.4); `None` when a `..` would climb
/// above the root.
fn remove_dots(path: &str) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    let segments: Vec<&str> = path[1..].split('/').collect();
    let last = segments.len() - 1;
    for (i, segment) in segments.iter().enumerate() {
        match *segment {
            "." => {
                if i == last {
                    out.push("");
                }
            }
            ".." => {
                out.pop()?;
                if i == last {
                    out.push("");
                }
            }
            other => out.push(other),
        }
    }
    Some(format!("/{}", out.join("/")))
}

impl Url {
    /// Parses an absolute `http` or `https` URL, its path and query percent-encoded where a
    /// request target needs it ([`escaped`]); `None` for anything the cache would not fetch.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let text = text.split_once('#').map_or(text, |(url, _)| url);
        let (scheme, rest) = text.split_once("://")?;
        if scheme != "https" && scheme != "http" {
            return None;
        }
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, rest) = rest.split_at(end);
        let (path, query) = match rest.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (rest, None),
        };
        let path = if path.is_empty() { "/" } else { path };
        if !(authority_ok(authority) && path_ok(path) && query.is_none_or(visible)) {
            return None;
        }
        Some(Self {
            scheme: scheme.to_owned(),
            authority: authority.to_owned(),
            path: escaped(path, false)?,
            query: match query {
                Some(query) => Some(escaped(query, true)?),
                None => None,
            },
        })
    }

    /// The host, lowercase, without its port.
    pub(crate) fn host(&self) -> String {
        let authority = self.authority.as_str();
        authority
            .rsplit_once(':')
            .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
            .map_or(authority, |(host, _)| host)
            .to_ascii_lowercase()
    }

    /// The URL as text.
    pub(crate) fn as_string(&self) -> String {
        let mut url = format!("{}://{}{}", self.scheme, self.authority, self.path);
        if let Some(query) = &self.query {
            url.push('?');
            url.push_str(query);
        }
        url
    }

    /// `reference` resolved against this URL (RFC 3986 5.2.2): absolute as it is, `//host...`
    /// on this scheme, `/path` on this origin, `?query` on this path, anything else against
    /// this path's directory, dot segments removed. `None` for one the cache would not fetch.
    pub(crate) fn resolve(&self, reference: &str) -> Option<Self> {
        let reference = reference.split_once('#').map_or(reference, |(r, _)| r);
        if reference.contains("://") {
            return Self::parse(reference);
        }
        if reference.starts_with("//") {
            return Self::parse(&format!("{}:{reference}", self.scheme));
        }
        let (path, query) = match reference.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (reference, None),
        };
        // A scheme of another kind (`mailto:`), or a colon in a first segment: not a path.
        if path
            .split('/')
            .next()
            .is_some_and(|first| first.contains(':'))
        {
            return None;
        }
        let merged = if path.is_empty() {
            self.path.clone()
        } else if path.starts_with('/') {
            path.to_owned()
        } else {
            let directory = &self.path[..=self.path.rfind('/')?];
            format!("{directory}{path}")
        };
        let query = match (path.is_empty(), query) {
            (_, Some(query)) => Some(query.to_owned()),
            (true, None) => self.query.clone(),
            (false, None) => None,
        };
        let resolved = Self {
            scheme: self.scheme.clone(),
            authority: self.authority.clone(),
            path: remove_dots(&merged)?,
            query,
        };
        Self::parse(&resolved.as_string())
    }
}

#[cfg(test)]
mod tests {
    use super::Url;

    #[test]
    fn an_ipv6_literal_is_fetched_by_its_literal() {
        let url = Url::parse("http://[2001:db8::5]:8080/v3/index.json").unwrap();
        assert_eq!(url.authority, "[2001:db8::5]:8080");
        assert_eq!(url.host(), "[2001:db8::5]");
        assert_eq!(
            Url::parse("https://[2001:db8::5]/x").unwrap().host(),
            "[2001:db8::5]"
        );
    }

    #[test]
    fn parses_what_the_cache_fetches_and_refuses_the_rest() {
        let url = Url::parse("https://Registry.Example.org:8443/a/b%20c.zip?x=1#f").unwrap();
        assert_eq!(url.scheme, "https");
        assert_eq!(url.authority, "Registry.Example.org:8443");
        assert_eq!(url.host(), "registry.example.org");
        assert_eq!(url.path, "/a/b%20c.zip");
        assert_eq!(url.query.as_deref(), Some("x=1"));
        assert_eq!(
            url.as_string(),
            "https://Registry.Example.org:8443/a/b%20c.zip?x=1"
        );
        assert_eq!(Url::parse("http://h").unwrap().path, "/");
        for bad in [
            "ftp://h/x",
            "https:///x",
            "https://:443/x",
            "https://u:p@h/x",
            "https://[::1/x",
            "https://[::1]x/x",
            "https://[fe80::1%25eth0]/x",
            "https://h/a/../b",
            "https://h/a b",
            "https://h/a\\b",
            "relative/x.zip",
        ] {
            assert_eq!(Url::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn resolves_references_as_rfc_3986_does() {
        let base =
            Url::parse("https://registry.example.org/v1/modules/a/b/c/1.0.0/download?x=1").unwrap();
        let resolved = |reference: &str| base.resolve(reference).map(|url| url.as_string());
        for (reference, expected) in [
            (
                "./b.tar.gz",
                "https://registry.example.org/v1/modules/a/b/c/1.0.0/b.tar.gz",
            ),
            (
                "../../2.0.0/x.zip?archive=zip",
                "https://registry.example.org/v1/modules/a/b/2.0.0/x.zip?archive=zip",
            ),
            ("/files/x.tgz", "https://registry.example.org/files/x.tgz"),
            (
                "x.tgz",
                "https://registry.example.org/v1/modules/a/b/c/1.0.0/x.tgz",
            ),
            ("//cdn.example.net/x.tgz", "https://cdn.example.net/x.tgz"),
            ("https://other.example.net/x", "https://other.example.net/x"),
            (
                "?y=2",
                "https://registry.example.org/v1/modules/a/b/c/1.0.0/download?y=2",
            ),
            (
                "",
                "https://registry.example.org/v1/modules/a/b/c/1.0.0/download?x=1",
            ),
            ("../", "https://registry.example.org/v1/modules/a/b/c/"),
        ] {
            assert_eq!(
                resolved(reference).as_deref(),
                Some(expected),
                "{reference}"
            );
        }
        for bad in ["../../../../../../../x", "mailto:a@b", "a b"] {
            assert_eq!(resolved(bad), None, "{bad}");
        }
    }
}
