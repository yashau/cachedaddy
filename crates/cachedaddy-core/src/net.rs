//! Address prefixes, hostnames and path prefixes: what allowlists and routes are written in.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use serde::{Deserialize, Serialize};

/// A client address prefix, such as `10.0.0.0/8` or `2001:db8::/32`; a bare address is the
/// prefix of that address alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AddrPrefix {
    /// The network address, its host bits zero.
    pub address: IpAddr,
    /// The prefix length in bits.
    pub len: u8,
}

impl AddrPrefix {
    /// Whether `address` is inside the prefix. An IPv4 address seen through a dual-stack socket
    /// (`::ffff:10.0.0.1`) counts as the IPv4 address.
    #[must_use]
    pub fn contains(&self, address: IpAddr) -> bool {
        let (bits, network, max) = match (address.to_canonical(), self.address) {
            (IpAddr::V4(a), IpAddr::V4(n)) => {
                (u128::from(u32::from(a)), u128::from(u32::from(n)), 32u32)
            }
            (IpAddr::V6(a), IpAddr::V6(n)) => (u128::from(a), u128::from(n), 128u32),
            _ => return false,
        };
        let shift = max - u32::from(self.len);
        bits.checked_shr(shift).unwrap_or(0) == network.checked_shr(shift).unwrap_or(0)
    }

    /// Whether every address of the prefix is a private one: IPv4 private (RFC 1918:
    /// `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), shared address space (RFC 6598, carrier
    /// NAT: `100.64.0.0/10`), loopback (`127.0.0.0/8`) and link-local (`169.254.0.0/16`); IPv6
    /// unique local (RFC 4193: `fc00::/7`), loopback (`::1`) and link-local (`fe80::/10`). An
    /// IPv4-mapped IPv6 prefix (inside `::ffff:0:0/96`) counts as its IPv4 prefix. Nothing else
    /// counts, not even other ranges that are not public (documentation, benchmarking).
    #[must_use]
    pub fn is_private(&self) -> bool {
        const V4: [([u8; 4], u8); 6] = [
            ([10, 0, 0, 0], 8),
            ([172, 16, 0, 0], 12),
            ([192, 168, 0, 0], 16),
            ([100, 64, 0, 0], 10),
            ([127, 0, 0, 0], 8),
            ([169, 254, 0, 0], 16),
        ];
        const V6: [(u128, u8); 3] = [(0xfc00 << 112, 7), (1, 128), (0xfe80 << 112, 10)];
        let within = |range: Self| range.len <= self.len && range.contains(self.address);
        match self.address {
            IpAddr::V4(_) => V4.iter().any(|&(octets, len)| {
                within(Self {
                    address: IpAddr::from(octets),
                    len,
                })
            }),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) if self.len >= 96 => Self {
                    address: IpAddr::V4(v4),
                    len: self.len - 96,
                }
                .is_private(),
                _ => V6.iter().any(|&(bits, len)| {
                    within(Self {
                        address: IpAddr::V6(std::net::Ipv6Addr::from(bits)),
                        len,
                    })
                }),
            },
        }
    }
}

/// The well-known NAT64 prefix, `64:ff9b::/96` (RFC 6052), which [`not_public`] always judges
/// by the IPv4 address behind it.
pub const NAT64_WELL_KNOWN: [AddrPrefix; 1] = [AddrPrefix {
    address: IpAddr::V6(Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0)),
    len: 96,
}];

/// The prefix lengths an IPv4-embedded IPv6 prefix may have (RFC 6052 section 2.2).
pub const NAT64_LENGTHS: [u8; 6] = [32, 40, 48, 56, 64, 96];

