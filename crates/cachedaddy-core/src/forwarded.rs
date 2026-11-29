//! The client's address, scheme and host, from the socket or, behind a trusted proxy, from its
//! forwarded headers (R44).
//!
//! Headers are believed only from a peer in the listener's `trusted_proxies`, and only the family
//! its `forwarded_headers` names: `X-Forwarded-*` (the default) or `Forwarded` (RFC 7239). The
//! other family is ignored entirely, since proxies pass on whatever a client sent in a field they
//! do not set themselves. The address list is walked from the right, past every trusted proxy;
//! the first address that is not one is the client, so a client's own values to the left of what
//! the proxy appended are never reached. An obfuscated or `unknown` address stops the walk, and
//! the last trusted hop is taken as the client. The scheme and host come only from elements a
//! trusted proxy added: in `Forwarded`, the one nearest the client that says; for
//! `X-Forwarded-Proto` and `X-Forwarded-Host`, the last value, which the nearest proxy set.

use std::net::IpAddr;

use http::HeaderMap;

use crate::net::AddrPrefix;
use crate::settings::ForwardedHeaders;

/// Where a request came from, as far as the listener can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// The client's address.
    pub client: IpAddr,
    /// `http` or `https`, as the client used it.
    pub scheme: &'static str,
    /// The host and port the client asked for, from a trusted proxy; `None` means the request's
    /// own `Host` (or HTTP/2 authority).
    pub host: Option<String>,
}

fn trusted(proxies: &[AddrPrefix], address: IpAddr) -> bool {
    proxies.iter().any(|prefix| prefix.contains(address))
}

/// Resolves the origin of a request that arrived from `peer` (over TLS if `tls`), reading the
/// `family` of forwarded headers when `peer` is one of `proxies`.
#[must_use]
pub fn resolve(
    peer: IpAddr,
    tls: bool,
    headers: &HeaderMap,
    proxies: &[AddrPrefix],
    family: ForwardedHeaders,
) -> Origin {
    let mut origin = Origin {
        client: peer.to_canonical(),
        scheme: if tls { "https" } else { "http" },
        host: None,
    };
    if !trusted(proxies, peer) {
        return origin;
    }
    let hops = if family == ForwardedHeaders::XForwarded {
        let mut hops: Vec<Hop> = list(&values(headers, "x-forwarded-for"))
            .map(|value| Hop {
                address: parse_address(value),
                ..Hop::default()
            })
            .collect();
        // The proxy that set these is the peer, whose own hop is the last in the list.
        let last = Hop {
            address: hops.last().and_then(|hop| hop.address),
            proto: list(&values(headers, "x-forwarded-proto")).last(),
            host: list(&values(headers, "x-forwarded-host")).last(),
        };
        if hops.is_empty() {
            // A proxy that sets only the scheme or host still describes this request.
            return apply(origin, &last);
        }
        let end = hops.len() - 1;
        hops[end] = last;
        hops
    } else {
        list(&values(headers, "forwarded"))
            .map(parse_element)
            .collect()
    };
    for hop in hops.iter().rev() {
        origin = apply(origin, hop);
        match hop.address {
            Some(address) => {
                origin.client = address.to_canonical();
                if !trusted(proxies, address) {
                    break;
                }
            }
            None => break,
        }
    }
    origin
}

fn apply(mut origin: Origin, hop: &Hop<'_>) -> Origin {
    match hop.proto.map(str::to_ascii_lowercase).as_deref() {
        Some("http") => origin.scheme = "http",
        Some("https") => origin.scheme = "https",
        _ => {}
    }
    if let Some(host) = hop.host.filter(|host| !host.is_empty()) {
        origin.host = Some(host.to_owned());
    }
    origin
}

/// One proxy hop: the address it received the request from, and what it says about it.
#[derive(Debug, Default)]
struct Hop<'a> {
    address: Option<IpAddr>,
    proto: Option<&'a str>,
    host: Option<&'a str>,
}

