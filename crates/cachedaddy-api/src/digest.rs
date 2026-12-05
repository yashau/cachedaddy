//! The SHA-256 digest that names every stored object.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};
use std::str::FromStr;

use crate::Error;

/// The SHA-256 of an object's bytes. Every blob is stored once under its digest, whichever caches
/// refer to it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Digest([u8; 32]);

/// Its 32 bytes, in one write ([`ByDigest`] takes 8 of them).
impl Hash for Digest {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write(&self.0);
    }
}

/// Hashes a [`Digest`] by 8 of its bytes. A SHA-256 output is already uniform, and no client can
/// choose one without a preimage, so hashing it again buys nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct ByDigest;

impl BuildHasher for ByDigest {
    type Hasher = DigestHasher;

    fn build_hasher(&self) -> DigestHasher {
        DigestHasher(0)
    }
}

/// [`ByDigest`]'s hasher.
#[derive(Debug)]
pub struct DigestHasher(u64);

impl Hasher for DigestHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    /// A digest's 32 bytes. Anything else is not a [`Digest`]: a bug, caught in tests; built
    /// without debug assertions, its bytes are folded in, so a map stays correct.
    fn write(&mut self, bytes: &[u8]) {
        if let Some((first, _)) = bytes.split_first_chunk::<8>()
            && bytes.len() == 32
        {
            self.0 = u64::from_le_bytes(*first);
            return;
        }
        debug_assert!(false, "ByDigest hashes only a Digest");
        for byte in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// A map keyed by digests, hashed by [`ByDigest`].
pub type DigestMap<V> = HashMap<Digest, V, ByDigest>;

/// A set of digests, hashed by [`ByDigest`].
pub type DigestSet = HashSet<Digest, ByDigest>;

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

impl Digest {
    /// Appends the lowercase hex (64 characters) to `out`, as [`fmt::Display`] writes it,
    /// without the formatting machinery.
    pub fn push_hex(&self, out: &mut String) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        out.reserve(64);
        for byte in self.0 {
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
}

impl fmt::Display for Digest {
    /// Lowercase hex, 64 characters.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Into one buffer, written once: a write per byte cost a fiftieth of a small hit.
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut text = [0u8; 64];
        for (pair, byte) in text.as_chunks_mut::<2>().0.iter_mut().zip(self.0) {
            pair[0] = HEX[usize::from(byte >> 4)];
            pair[1] = HEX[usize::from(byte & 0x0f)];
        }
        f.write_str(std::str::from_utf8(&text).map_err(|_| fmt::Error)?)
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

/// A hash algorithm a [`Checksum`] is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Algorithm {
    /// MD5: weak, for integrity only, never for security (anyone can make two bodies with one
    /// MD5). Only a protocol that lists it in
    /// [`Protocol::checksum_algorithms`](crate::Protocol::checksum_algorithms) has its MD5
    /// checksums checked, and only for an ecosystem whose own documents name nothing stronger
    /// (a Conan revision's `conanmanifest.txt`). Never read from a digest's length
    /// ([`Checksum::from_hex`]) or a Subresource Integrity value: [`Checksum::md5_from_hex`]
    /// alone makes one.
    Md5,
    /// SHA-1: npm's `shasum`, Maven's `.sha1` and `x-checksum-sha1`.
    Sha1,
    /// SHA-256: the content address, and the digest most ecosystems publish.
    Sha256,
    /// SHA-512: npm's `integrity`, Maven's `.sha512`.
    Sha512,
}

impl Algorithm {
    /// The strong algorithms, every one but [`Algorithm::Md5`]: those a protocol's checksums may
    /// be in unless it says otherwise.
    pub const STRONG: [Self; 3] = [Self::Sha1, Self::Sha256, Self::Sha512];

    /// The length of its output in bytes.
    #[must_use]
    pub const fn output_len(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha512 => 64,
        }
    }
}

/// A digest a body must hash to, in one of the [`Algorithm`]s: what a plan, an upstream's answer
/// or a checksum file names. The core hashes a body with every algorithm its checksums use while
/// it streams, and stores it only if every one matches (R21). The content address stays the
/// body's SHA-256 ([`Digest`]) whatever these are.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Checksum {
    /// The algorithm.
    pub algorithm: Algorithm,
    /// The digest, [`Algorithm::output_len`] bytes.
    pub value: Vec<u8>,
}