/// The IPv4 address a NAT64 translator reaches for `address`, if `address` is in `prefix`
/// (RFC 6052 section 2.2: the IPv4 address follows the prefix, skipping bits 64 to 71). `None`
/// for an address outside it, or a prefix whose length RFC 6052 does not allow.
#[must_use]
pub fn embedded_ipv4(prefix: &AddrPrefix, address: Ipv6Addr) -> Option<Ipv4Addr> {
    if !NAT64_LENGTHS.contains(&prefix.len) || !prefix.contains(IpAddr::V6(address)) {
        return None;
    }
    let octets = address.octets();
    let mut v4 = (usize::from(prefix.len / 8)..16)
        .filter(|&i| i != 8)
        .map(|i| octets[i]);
    Some(Ipv4Addr::new(
        v4.next()?,
        v4.next()?,
        v4.next()?,
        v4.next()?,
    ))
}

/// [`not_public`], with each of `nat64` (a site's NAT64 prefixes, besides the well-known
/// `64:ff9b::/96`) judged as the IPv4 address it translates to: a public IPv4 address behind
/// one is public, a private one is not.
#[must_use]
pub fn not_public_via(address: IpAddr, nat64: &[AddrPrefix]) -> Option<&'static str> {
    if let IpAddr::V6(v6) = address
        && let Some(v4) = nat64.iter().find_map(|prefix| embedded_ipv4(prefix, v6))
    {
        return not_public(IpAddr::V4(v4));
    }
    not_public(address)
}

/// Why `address` is not a public unicast address, or `None` if it is one: what a redirect to
/// another host may reach without `fetch.redirect_private`. IPv4: this network (`0.0.0.0/8`),
/// loopback, private (RFC 1918), shared (`100.64.0.0/10`, carrier NAT and some clouds' metadata),
/// link-local (`169.254.0.0/16`, cloud metadata), IETF protocol assignments (`192.0.0.0/24`),
/// benchmarking (`198.18.0.0/15`), multicast, reserved (`240.0.0.0/4`) and broadcast. IPv6:
/// unspecified, loopback, unique local (`fc00::/7`), link-local (`fe80::/10`), site-local
/// (`fec0::/10`), the local-use NAT64 prefix (`64:ff9b:1::/48`, RFC 8215, whose layout only
/// the site knows: see [`not_public_via`]) and multicast; an IPv4 address inside IPv6 (mapped
/// `::ffff:0:0/96`, NAT64 `64:ff9b::/96`) counts as that IPv4 address.
#[must_use]
pub fn not_public(address: IpAddr) -> Option<&'static str> {
    match address {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            let reason = if a == 0 {
                "this network"
            } else if v4.is_loopback() {
                "loopback"
            } else if v4.is_private() {
                "private"
            } else if a == 100 && (64..128).contains(&b) {
                "shared"
            } else if v4.is_link_local() {
                "link-local"
            } else if a == 192 && b == 0 && v4.octets()[2] == 0 {
                "IETF protocol assignment"
            } else if a == 198 && (18..20).contains(&b) {
                "benchmarking"
            } else if v4.is_multicast() {
                "multicast"
            } else if a >= 240 {
                "reserved"
            } else {
                return None;
            };
            Some(reason)
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            let embedded = match segments {
                [0, 0, 0, 0, 0, 0xffff, ..] | [0x64, 0xff9b, 0, 0, 0, 0, ..] => Some(
                    Ipv4Addr::from((u32::from(segments[6]) << 16) | u32::from(segments[7])),
                ),
                _ => None,
            };
            if let Some(v4) = embedded {
                return not_public(IpAddr::V4(v4));
            }
            let reason = if v6.is_unspecified() {
                "unspecified"
            } else if v6.is_loopback() {
                "loopback"
            } else if v6.is_unique_local() {
                "unique local"
            } else if v6.is_unicast_link_local() {
                "link-local"
            } else if segments[0] & 0xffc0 == 0xfec0 {
                "site-local"
            } else if segments[..3] == [0x64, 0xff9b, 1] {
                "local-use NAT64"
            } else if v6.is_multicast() {
                "multicast"
            } else {
                return None;
            };
            Some(reason)
        }
    }
}

