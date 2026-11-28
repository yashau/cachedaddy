//! The SHA-256 digest that names every stored object.

use std::fmt;
use std::str::FromStr;

use crate::Error;

/// The SHA-256 of an object's bytes. Every blob is stored once under its digest, whichever caches
/// refer to it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest([u8; 32]);

impl Digest {
    /// Wraps the 32 bytes of a SHA-256 output.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The 32 bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The object key every blob store uses: `sha256/<2 hex>/<2 hex>/<64 hex>`.
    #[must_use]
    pub fn object_key(&self) -> String {
        let hex = self.to_string();
        format!("sha256/{}/{}/{hex}", &hex[..2], &hex[2..4])
    }
}

impl fmt::Display for Digest {
    /// Lowercase hex, 64 characters.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sha256:{self}")
    }
}

impl FromStr for Digest {
    type Err = Error;

    /// Parses 64 hex characters, either case.
    fn from_str(hex: &str) -> Result<Self, Error> {
        let invalid = || Error::Invalid(format!("not a SHA-256 hex digest: {hex:?}"));
        // Checked up front: `from_str_radix` alone would also take a sign (`+f`).
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let value = |b: u8| match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            _ => b - b'A' + 10,
        };
        let mut bytes = [0; 32];
        let (pairs, _) = hex.as_bytes().as_chunks::<2>();
        for (byte, &[high, low]) in bytes.iter_mut().zip(pairs) {
            *byte = value(high) << 4 | value(low);
        }
        Ok(Self(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::Digest;

    /// SHA-256 of the empty string.
    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn hex_round_trips() {
        let digest: Digest = EMPTY.parse().unwrap();
        assert_eq!(digest.as_bytes()[0], 0xe3);
        assert_eq!(digest.to_string(), EMPTY);
        assert_eq!(EMPTY.to_uppercase().parse::<Digest>().unwrap(), digest);
    }

    #[test]
    fn rejects_wrong_length_and_non_hex() {
        let signed = format!("+{}", &EMPTY[1..]);
        for bad in [
            "",
            &EMPTY[1..],
            &format!("{EMPTY}0"),
            &EMPTY.replace('e', "g"),
            &signed,
        ] {
            assert!(bad.parse::<Digest>().is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn object_key_fans_out_by_the_first_two_bytes() {
        let digest: Digest = EMPTY.parse().unwrap();
        assert_eq!(digest.object_key(), format!("sha256/e3/b0/{EMPTY}"));
    }
}
