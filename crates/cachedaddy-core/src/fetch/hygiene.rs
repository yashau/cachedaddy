//! What never goes upstream as given (R22): client credentials, cookies, forwarding headers,
//! hop-by-hop fields, and the fields the core sets itself.

/// Client credentials and cookies: stripped from a protocol's fields, though a cache's own
/// configured credentials may set them.
const CREDENTIALS: [&str; 3] = ["authorization", "proxy-authorization", "cookie"];

/// Fields the core never sends as anyone gave them: forwarding, framing, and its own fields.
const CORE: [&str; 27] = [
    // Forwarding: who the client is stays here.
    "forwarded",
    "via",
    "x-real-ip",
    "true-client-ip",
    "x-client-ip",
    "cf-connecting-ip",
    // The client's trace context: the core sends its own `traceparent` where configured
    // (`fetch.trace_context`), never the client's.
    "traceparent",
    "tracestate",
    "baggage",
    // Hop-by-hop and framing.
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "expect",
    "content-length",
    "host",
    // Set by the core: its own identity, identity encoding, validators, never a range (R20).
    "user-agent",
    "accept-encoding",
    "range",
    "if-range",
    "if-none-match",
    "if-modified-since",
    "if-match",
    "if-unmodified-since",
];

/// Whether `name` (lowercase) is a field the core sets or strips itself, which a cache's
/// configured upstream fields may not name.
#[must_use]
pub(crate) fn never_sent(name: &str) -> bool {
    CORE.contains(&name) || name.starts_with("x-forwarded-")
}

/// Whether a protocol's field `name` (lowercase) is stripped before going upstream: a protocol
/// that copies the client's fields into its [`cachedaddy_api::UpstreamRequest`] still cannot leak
/// credentials, cookies or forwarding.
#[must_use]
pub(crate) fn stripped(name: &str) -> bool {
    never_sent(name) || CREDENTIALS.contains(&name)
}

/// The `User-Agent` the core sends upstream.
pub(crate) const USER_AGENT: &str = concat!("cachedaddy/", env!("CARGO_PKG_VERSION"));

#[cfg(test)]
mod tests {
    use super::{never_sent, stripped};

    #[test]
    fn credentials_cookies_and_forwarding_are_stripped() {
        for name in [
            "authorization",
            "cookie",
            "forwarded",
            "x-forwarded-for",
            "x-forwarded-host",
            "via",
            "x-real-ip",
            "range",
            "host",
            "traceparent",
            "baggage",
        ] {
            assert!(stripped(name), "{name}");
        }
        assert!(!stripped("accept"));
        // A cache's own credentials may be an authorization field, never a forwarding one.
        assert!(!never_sent("authorization"));
        assert!(never_sent("x-forwarded-for"));
        assert!(!never_sent("x-api-key"));
    }
}