/// Whether two listening sockets, each an address and whether it is IPv6-only, would take the
/// same connections, so that both cannot be bound: the same port, and the same address, or one
/// a wildcard covering the other: `0.0.0.0` every IPv4 address, `[::]` every IPv6 address and,
/// unless IPv6-only, every IPv4 address too. Port 0 is a fresh port each time and never clashes.
#[must_use]
pub fn sockets_clash(a: (SocketAddr, bool), b: (SocketAddr, bool)) -> bool {
    fn covers((wildcard, v6_only): (SocketAddr, bool), other: IpAddr) -> bool {
        match wildcard.ip() {
            IpAddr::V4(v4) => v4.is_unspecified() && other.is_ipv4(),
            IpAddr::V6(v6) => v6.is_unspecified() && (other.is_ipv6() || !v6_only),
        }
    }
    let (ip_a, ip_b) = (a.0.ip().to_canonical(), b.0.ip().to_canonical());
    a.0.port() != 0
        && a.0.port() == b.0.port()
        && (ip_a == ip_b || covers(a, ip_b) || covers(b, ip_a))
}

/// Whether `address` is in any of `prefixes`; an empty list allows every address.
#[must_use]
pub fn allowed(prefixes: &[AddrPrefix], address: IpAddr) -> bool {
    prefixes.is_empty() || prefixes.iter().any(|prefix| prefix.contains(address))
}

impl TryFrom<String> for AddrPrefix {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let invalid =
            || format!("invalid address prefix {text:?}: write an address or address/length");
        let (address, len) = match text.split_once('/') {
            Some((address, len)) => (address, Some(len)),
            None => (text.as_str(), None),
        };
        let mut address: IpAddr = address.parse().map_err(|_| invalid())?;
        let (bits, max) = match address {
            IpAddr::V4(v4) => (u128::from(u32::from(v4)), 32),
            IpAddr::V6(v6) => (u128::from(v6), 128),
        };
        let len = match len {
            Some(len) => len
                .parse::<u8>()
                .ok()
                .filter(|len| *len <= max)
                .ok_or_else(invalid)?,
            None => max,
        };
        let host_bits = u128::MAX
            .checked_shr(u32::from(len) + 128 - u32::from(max))
            .unwrap_or(0);
        if bits & host_bits != 0 {
            return Err(format!(
                "address prefix {text:?} has host bits set after /{len}"
            ));
        }
        // An IPv4-mapped prefix (`::ffff:10.0.0.0/104`) is the IPv4 prefix it maps, since that
        // is how a client seen through a dual-stack socket is matched.
        let mut len = len;
        if let IpAddr::V6(v6) = address
            && let Some(v4) = v6.to_ipv4_mapped()
            && len >= 96
        {
            address = IpAddr::V4(v4);
            len -= 96;
        }
        Ok(Self { address, len })
    }
}

impl From<AddrPrefix> for String {
    fn from(prefix: AddrPrefix) -> String {
        format!("{}/{}", prefix.address, prefix.len)
    }
}

/// A hostname a cache answers to, or an IP address; stored as [`crate::Authority`] normalises a
/// request's host: lowercase, an IP address in its canonical form. A trailing dot or a port is
/// refused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Host(String);

impl Host {
    /// The name, lowercase.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Host {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let host = text.to_ascii_lowercase();
        let label_ok = |label: &str| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        if let Ok(address) = host.parse::<IpAddr>() {
            // Canonical, as requests' authorities are normalised: two spellings of one address
            // are one host, which the configuration's duplicate check then refuses.
            Ok(Self(address.to_string()))
        } else if host.len() <= 253 && host.split('.').all(label_ok) {
            Ok(Self(host))
        } else {
            Err(format!(
                "invalid host {text:?}: write a hostname or an IP address, without a port"
            ))
        }
    }
}

