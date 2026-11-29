//! The registry token flow (Docker's "Token Authentication Specification", which every public
//! registry follows): a `401` with `WWW-Authenticate: Bearer realm=...,service=...,scope=...`
//! is answered by a `GET` of the realm with `service` and each `scope` as query parameters
//! (with the account's basic credentials, if any), which returns `{"token": ...}` (or OAuth 2's
//! `access_token`) and `expires_in`, 60 seconds when absent.

use std::time::Duration;

use cachedaddy_api::{Error, Result, Secret, Token};
use serde::Deserialize;

/// How long a token lives when the answer does not say (the specification's default).
pub(crate) const DEFAULT_LIFETIME: Duration = Duration::from_secs(60);

/// Percent-encodes a query value: everything but RFC 3986's unreserved characters.
pub(crate) fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    out
}

/// Standard base64 with padding (RFC 4648), for basic credentials.
pub(crate) fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The `Authorization` value for an account.
pub(crate) fn basic(username: &str, password: &Secret) -> Secret {
    Secret::new(format!(
        "Basic {}",
        base64(format!("{username}:{}", password.expose()).as_bytes())
    ))
}

/// The token endpoint's URL for a challenge: the realm, with `service` and every scope.
pub(crate) fn url(realm: &str, service: Option<&str>, scopes: &[&str]) -> String {
    let mut url = realm.to_owned();
    let mut separator = if realm.contains('?') { '&' } else { '?' };
    let mut push = |name: &str, value: &str| {
        url.push(separator);
        separator = '&';
        url.push_str(name);
        url.push('=');
        url.push_str(&encode(value));
    };
    if let Some(service) = service {
        push("service", service);
    }
    for scope in scopes {
        push("scope", scope);
    }
    url
}

#[derive(Deserialize)]
struct Answer {
    token: Option<String>,
    access_token: Option<String>,
    expires_in: Option<u64>,
}

/// Reads a token endpoint's answer.
pub(crate) fn read(body: &[u8]) -> Result<Token> {
    let answer: Answer = serde_json::from_slice(body)
        .map_err(|error| Error::Invalid(format!("the token answer is not JSON: {error}")))?;
    let value = answer
        .token
        .or(answer.access_token)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| Error::Invalid("the token answer holds no token".to_owned()))?;
    Ok(Token {
        value: Secret::new(value),
        expires_in: Some(
            answer
                .expires_in
                .filter(|seconds| *seconds > 0)
                .map_or(DEFAULT_LIFETIME, Duration::from_secs),
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::Secret;

    use super::{base64, basic, read, url};

    #[test]
    fn base64_matches_rfc_4648() {
        for (input, output) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), output, "{input:?}");
        }
        assert_eq!(
            basic("user", &Secret::new("pass")).expose(),
            "Basic dXNlcjpwYXNz"
        );
    }

    #[test]
    fn the_token_url_carries_the_service_and_every_scope() {
        assert_eq!(
            url(
                "https://auth.docker.io/token",
                Some("registry.docker.io"),
                &["repository:library/alpine:pull"]
            ),
            "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Alibrary%2Falpine%3Apull"
        );
        assert_eq!(
            url("https://quay.io/v2/auth?x=1", None, &["a", "b"]),
            "https://quay.io/v2/auth?x=1&scope=a&scope=b"
        );
    }

    #[test]
    fn answers_name_a_token_and_its_lifetime() {
        let token = read(br#"{"token":"t1","access_token":"t1","expires_in":300,"issued_at":"2026-11-29T03:43:04Z"}"#)
            .unwrap();
        assert_eq!(token.value.expose(), "t1");
        assert_eq!(token.expires_in, Some(Duration::from_secs(300)));
        // ghcr.io answers a token alone: the default lifetime.
        let token = read(br#"{"token":"t2"}"#).unwrap();
        assert_eq!(token.expires_in, Some(Duration::from_mins(1)));
        let token = read(br#"{"access_token":"t3","expires_in":0}"#).unwrap();
        assert_eq!(token.value.expose(), "t3");
        assert_eq!(token.expires_in, Some(Duration::from_mins(1)));
        for bad in [&b"{}"[..], b"{\"token\":\"\"}", b"not json"] {
            assert!(read(bad).is_err());
        }
    }
}
