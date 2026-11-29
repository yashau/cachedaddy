//! The few URL operations the rewrite needs: parsing an absolute `http` or `https` URL and
//! resolving a reference against a page's URL (RFC 3986, section 5.2), as a client would resolve
//! the links of a page it fetched from upstream.

/// An absolute `http` or `https` URL without a fragment. The scheme and the authority are
/// lowercase; the path and the query are kept as written (percent-encoding included), except that
/// dot segments are removed from the path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Url {
    /// `http` or `https`.
    pub(crate) scheme: String,
    /// The host and optional port, lowercase, no user information.
    pub(crate) authority: String,
    /// Starts with `/`.
    pub(crate) path: String,
    /// Without its `?`.
    pub(crate) query: Option<String>,
}

impl Url {
    /// Parses an absolute `http` or `https` URL, or `None` for anything else (another scheme, no
    /// host, user information in the authority, a fragment).
    pub(crate) fn parse(text: &str) -> Option<Self> {
        if text.contains('#') {
            return None;
        }
        let (scheme, rest) = text.split_once(':')?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return None;
        }
        let rest = rest.strip_prefix("//")?;
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let authority = authority(&rest[..end])?;
        let (path, query) = split_query(&rest[end..]);
        let path = if path.is_empty() {
            "/".to_owned()
        } else {
            remove_dot_segments(path)
        };
        Some(Self {
            scheme,
            authority,
            path,
            query: query.map(str::to_owned),
        })
    }

    /// `scheme://authority`.
    pub(crate) fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.authority)
    }

    /// The path and the query, as sent in a request line.
    pub(crate) fn target(&self) -> String {
        match &self.query {
            Some(query) => format!("{}?{query}", self.path),
            None => self.path.clone(),
        }
    }

    /// The whole URL.
    pub(crate) fn as_string(&self) -> String {
        format!("{}{}", self.origin(), self.target())
    }

    /// Resolves `reference` (a link's `href` or a JSON `url`) against this URL: the absolute URL
    /// it names and its fragment as written (without the `#`). `None` when it names something
    /// that is not an `http` or `https` URL this module can handle.
    pub(crate) fn resolve<'r>(&self, reference: &'r str) -> Option<(Self, Option<&'r str>)> {
        let reference = reference.trim_matches(|c: char| c.is_ascii_whitespace());
        let (reference, fragment) = match reference.split_once('#') {
            Some((reference, fragment)) => (reference, Some(fragment)),
            None => (reference, None),
        };
        let resolved = if has_scheme(reference) {
            Self::parse(reference)?
        } else if let Some(rest) = reference.strip_prefix("//") {
            Self::parse(&format!("{}://{rest}", self.scheme))?
        } else {
            let (path, query) = split_query(reference);
            let (path, query) = if path.is_empty() {
                (self.path.clone(), query.or(self.query.as_deref()))
            } else if path.starts_with('/') {
                (remove_dot_segments(path), query)
            } else {
                // Merge: the base's path up to its last `/`, then the reference.
                let directory = &self.path[..=self.path.rfind('/').unwrap_or(0)];
                (remove_dot_segments(&format!("{directory}{path}")), query)
            };
            Self {
                scheme: self.scheme.clone(),
                authority: self.authority.clone(),
                path,
                query: query.map(str::to_owned),
            }
        };
        Some((resolved, fragment))
    }
}

/// A reference starts with a scheme when a `:` comes before any `/`, `?` or `#` and what comes
/// before it is a scheme name (RFC 3986, section 3.1).
fn has_scheme(reference: &str) -> bool {
    let Some(colon) = reference.find(':') else {
        return false;
    };
    let scheme = &reference[..colon];
    scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// An authority: a host and optional port, lowercased; `None` if it is empty, holds user
/// information, or holds a character no host or port has.
fn authority(text: &str) -> Option<String> {
    let valid = !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    valid.then(|| text.to_ascii_lowercase())
}

fn split_query(text: &str) -> (&str, Option<&str>) {
    match text.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (text, None),
    }
}

/// RFC 3986, section 5.2.4, on a path; the result starts with `/`.
fn remove_dot_segments(path: &str) -> String {
    let mut output: Vec<&str> = Vec::new();
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let last = segments.len() - 1;
    let mut trailing = false;
    for (i, segment) in segments.into_iter().enumerate() {
        match segment {
            "." => trailing = i == last,
            ".." => {
                output.pop();
                trailing = i == last;
            }
            _ => {
                output.push(segment);
                trailing = false;
            }
        }
    }
    let mut normal = String::with_capacity(path.len() + 1);
    for segment in &output {
        normal.push('/');
        normal.push_str(segment);
    }
    if trailing || normal.is_empty() {
        normal.push('/');
    }
    normal
}

#[cfg(test)]
mod tests {
    use super::Url;

    fn base() -> Url {
        Url::parse("https://Index.Example.org/simple/torch/").unwrap()
    }

    fn resolve(reference: &str) -> (String, Option<&str>) {
        let (url, fragment) = base().resolve(reference).unwrap();
        (url.as_string(), fragment)
    }

    #[test]
    fn parses_http_and_https_only() {
        let url = base();
        assert_eq!(url.scheme, "https");
        assert_eq!(url.authority, "index.example.org");
        assert_eq!(url.path, "/simple/torch/");
        assert_eq!(
            Url::parse("http://h:8080").unwrap().as_string(),
            "http://h:8080/"
        );
        for bad in [
            "ftp://h/x",
            "https:/h/x",
            "https://",
            "https://user@h/x",
            "https://h/x#f",
            "h/x",
        ] {
            assert!(Url::parse(bad).is_none(), "{bad} was parsed");
        }
    }

    #[test]
    fn resolves_every_kind_of_reference() {
        assert_eq!(
            resolve("https://files.example.org/a/b.whl#sha256=00"),
            (
                "https://files.example.org/a/b.whl".to_owned(),
                Some("sha256=00")
            )
        );
        assert_eq!(
            resolve("//cdn.example.org/x.whl").0,
            "https://cdn.example.org/x.whl"
        );
        assert_eq!(
            resolve("/whl/cpu/torch-2.5.1%2Bcpu.whl").0,
            "https://index.example.org/whl/cpu/torch-2.5.1%2Bcpu.whl"
        );
        assert_eq!(
            resolve("torch-1.whl#md5=1").0,
            "https://index.example.org/simple/torch/torch-1.whl"
        );
        assert_eq!(
            resolve("../../packages/t.whl?x=1").0,
            "https://index.example.org/packages/t.whl?x=1"
        );
        assert_eq!(
            resolve("certifi/").0,
            "https://index.example.org/simple/torch/certifi/"
        );
        assert_eq!(
            resolve("  x.whl\n").0,
            "https://index.example.org/simple/torch/x.whl"
        );
        assert_eq!(resolve("").0, "https://index.example.org/simple/torch/");
        assert_eq!(resolve("./").0, "https://index.example.org/simple/torch/");
        assert_eq!(resolve("..").0, "https://index.example.org/simple/");
    }

    #[test]
    fn unresolvable_references_are_none() {
        for reference in ["mailto:a@example.org", "javascript:x", "https://u:p@h/x"] {
            assert!(base().resolve(reference).is_none(), "{reference}");
        }
    }
}