impl From<Host> for String {
    fn from(host: Host) -> String {
        host.0
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The path a cache answers under: `/`, or `/` and segments with no trailing `/`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PathPrefix(String);

impl PathPrefix {
    /// The prefix as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The rest of `path` below this prefix, starting with `/`, if `path` is under it. A prefix
    /// matches whole segments: `/pypi` matches `/pypi` and `/pypi/x`, not `/pypix`.
    #[must_use]
    pub fn strip<'a>(&self, path: &'a str) -> Option<&'a str> {
        if self.0 == "/" {
            return Some(path);
        }
        match path.strip_prefix(self.0.as_str())? {
            "" => Some("/"),
            rest if rest.starts_with('/') => Some(rest),
            _ => None,
        }
    }
}

impl Default for PathPrefix {
    fn default() -> Self {
        Self("/".to_owned())
    }
}

impl TryFrom<String> for PathPrefix {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let segment_ok = |segment: &str| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        };
        let valid = text == "/"
            || text
                .strip_prefix('/')
                .is_some_and(|rest| rest.split('/').all(segment_ok));
        if valid {
            Ok(Self(text))
        } else {
            Err(format!(
                "invalid path prefix {text:?}: write `/` or `/` and segments of A-Z, a-z, 0-9, `-._~`, with no trailing `/`"
            ))
        }
    }
}

impl From<PathPrefix> for String {
    fn from(prefix: PathPrefix) -> String {
        prefix.0
    }
}