impl fmt::Debug for Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}:", self.algorithm)?;
        for byte in &self.value {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl From<Digest> for Checksum {
    fn from(digest: Digest) -> Self {
        Self {
            algorithm: Algorithm::Sha256,
            value: digest.0.to_vec(),
        }
    }
}

impl Checksum {
    /// A digest in hex, either case, its algorithm told by its length (40, 64 or 128 digits).
    #[must_use]
    pub fn from_hex(hex: &str) -> Option<Self> {
        let algorithm = match hex.len() {
            40 => Algorithm::Sha1,
            64 => Algorithm::Sha256,
            128 => Algorithm::Sha512,
            _ => return None,
        };
        Self::in_hex(algorithm, hex)
    }

    /// `hex`, of an even length, as a digest in `algorithm`.
    fn in_hex(algorithm: Algorithm, hex: &str) -> Option<Self> {
        let digit = |b: u8| char::from(b).to_digit(16);
        let value = hex
            .as_bytes()
            .chunks(2)
            .map(|pair| u8::try_from(digit(pair[0])? << 4 | digit(pair[1])?).ok())
            .collect::<Option<Vec<u8>>>()?;
        Some(Self { algorithm, value })
    }

    /// An MD5 in hex (32 digits, either case), for a protocol that lists [`Algorithm::Md5`] in
    /// its checksum algorithms. Never guessed from a digest's length: 32 hex digits are an MD5
    /// only where the ecosystem's own document says so.
    #[must_use]
    pub fn md5_from_hex(hex: &str) -> Option<Self> {
        if hex.len() != 32 {
            return None;
        }
        Self::in_hex(Algorithm::Md5, hex)
    }

    /// The digests of a Subresource Integrity value (`sha512-<base64>`, several separated by
    /// spaces, as npm's `dist.integrity` and pacote's `pacote-integrity` write them): each in a
    /// known algorithm whose base64 decodes to its length. Options after a `?` are ignored.
    #[must_use]
    pub fn from_sri(value: &str) -> Vec<Self> {
        value
            .split_ascii_whitespace()
            .filter_map(|item| {
                let (name, rest) = item.split_once('-')?;
                let algorithm = match name.to_ascii_lowercase().as_str() {
                    "sha1" => Algorithm::Sha1,
                    "sha256" => Algorithm::Sha256,
                    "sha512" => Algorithm::Sha512,
                    _ => return None,
                };
                let encoded = rest.split('?').next().unwrap_or_default();
                let value = base64(encoded)?;
                (value.len() == algorithm.output_len()).then_some(Self { algorithm, value })
            })
            .collect()
    }
}

/// Standard base64 (RFC 4648 section 4), padded or not.
fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0;
    for byte in text.trim_end_matches('=').bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = buffer << 6 | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from(buffer >> bits & 0xff).ok()?);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use std::hash::{BuildHasher, Hasher};

    use super::{Algorithm, ByDigest, Checksum, Digest, DigestMap};

    #[test]
    fn a_digest_hashes_by_its_first_8_bytes() {
        let digest = Digest::from_bytes(std::array::from_fn(|n| u8::try_from(n).unwrap()));
        assert_eq!(
            ByDigest.hash_one(digest),
            u64::from_le_bytes([0, 1, 2, 3, 4, 5, 6, 7])
        );
        let mut map = DigestMap::default();
        map.insert(digest, 1);
        assert_eq!(map.get(&Digest::from_bytes(*digest.as_bytes())), Some(&1));
        assert_eq!(map.get(&Digest::from_bytes([9; 32])), None);
    }

    #[test]
    #[should_panic = "ByDigest hashes only a Digest"]
    fn by_digest_refuses_anything_but_a_digest() {
        ByDigest.build_hasher().write(b"not a digest");
    }

    #[test]
    fn hex_is_appended_as_displayed() {
        let digest =
            Digest::from_bytes(std::array::from_fn(|n| u8::try_from(n * 9 % 256).unwrap()));
        let mut text = String::from("x");
        digest.push_hex(&mut text);
        assert_eq!(text, format!("x{digest}"));
    }

    #[test]
    fn checksums_read_hex_and_sri() {
        let sha1 = Checksum::from_hex("A9993E364706816ABA3E25717850C26C9CD0D89D").unwrap();
        assert_eq!(sha1.algorithm, Algorithm::Sha1);
        assert_eq!(sha1.value[0], 0xa9);
        assert_eq!(
            Checksum::from_hex(EMPTY).unwrap().algorithm,
            Algorithm::Sha256
        );
        assert!(Checksum::from_hex("abc").is_none());
        assert!(Checksum::from_hex(&"g".repeat(40)).is_none());
        // npm's integrity for the empty string, in SHA-512, and two at once.
        let empty = "sha512-z4PhNX7vuL3xVChQ1m2AB9Yg5AULVxXcg/SpIdNs6c5H0NE8XYXysP+DGNKHfuwvY7kxvUdBeoGlODJ6+SfaPg==";
        let read = Checksum::from_sri(empty);
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].algorithm, Algorithm::Sha512);
        // SHA-512 of the empty string, in hex.
        let hex = "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e";
        assert_eq!(read[0], Checksum::from_hex(hex).unwrap());
        let two = format!("sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk= {empty}?opt");
        assert_eq!(Checksum::from_sri(&two).len(), 2);
        assert_eq!(
            Checksum::from_sri("md5-1B2M2Y8AsgTpgAmY7PhCfg== sha512-short"),
            []
        );
        let digest: Digest = EMPTY.parse().unwrap();
        assert_eq!(Checksum::from(digest), Checksum::from_hex(EMPTY).unwrap());
    }

    #[test]
    fn an_md5_is_read_only_when_asked_for() {
        // MD5 of the empty string.
        let hex = "D41D8CD98F00B204E9800998ECF8427E";
        let md5 = Checksum::md5_from_hex(hex).unwrap();
        assert_eq!(md5.algorithm, Algorithm::Md5);
        assert_eq!(md5.value.len(), Algorithm::Md5.output_len());
        assert_eq!(md5.value[0], 0xd4);
        // Never guessed from a length, and never anything but 32 hex digits.
        assert!(Checksum::from_hex(hex).is_none());
        assert!(Checksum::md5_from_hex(&hex[1..]).is_none());
        assert!(Checksum::md5_from_hex(&hex.replace('D', "g")).is_none());
        assert!(Checksum::md5_from_hex(&"a".repeat(40)).is_none());
        assert!(!Algorithm::STRONG.contains(&Algorithm::Md5));
    }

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
