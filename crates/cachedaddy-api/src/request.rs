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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers(Vec<(String, String)>);

impl Headers {
    /// No fields.
    #[must_use]
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// Adds a field, keeping any already present under the same name.
    pub fn append(&mut self, name: &str, value: impl Into<String>) {
        self.0.push((name.to_ascii_lowercase(), value.into()));
    }

    /// The first value of `name`, compared without case.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Every field in order, names lowercase.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }
}

/// A client request after routing: what protocol and auth plugins see.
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
    /// it, so this is always small. Empty when the request has none, and while auth schemes run:
    /// the core reads the body only once the request is admitted.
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
}
