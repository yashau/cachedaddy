//! A client's address as the access line writes it, without `fmt` for IPv4.
//!
//! `IpAddr`'s `Display` goes through the formatting machinery for each of an IPv4 address's four
//! numbers, a tenth of what an access line cost; these digits are written directly. IPv6 still
//! uses `Display`, so the text is the same either way.

use std::fmt::Write as _;
use std::net::IpAddr;

/// The text of an address: at most 45 bytes (an IPv6 address with an IPv4 tail).
pub(super) struct AddrText {
    len: usize,
    bytes: [u8; 45],
}

impl AddrText {
    pub(super) fn new(address: IpAddr) -> Self {
        let mut text = Self {
            len: 0,
            bytes: [0; 45],
        };
        match address {
            IpAddr::V4(v4) => {
                for (n, octet) in v4.octets().into_iter().enumerate() {
                    if n > 0 {
                        text.push(b'.');
                    }
                    if octet >= 100 {
                        text.push(b'0' + octet / 100);
                    }
                    if octet >= 10 {
                        text.push(b'0' + octet / 10 % 10);
                    }
                    text.push(b'0' + octet % 10);
                }
            }
            // Fits: `Display` writes at most 45 bytes of an IPv6 address.
            IpAddr::V6(v6) => {
                let _ = write!(text, "{v6}");
            }
        }
        text
    }

    pub(super) fn as_str(&self) -> &str {
        // Only ASCII is written.
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }

    fn push(&mut self, byte: u8) {
        if let Some(slot) = self.bytes.get_mut(self.len) {
            *slot = byte;
            self.len += 1;
        }
    }
}

impl std::fmt::Write for AddrText {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        let end = self.len + text.len();
        let slot = self.bytes.get_mut(self.len..end).ok_or(std::fmt::Error)?;
        slot.copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use super::AddrText;

    #[test]
    fn an_address_reads_as_its_display() {
        let mut addresses: Vec<IpAddr> = Vec::new();
        for octet in 0..=255 {
            addresses.push(Ipv4Addr::new(octet, 255 - octet, octet / 3, 7).into());
        }
        addresses.extend([
            IpAddr::from(Ipv4Addr::UNSPECIFIED),
            Ipv4Addr::BROADCAST.into(),
            Ipv4Addr::new(10, 100, 1, 99).into(),
            Ipv6Addr::LOCALHOST.into(),
            Ipv6Addr::UNSPECIFIED.into(),
            "2001:db8::8a2e:370:7334".parse().unwrap(),
            "::ffff:192.0.2.128".parse().unwrap(),
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff".parse().unwrap(),
            "fe80::1:2:3:4".parse().unwrap(),
        ]);
        for address in addresses {
            assert_eq!(AddrText::new(address).as_str(), address.to_string());
        }
    }
}
