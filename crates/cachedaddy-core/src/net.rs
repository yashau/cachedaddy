//! Address prefixes, hostnames and path prefixes: what allowlists and routes are written in.

use std::fmt;
use std::net::IpAddr;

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

/// Why `address` is not a public unicast address, or `None` if it is one: what a redirect to
/// another host may reach without `fetch.redirect_private`. IPv4: this network (`0.0.0.0/8`),
/// loopback, private (RFC 1918), shared (`100.64.0.0/10`, carrier NAT and some clouds' metadata),
/// link-local (`169.254.0.0/16`, cloud metadata), IETF protocol assignments (`192.0.0.0/24`),
/// benchmarking (`198.18.0.0/15`), multicast, reserved (`240.0.0.0/4`) and broadcast. IPv6:
/// unspecified, loopback, unique local (`fc00::/7`), link-local (`fe80::/10`), site-local
/// (`fec0::/10`) and multicast; an IPv4 address inside IPv6 (mapped `::ffff:0:0/96`, NAT64
/// `64:ff9b::/96`) counts as that IPv4 address.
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
                [0, 0, 0, 0, 0, 0xffff, ..] | [0x64, 0xff9b, 0, 0, 0, 0, ..] => {
                    Some(std::net::Ipv4Addr::from(
                        (u32::from(segments[6]) << 16) | u32::from(segments[7]),
                    ))
                }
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
            } else if v6.is_multicast() {
                "multicast"
            } else {
                return None;
            };
            Some(reason)
        }
    }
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
        let address: IpAddr = address.parse().map_err(|_| invalid())?;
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

    use super::{AddrPrefix, PathPrefix, allowed, not_public};

    fn prefix(text: &str) -> AddrPrefix {
        AddrPrefix::try_from(text.to_owned()).unwrap()
    }

    fn ip(text: &str) -> IpAddr {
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
    fn path_prefixes_match_whole_segments() {
        let pypi = PathPrefix::try_from("/pypi".to_owned()).unwrap();
        assert_eq!(pypi.strip("/pypi"), Some("/"));
        assert_eq!(pypi.strip("/pypi/simple/"), Some("/simple/"));
        assert_eq!(pypi.strip("/pypix"), None);
        assert_eq!(pypi.strip("/npm"), None);
        assert_eq!(PathPrefix::default().strip("/x"), Some("/x"));
    }
}
