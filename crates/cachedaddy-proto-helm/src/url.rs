//! The few URL operations the protocol needs: absolute `http`/`https` URLs in the parts a cache
//! link carries, and a chart URL resolved against its repository.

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

/// Whether a path is one the cache will fetch: visible, from `/`, no `.` or `..` segment, no
/// `\`.
pub(crate) fn path_ok(path: &str) -> bool {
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
pub(crate) fn authority_ok(authority: &str) -> bool {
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
        && authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.:_".contains(&b))
}

impl Url {
    /// Parses an absolute `http` or `https` URL; `None` for anything the cache would not fetch.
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
        (authority_ok(authority) && path_ok(path) && query.is_none_or(visible)).then(|| Self {
            scheme: scheme.to_owned(),
            authority: authority.to_owned(),
            path: path.to_owned(),
            query: query.map(str::to_owned),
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

    /// A chart URL from an index, resolved against the repository at `self`: absolute as it
    /// is; `/<path>` on the repository's origin; anything else below the repository, as Helm
    /// resolves it (the repository URL with a `/` after it, RFC 3986 reference resolution), a
    /// leading `./` dropped. `None` for one the cache would not fetch.
    pub(crate) fn resolve(&self, reference: &str) -> Option<Self> {
        if reference.contains("://") {
            return Self::parse(reference);
        }
        if reference.starts_with("//") {
            return Self::parse(&format!("{}:{reference}", self.scheme));
        }
        let origin = format!("{}://{}", self.scheme, self.authority);
        if reference.starts_with('/') {
            return Self::parse(&format!("{origin}{reference}"));
        }
        let mut reference = reference;
        while let Some(rest) = reference.strip_prefix("./") {
            reference = rest;
        }
        let directory = self.path.trim_end_matches('/');
        Self::parse(&format!("{origin}{directory}/{reference}"))
    }
}

#[cfg(test)]
mod tests {
    use super::Url;

    #[test]
    fn parses_what_the_cache_fetches_and_refuses_the_rest() {
        let url = Url::parse("https://Charts.Example.org:8443/a/b%20c.tgz?x=1#f").unwrap();
        assert_eq!(url.scheme, "https");
        assert_eq!(url.authority, "Charts.Example.org:8443");
        assert_eq!(url.host(), "charts.example.org");
        assert_eq!(url.path, "/a/b%20c.tgz");
        assert_eq!(url.query.as_deref(), Some("x=1"));
        assert_eq!(
            url.as_string(),
            "https://Charts.Example.org:8443/a/b%20c.tgz?x=1"
        );
        assert_eq!(Url::parse("http://h").unwrap().path, "/");
        for bad in [
            "ftp://h/x",
            "https:///x",
            "https://u:p@h/x",
            "https://[::1/x",
            "https://[::1]x/x",
            "https://[::1]:/x",
            "https://[fe80::1%25eth0]/x",
            "https://[charts.example.org]/x",
            "https://h/a/../b",
            "https://h/a b",
            "https://h/a\\b",
            "relative/x.tgz",
        ] {
            assert_eq!(Url::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_ipv6_repository_is_fetched_by_its_literal() {
        let url = Url::parse("http://[2001:db8::5]:8080/charts").unwrap();
        assert_eq!(url.authority, "[2001:db8::5]:8080");
        assert_eq!(url.host(), "[2001:db8::5]");
        assert_eq!(
            url.resolve("a-1.tgz").map(|url| url.as_string()).as_deref(),
            Some("http://[2001:db8::5]:8080/charts/a-1.tgz")
        );
        assert_eq!(
            Url::parse("https://[2001:db8::5]/x").unwrap().host(),
            "[2001:db8::5]"
        );
    }

    #[test]
    fn resolves_chart_urls_as_helm_does() {
        let repo = Url::parse("https://charts.example.org/stable").unwrap();
        let resolved = |reference: &str| repo.resolve(reference).map(|url| url.as_string());
        assert_eq!(
            resolved("charts/cert-manager-v1.21.3.tgz").as_deref(),
            Some("https://charts.example.org/stable/charts/cert-manager-v1.21.3.tgz")
        );
        assert_eq!(
            resolved("./alpine-0.1.2.tgz").as_deref(),
            Some("https://charts.example.org/stable/alpine-0.1.2.tgz")
        );
        assert_eq!(
            resolved("/other/alpine-0.1.2.tgz").as_deref(),
            Some("https://charts.example.org/other/alpine-0.1.2.tgz")
        );
        assert_eq!(
            resolved("//cdn.example.net/alpine-0.1.2.tgz").as_deref(),
            Some("https://cdn.example.net/alpine-0.1.2.tgz")
        );
        assert_eq!(
            resolved("https://github.com/o/r/releases/download/a-1/a-1.tgz").as_deref(),
            Some("https://github.com/o/r/releases/download/a-1/a-1.tgz")
        );
        assert_eq!(resolved("../up.tgz"), None);
        let root = Url::parse("https://charts.example.org/").unwrap();
        assert_eq!(
            root.resolve("a-1.tgz")
                .map(|url| url.as_string())
                .as_deref(),
            Some("https://charts.example.org/a-1.tgz")
        );
    }
}