impl fmt::Display for PathPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::{
        AddrPrefix, PathPrefix, allowed, embedded_ipv4, not_public, not_public_via, sockets_clash,
    };

    fn prefix(text: &str) -> AddrPrefix {
        AddrPrefix::try_from(text.to_owned()).unwrap()
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn v6(text: &str) -> std::net::Ipv6Addr {
        text.parse().unwrap()
    }

    #[test]
    fn private_prefixes_are_the_private_ranges_and_what_they_hold() {
        for private in [
            "10.0.0.0/8",
            "10.1.2.0/24",
            "172.16.0.0/12",
            "172.31.255.255",
            "192.168.0.0/16",
            "100.64.0.0/10",
            "100.127.0.0/16",
            "127.0.0.1",
            "169.254.0.0/16",
            "fc00::/7",
            "fd12:3456::/48",
            "::1",
            "fe80::/10",
            "::ffff:10.0.0.0/104",
        ] {
            assert!(prefix(private).is_private(), "{private}");
        }
        for public in [
            "0.0.0.0/0",
            "10.0.0.0/7",
            "172.0.0.0/8",
            "172.32.0.0/16",
            "100.128.0.0/16",
            "192.0.2.0/24",
            "198.18.0.0/15",
            "203.0.113.7",
            "::/0",
            "fc00::/6",
            "2001:db8::/32",
            "::ffff:0:0/96",
            "::ffff:8.8.8.8",
        ] {
            assert!(!prefix(public).is_private(), "{public}");
        }
    }

    #[test]
    fn only_public_unicast_addresses_are_public() {
        for (address, kind) in [
            ("0.0.0.0", "this network"),
            ("0.1.2.3", "this network"),
            ("127.0.0.1", "loopback"),
            ("127.255.0.9", "loopback"),
            ("10.1.2.3", "private"),
            ("172.16.0.1", "private"),
            ("172.31.255.255", "private"),
            ("192.168.1.1", "private"),
            ("100.64.0.1", "shared"),
            ("100.100.100.200", "shared"),
            ("169.254.169.254", "link-local"),
            ("192.0.0.192", "IETF protocol assignment"),
            ("198.18.0.1", "benchmarking"),
            ("224.0.0.1", "multicast"),
            ("240.0.0.1", "reserved"),
            ("255.255.255.255", "reserved"),
            ("::", "unspecified"),
            ("::1", "loopback"),
            ("fd00:ec2::254", "unique local"),
            ("fc00::1", "unique local"),
            ("fe80::1", "link-local"),
            ("fec0::1", "site-local"),
            ("ff02::1", "multicast"),
            ("::ffff:169.254.169.254", "link-local"),
            ("::ffff:127.0.0.1", "loopback"),
            ("64:ff9b::a00:1", "private"),
            ("64:ff9b:1::808:808", "local-use NAT64"),
            ("64:ff9b:1:ffff::1", "local-use NAT64"),
        ] {
            assert_eq!(not_public(ip(address)), Some(kind), "{address}");
        }
        for address in [
            "8.8.8.8",
            "1.1.1.1",
            "100.63.255.255",
            "100.128.0.1",
            "172.32.0.1",
            "169.255.0.1",
            "198.20.0.1",
            "203.0.113.7",
            "2600:1f18::1",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
        ] {
            assert_eq!(not_public(ip(address)), None, "{address}");
        }
    }

    #[test]
    fn prefixes_contain_their_addresses_only() {
        assert!(prefix("10.0.0.0/8").contains(ip("10.255.0.1")));
        assert!(!prefix("10.0.0.0/8").contains(ip("11.0.0.1")));
        assert!(prefix("10.0.0.0/8").contains(ip("::ffff:10.1.2.3")));
        assert!(prefix("192.0.2.7").contains(ip("192.0.2.7")));
        assert!(!prefix("192.0.2.7").contains(ip("192.0.2.8")));
        assert!(prefix("0.0.0.0/0").contains(ip("203.0.113.9")));
        assert!(!prefix("0.0.0.0/0").contains(ip("2001:db8::1")));
        assert!(prefix("2001:db8::/32").contains(ip("2001:db8:1::1")));
        assert!(!prefix("2001:db8::/32").contains(ip("2001:db9::1")));
        assert!(prefix("::/0").contains(ip("::1")));
        assert!(allowed(&[], ip("198.51.100.1")));
        assert!(!allowed(&[prefix("10.0.0.0/8")], ip("198.51.100.1")));
    }

    #[test]
    fn an_ipv4_mapped_prefix_is_its_ipv4_prefix() {
        assert_eq!(prefix("::ffff:10.0.0.0/104"), prefix("10.0.0.0/8"));
        assert_eq!(prefix("::ffff:192.0.2.7"), prefix("192.0.2.7"));
        assert_eq!(prefix("::ffff:0:0/96"), prefix("0.0.0.0/0"));
        for client in ["10.1.2.3", "::ffff:10.1.2.3"] {
            assert!(
                prefix("::ffff:10.0.0.0/104").contains(ip(client)),
                "{client}"
            );
        }
        assert!(!prefix("::ffff:10.0.0.0/104").contains(ip("11.0.0.1")));
        // A prefix wider than the mapped block stays an IPv6 prefix.
        assert_eq!(prefix("::/64").address, ip("::"));
        assert!(!prefix("::/64").contains(ip("10.1.2.3")));
    }

    #[test]
    fn nat64_addresses_embed_ipv4_as_rfc_6052_lays_them_out() {
        // RFC 6052 section 2.4's table: 192.0.2.33 behind each prefix length.
        for (prefix_text, address) in [
            ("2001:db8::/32", "2001:db8:c000:221::"),
            ("2001:db8:100::/40", "2001:db8:1c0:2:21::"),
            ("2001:db8:122::/48", "2001:db8:122:c000:2:2100::"),
            ("2001:db8:122:300::/56", "2001:db8:122:3c0:0:221::"),
            ("2001:db8:122:344::/64", "2001:db8:122:344:c0:2:2100:0"),
            ("2001:db8:122:344::/96", "2001:db8:122:344::c000:221"),
            ("64:ff9b::/96", "64:ff9b::c000:221"),
        ] {
            assert_eq!(
                embedded_ipv4(&prefix(prefix_text), v6(address)),
                Some("192.0.2.33".parse().unwrap()),
                "{prefix_text}"
            );
        }
        assert_eq!(
            embedded_ipv4(&prefix("2001:db8::/32"), v6("2001:db9::1")),
            None
        );
        // Not a length RFC 6052 allows.
        assert_eq!(
            embedded_ipv4(&prefix("2001:db8::/33"), v6("2001:db8::1")),
            None
        );
    }

    #[test]
    fn a_sites_nat64_prefix_is_judged_by_the_ipv4_address_behind_it() {
        let site = [prefix("64:ff9b:1::/96"), prefix("2001:db8:64::/96")];
        // A public IPv4 address behind it is public: what a cache on an IPv6-only network
        // reaches every IPv4-only upstream through.
        assert_eq!(not_public_via(ip("64:ff9b:1::808:808"), &site), None);
        assert_eq!(not_public_via(ip("2001:db8:64::101:101"), &site), None);
        assert_eq!(not_public_via(ip("64:ff9b::808:808"), &site), None);
        // A private one is not.
        for (address, kind) in [
            ("64:ff9b:1::a00:1", "private"),
            ("2001:db8:64::a9fe:a9fe", "link-local"),
            ("2001:db8:64::7f00:1", "loopback"),
            ("64:ff9b::a9fe:a9fe", "link-local"),
        ] {
            assert_eq!(not_public_via(ip(address), &site), Some(kind), "{address}");
        }
        // Without it, the local-use prefix is not public whatever it holds, and another
        // prefix's addresses are what they are.
        assert_eq!(
            not_public_via(ip("64:ff9b:1::808:808"), &[]),
            Some("local-use NAT64")
        );
        assert_eq!(not_public_via(ip("2001:db8:64::a00:1"), &[]), None);
        assert_eq!(not_public_via(ip("fd00::1"), &site), Some("unique local"));
    }

    #[test]
    fn sockets_clash_on_one_port_when_one_covers_the_other() {
        let at = |text: &str, v6_only| (text.parse::<std::net::SocketAddr>().unwrap(), v6_only);
        for (a, b) in [
            (at("[::]:443", false), at("0.0.0.0:443", false)),
            (at("[::]:443", false), at("192.0.2.1:443", false)),
            (at("[::]:443", true), at("[2001:db8::1]:443", false)),
            (at("[::]:443", true), at("[::]:443", false)),
            (at("0.0.0.0:80", false), at("127.0.0.1:80", false)),
            (
                at("192.0.2.1:80", false),
                at("[::ffff:192.0.2.1]:80", false),
            ),
            (at("[2001:db8::1]:80", false), at("[2001:db8::1]:80", true)),
        ] {
            assert!(sockets_clash(a, b), "{a:?} {b:?}");
            assert!(sockets_clash(b, a), "{b:?} {a:?}");
        }
        for (a, b) in [
            (at("[::]:443", true), at("0.0.0.0:443", false)),
            (at("[::]:443", false), at("0.0.0.0:80", false)),
            (at("[2001:db8::1]:443", false), at("0.0.0.0:443", false)),
            (
                at("[2001:db8::1]:443", false),
                at("[2001:db8::2]:443", false),
            ),
            (at("0.0.0.0:443", false), at("[2001:db8::1]:443", false)),
            (at("[::]:0", false), at("0.0.0.0:0", false)),
        ] {
            assert!(!sockets_clash(a, b), "{a:?} {b:?}");
            assert!(!sockets_clash(b, a), "{b:?} {a:?}");
        }
    }

    #[test]
    fn path_prefixes_match_whole_segments() {
        let pypi = PathPrefix::try_from("/pypi".to_owned()).unwrap();
        assert_eq!(pypi.strip("/pypi"), Some("/"));
        assert_eq!(pypi.strip("/pypi/simple/"), Some("/simple/"));
        assert_eq!(pypi.strip("/pypix"), None);
        assert_eq!(pypi.strip("/npm"), None);
        assert_eq!(PathPrefix::default().strip("/x"), Some("/x"));
    }
}