fn values<'a>(headers: &'a HeaderMap, name: &str) -> Vec<&'a str> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect()
}

/// The comma-separated items of every field value, in order, trimmed; commas inside quotes do
/// not split.
fn list<'a>(values: &[&'a str]) -> impl DoubleEndedIterator<Item = &'a str> {
    let mut items = Vec::new();
    for value in values {
        let mut quoted = false;
        let mut start = 0;
        for (i, c) in value.char_indices() {
            match c {
                '"' => quoted = !quoted,
                ',' if !quoted => {
                    items.push(value[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            }
        }
        items.push(value[start..].trim());
    }
    items.into_iter().filter(|item| !item.is_empty())
}

/// One `Forwarded` element: `for=...;proto=...;host=...;by=...`.
fn parse_element(element: &str) -> Hop<'_> {
    let mut hop = Hop::default();
    for pair in element.split(';') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        match key.trim().to_ascii_lowercase().as_str() {
            "for" => hop.address = parse_address(value),
            "proto" => hop.proto = Some(value),
            "host" => hop.host = Some(value),
            _ => {}
        }
    }
    hop
}

/// A node address: `192.0.2.1`, `192.0.2.1:4711`, `[2001:db8::1]`, `[2001:db8::1]:4711`, or a
/// bare IPv6 address (as `X-Forwarded-For` writes it). `unknown` and obfuscated names are `None`.
fn parse_address(text: &str) -> Option<IpAddr> {
    if let Some(rest) = text.strip_prefix('[') {
        return rest.split_once(']')?.0.parse().ok();
    }
    text.parse().ok().or_else(|| {
        let (address, port) = text.rsplit_once(':')?;
        port.parse::<u16>().ok()?;
        address.parse::<std::net::Ipv4Addr>().ok().map(IpAddr::V4)
    })
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use http::HeaderMap;

    use super::{Origin, resolve};
    use crate::net::AddrPrefix;
    use crate::settings::ForwardedHeaders;

    const XF: ForwardedHeaders = ForwardedHeaders::XForwarded;
    const RFC: ForwardedHeaders = ForwardedHeaders::Forwarded;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, value.parse().unwrap());
        }
        map
    }

    fn proxies() -> Vec<AddrPrefix> {
        ["10.0.0.0/8", "fd00::/8"]
            .into_iter()
            .map(|p| AddrPrefix::try_from(p.to_owned()).unwrap())
            .collect()
    }

    fn origin(client: &str, scheme: &'static str, host: Option<&str>) -> Origin {
        Origin {
            client: ip(client),
            scheme,
            host: host.map(str::to_owned),
        }
    }

    #[test]
    fn an_untrusted_peer_is_the_client_whatever_it_claims() {
        let claims = headers(&[
            (
                "forwarded",
                "for=198.51.100.7;proto=https;host=evil.example",
            ),
            ("x-forwarded-for", "198.51.100.7"),
            ("x-forwarded-proto", "https"),
        ]);
        assert_eq!(
            resolve(ip("203.0.113.5"), false, &claims, &proxies(), XF),
            origin("203.0.113.5", "http", None)
        );
        assert_eq!(
            resolve(ip("203.0.113.5"), true, &HeaderMap::new(), &[], XF),
            origin("203.0.113.5", "https", None)
        );
    }

    #[test]
    fn x_forwarded_headers_from_a_trusted_proxy() {
        let claims = headers(&[
            ("x-forwarded-for", "192.0.2.60, 10.1.1.1"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "npm.example.org"),
        ]);
        assert_eq!(
            resolve(ip("10.0.0.2"), false, &claims, &proxies(), XF),
            origin("192.0.2.60", "https", Some("npm.example.org"))
        );
    }

    #[test]
    fn a_spoofed_leftmost_address_is_not_believed() {
        // The client sent an `X-Forwarded-For` of its own; the trusted proxy appended the real
        // peer. The walk stops at the first untrusted address from the right, whatever the
        // client claimed: another address, or one of the trusted proxies'.
        for spoofed in ["198.51.100.66", "10.9.9.9"] {
            let claims = headers(&[("x-forwarded-for", &format!("{spoofed}, 192.0.2.60"))]);
            assert_eq!(
                resolve(ip("10.0.0.2"), false, &claims, &proxies(), XF).client,
                ip("192.0.2.60"),
                "{spoofed}"
            );
        }
    }

    #[test]
    fn a_clients_forwarded_through_an_x_forwarded_proxy_changes_nothing() {
        // The proxy appended to `X-Forwarded-For` and set the scheme, and passed on the
        // client's own `Forwarded` (as Envoy, nginx, Caddy and Traefik do).
        let honest = [
            ("x-forwarded-for", "192.0.2.60"),
            ("x-forwarded-proto", "https"),
        ];
        let mut claims = headers(&honest);
        claims.append(
            "forwarded",
            "for=192.0.2.66;proto=http;host=evil.example"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            resolve(ip("10.0.0.2"), false, &claims, &proxies(), XF),
            resolve(ip("10.0.0.2"), false, &headers(&honest), &proxies(), XF),
        );
        assert_eq!(
            resolve(ip("10.0.0.2"), false, &claims, &proxies(), XF),
            origin("192.0.2.60", "https", None)
        );
        // Nor does a `Forwarded` alone.
        let claims = headers(&[("forwarded", "for=192.0.2.66;proto=https")]);
        assert_eq!(
            resolve(ip("10.0.0.2"), false, &claims, &proxies(), XF),
            origin("10.0.0.2", "http", None)
        );
    }

    #[test]
    fn forwarded_takes_the_scheme_nearest_the_client_and_ignores_x_forwarded() {
        let claims = headers(&[
            ("x-forwarded-for", "203.0.113.1"),
            ("x-forwarded-proto", "http"),
            ("x-forwarded-host", "evil.example"),
            (
                "forwarded",
                r#"for=192.0.2.60;proto=https;host="cache.example.org:8443""#,
            ),
            ("forwarded", r#"for="[fd00::1]:4711";proto=http"#),
        ]);
        assert_eq!(
            resolve(ip("10.0.0.2"), false, &claims, &proxies(), RFC),
            origin("192.0.2.60", "https", Some("cache.example.org:8443"))
        );
        // `X-Forwarded-*` alone says nothing to a listener reading `Forwarded`.
        let claims = headers(&[
            ("x-forwarded-for", "192.0.2.66"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "evil.example"),
        ]);
        assert_eq!(
            resolve(ip("10.0.0.2"), false, &claims, &proxies(), RFC),
            origin("10.0.0.2", "http", None)
        );
    }

    #[test]
    fn a_clients_forwarded_elements_left_of_the_proxys_are_not_reached() {
        // The proxy appended its element to the client's own: the walk stops at the client.
        for spoofed in [
            "for=198.51.100.66;host=evil.example",
            "for=10.9.9.9;proto=http",
        ] {
            let claims = headers(&[
                ("forwarded", spoofed),
                ("forwarded", "for=192.0.2.60;proto=https"),
            ]);
            assert_eq!(
                resolve(ip("10.0.0.2"), false, &claims, &proxies(), RFC),
                origin("192.0.2.60", "https", None),
                "{spoofed}"
            );
        }
    }

    #[test]
    fn an_unknown_hop_stops_at_the_last_trusted_address() {
        let claims = headers(&[("forwarded", "for=unknown, for=10.3.3.3")]);
        assert_eq!(
            resolve(ip("10.0.0.2"), false, &claims, &proxies(), RFC).client,
            ip("10.3.3.3")
        );
    }

    #[test]
    fn a_proxy_may_set_only_the_scheme() {
        let claims = headers(&[("x-forwarded-proto", "https")]);
        assert_eq!(
            resolve(ip("::ffff:10.0.0.2"), false, &claims, &proxies(), XF),
            origin("10.0.0.2", "https", None)
        );
    }
}
