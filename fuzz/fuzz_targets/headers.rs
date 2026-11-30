//! The request header fields the core parses before any plugin sees the request, all from the
//! client (or a proxy in front of it): `Range`, `Authorization` (Basic, Bearer, a bare token),
//! the authority (`Host`, `:authority`, a forwarded host) and the forwarding headers
//! (`X-Forwarded-*`, `Forwarded`).
//!
//! Structure-aware: `arbitrary` picks the parser and its arguments. Invariants:
//! - a satisfiable range lies within the object, and one the client bounded ends where it said
//!   or at the object's end;
//! - a Basic credential encoded from a user (without `:`) and a password reads back as that user
//!   and password, and a Bearer token as that token;
//! - a parsed authority is normalised (lowercase host, no default port), and one whose host a
//!   route can name prints as text that parses back to itself;
//! - a request from a peer that is not a trusted proxy keeps its own address, scheme and host,
//!   whatever its forwarding headers say.

#![no_main]

use std::net::IpAddr;

use arbitrary::Arbitrary;
use base64::Engine as _;
use cachedaddy_core::Authority;
use cachedaddy_core::fuzzing::{self, Credential, Wanted};
use cachedaddy_core::net::{AddrPrefix, Host};
use cachedaddy_core::settings::ForwardedHeaders;

#[derive(Debug, Arbitrary)]
enum Input {
    Range {
        value: String,
        size: u64,
    },
    Authorization(String),
    Basic {
        user: String,
        password: String,
    },
    Bearer(String),
    Authority {
        text: String,
        https: bool,
    },
    Forwarded {
        peer: IpAddr,
        tls: bool,
        rfc: bool,
        /// Proxies trusted, as an address and a prefix length.
        trusted: Vec<(IpAddr, u8)>,
        /// Fields: which of the forwarding headers (by index) and its value.
        fields: Vec<(u8, String)>,
    },
}

const FORWARDING: [&str; 5] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
    "x-real-ip",
];

libfuzzer_sys::fuzz_target!(|input: Input| match input {
    Input::Range { value, size } => range(&value, size),
    Input::Authorization(value) => {
        let _ = fuzzing::credential(&value);
    }
    Input::Basic { user, password } => basic(&user, &password),
    Input::Bearer(token) => {
        let read = fuzzing::credential(&format!("Bearer {token}"));
        let trimmed = token.trim();
        if !trimmed.is_empty() && !trimmed.contains(char::is_whitespace) {
            assert_eq!(read, Some(Credential::Token(trimmed.to_owned())));
        }
    }
    Input::Authority { text, https } => authority(&text, if https { "https" } else { "http" }),
    Input::Forwarded {
        peer,
        tls,
        rfc,
        trusted,
        fields,
    } => forwarded(peer, tls, rfc, &trusted, &fields),
});

fn range(value: &str, size: u64) {
    match fuzzing::range(value, size) {
        None | Some(Wanted::Full | Wanted::Unsatisfiable) => {}
        Some(Wanted::Part { start, end }) => {
            assert!(
                start <= end && end < size,
                "{value:?} of {size} bytes: {start}-{end}"
            );
            let bounded = value
                .trim()
                .strip_prefix("bytes=")
                .and_then(|spec| spec.trim().split_once('-'))
                .and_then(|(first, last)| {
                    Some((first.parse::<u64>().ok()?, last.parse::<u64>().ok()?))
                });
            if let Some((first, last)) = bounded {
                assert_eq!(start, first, "{value:?}");
                assert_eq!(end, last.min(size - 1), "{value:?}");
            }
        }
    }
}

fn basic(user: &str, password: &str) {
    if user.contains(':') {
        return;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    assert_eq!(
        fuzzing::credential(&format!("Basic {encoded}")),
        Some(Credential::Password {
            user: user.to_owned(),
            password: password.to_owned(),
        }),
        "Basic {encoded}"
    );
}

fn authority(text: &str, scheme: &str) {
    let Some(parsed) = Authority::parse(text, scheme) else {
        return;
    };
    let host = parsed.host();
    assert!(!host.is_empty(), "{text:?}: an empty host");
    assert!(
        !host.bytes().any(|b| b.is_ascii_uppercase()),
        "{text:?}: host {host:?} is not lowercase"
    );
    let printed = parsed.to_string();
    let default = if scheme == "https" { ":443" } else { ":80" };
    assert!(
        !printed.ends_with(default),
        "{text:?}: {printed:?} keeps the default port"
    );
    // Only a host a route can name (`net::Host`: valid labels, no trailing dot) reaches a
    // route and `base_url`; for one, the printed authority must read back as itself.
    if Host::try_from(host.to_owned()).is_ok() {
        let again = Authority::parse(&printed, scheme)
            .unwrap_or_else(|| panic!("{text:?}: {printed:?} does not parse"));
        assert_eq!(
            again, parsed,
            "{text:?}: {printed:?} parses to another authority"
        );
    }
}

fn forwarded(
    peer: IpAddr,
    tls: bool,
    rfc: bool,
    trusted: &[(IpAddr, u8)],
    fields: &[(u8, String)],
) {
    let proxies: Vec<AddrPrefix> = trusted
        .iter()
        .filter_map(|(address, length)| AddrPrefix::try_from(format!("{address}/{length}")).ok())
        .collect();
    let mut headers = http::HeaderMap::new();
    for (which, value) in fields {
        let Ok(value) = http::HeaderValue::from_str(value) else {
            return;
        };
        headers.append(FORWARDING[usize::from(*which) % FORWARDING.len()], value);
    }
    let family = if rfc {
        ForwardedHeaders::Forwarded
    } else {
        ForwardedHeaders::XForwarded
    };
    let origin = cachedaddy_core::forwarded::resolve(peer, tls, &headers, &proxies, family);
    assert!(matches!(origin.scheme, "http" | "https"));
    if !proxies.iter().any(|prefix| prefix.contains(peer)) {
        assert_eq!(
            origin.client,
            peer.to_canonical(),
            "an untrusted peer's address"
        );
        assert_eq!(origin.scheme, if tls { "https" } else { "http" });
        assert_eq!(origin.host, None, "an untrusted peer's host");
    }
    if let Some(host) = &origin.host {
        assert_ne!(host.as_str(), "", "an empty forwarded host");
    }
}
