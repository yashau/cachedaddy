//! The few URL operations the protocol needs: absolute `http`/`https` URLs, as a feed's documents
//! give them, in the parts a cache link carries.

/// An absolute `http` or `https` URL.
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
    /// Without its `#`: a registration page inlined in its index is named
    /// `<index>#page/<lower>/<upper>`.
    pub(crate) fragment: Option<String>,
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
        let (text, fragment) = match text.split_once('#') {
            Some((url, fragment)) => (url, Some(fragment)),
            None => (text, None),
        };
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
        let valid = authority_ok(authority)
            && path_ok(path)
            && query.is_none_or(visible)
            && fragment.is_none_or(visible);
        valid.then(|| Self {
            scheme: scheme.to_owned(),
            authority: authority.to_owned(),
            path: path.to_owned(),
            query: query.map(str::to_owned),
            fragment: fragment.map(str::to_owned),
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

    /// The scheme and authority: what a request goes to.
    pub(crate) fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.authority)
    }

    /// The URL as text, without its fragment: what is fetched.
    pub(crate) fn as_string(&self) -> String {
        let mut url = format!("{}{}", self.origin(), self.path);
        if let Some(query) = &self.query {
            url.push('?');
            url.push_str(query);
        }
        url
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
        let url =
            Url::parse("https://Api.Example.org:8443/v3/a%20b/index.json?x=1#page/1/2").unwrap();
        assert_eq!(url.scheme, "https");
        assert_eq!(url.authority, "Api.Example.org:8443");
        assert_eq!(url.host(), "api.example.org");
        assert_eq!(url.origin(), "https://Api.Example.org:8443");
        assert_eq!(url.path, "/v3/a%20b/index.json");
        assert_eq!(url.query.as_deref(), Some("x=1"));
        assert_eq!(url.fragment.as_deref(), Some("page/1/2"));
        assert_eq!(
            url.as_string(),
            "https://Api.Example.org:8443/v3/a%20b/index.json?x=1"
        );
        assert_eq!(Url::parse("http://h").unwrap().path, "/");
        // A URI template from a service index keeps its braces.
        let template =
            Url::parse("https://api.nuget.org/v3-flatcontainer/{lower_id}/{lower_version}/readme")
                .unwrap();
        assert_eq!(
            template.path,
            "/v3-flatcontainer/{lower_id}/{lower_version}/readme"
        );
        for bad in [
            "ftp://h/x",
            "https:///x",
            "https://u:p@h/x",
            "https://[::1/x",
            "https://[::1]x/x",
            "https://[fe80::1%25eth0]/x",
            "https://h/a/../b",
            "https://h/a b",
            "https://h/a\\b",
            "https://h/a#b c",
            "relative/index.json",
            "",
        ] {
            assert_eq!(Url::parse(bad), None, "{bad}");
        }
    }
}
