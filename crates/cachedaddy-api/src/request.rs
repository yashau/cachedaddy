//! A client request as the core hands it to plugins.

use bytes::Bytes;

/// The request methods a cache serves. The core answers any other method with 405 before a
/// plugin sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    /// `GET`.
    Get,
    /// `HEAD`.
    Head,
    /// `POST`: pass-through calls and the Actions cache API.
    Post,
    /// `PUT`: Actions cache uploads.
    Put,
}

/// HTTP header fields in order. Names are stored lowercase and compared without case; values are
/// text (the core drops a field whose value is not UTF-8).
///
/// Every name and value is in one string, one after another, with where each ends: a request's
/// fields are two allocations, not two per field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers {
    text: String,
    /// Per field, where its name ends and where its value ends in `text`; the next starts there.
    ends: Vec<(usize, usize)>,
}

impl Headers {
    /// No fields.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            text: String::new(),
            ends: Vec::new(),
        }
    }

    /// No fields, with room for `fields` of `bytes` in all (names and values).
    #[must_use]
    pub fn with_capacity(fields: usize, bytes: usize) -> Self {
        Self {
            text: String::with_capacity(bytes),
            ends: Vec::with_capacity(fields),
        }
    }

    /// Adds a field, keeping any already present under the same name.
    pub fn append(&mut self, name: &str, value: impl AsRef<str>) {
        let start = self.text.len();
        self.text.push_str(name);
        self.text[start..].make_ascii_lowercase();
        let name_end = self.text.len();
        self.text.push_str(value.as_ref());
        self.ends.push((name_end, self.text.len()));
    }

    /// The first value of `name`, compared without case.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.iter()
            .find(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    /// Every field in order, names lowercase.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        let mut start = 0;
        self.ends.iter().map(move |&(name_end, value_end)| {
            let field = (&self.text[start..name_end], &self.text[name_end..value_end]);
            start = value_end;
            field
        })
    }
}

/// A client request after routing: what protocol plugins see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The method.
    pub method: Method,
    /// The path below the cache's path prefix, starting with `/`, percent-encoding kept.
    pub path: String,
    /// The query string without its `?`, if there was one.
    pub query: Option<String>,
    /// The client's header fields.
    pub headers: Headers,
    /// The cache's URL as this client reached it (scheme, host, port and path prefix, no
    /// trailing `/`), for documents that must name the cache. It follows the alias the client
    /// used.
    pub base_url: String,
    /// The request body, read whole: git's `upload-pack` negotiation and the Actions cache API
    /// classify by it. The core reads at most the cache's `max_request_body` and answers 413 past
    /// it, so this is always small. Empty when the request has none. The core reads the body
    /// only once the request is admitted (allowlists and auth schemes).
    pub body: Bytes,
}

#[cfg(test)]
mod tests {
    use super::Headers;

    #[test]
    fn header_names_compare_without_case() {
        let mut headers = Headers::new();
        headers.append("ETag", "\"a\"");
        headers.append("etag", "\"b\"");
        assert_eq!(headers.get("ETAG"), Some("\"a\""));
        assert_eq!(headers.iter().next(), Some(("etag", "\"a\"")));
        assert_eq!(headers.get("last-modified"), None);
    }

    #[test]
    fn fields_keep_their_order_and_bounds() {
        let fields = [
            ("Host", "example.org"),
            ("x-empty", ""),
            ("Accept", "text/plain"),
            ("accept", "*/*"),
            ("x-text", "caf\u{e9}"),
        ];
        let mut sized = Headers::with_capacity(2, 4);
        let mut grown = Headers::new();
        for (name, value) in fields {
            sized.append(name, value);
            grown.append(name, value);
        }
        assert_eq!(sized, grown);
        assert_eq!(
            sized.iter().collect::<Vec<_>>(),
            [
                ("host", "example.org"),
                ("x-empty", ""),
                ("accept", "text/plain"),
                ("accept", "*/*"),
                ("x-text", "caf\u{e9}"),
            ]
        );
        assert_eq!(sized.get("x-empty"), Some(""));
        assert_eq!(sized.get("ACCEPT"), Some("text/plain"));
        assert_eq!(sized.clone().get("x-text"), Some("caf\u{e9}"));
        assert_eq!(Headers::new().iter().next(), None);
    }
}
