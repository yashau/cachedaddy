//! A registry file read for what the cache needs of it: the releases of a package resource,
//! each with its outer checksum (the SHA-256 of its tarball) and its release time
//! (hexpm/specifications: *Registry v2*, `registry/signed.proto` and `registry/package.proto`).
//!
//! A registry file is gzipped protobuf: a `Signed` message whose `payload` (field 1) is the
//! `Package`. The signature is the client's to verify; the cache serves the file as upstream
//! wrote it, and only reads it here. Only the fields named below are read; every other field
//! (dependencies, retirements, advisories, signatures) is skipped by its wire type.

use std::io::Read as _;
use std::time::{Duration, SystemTime};

use flate2::read::GzDecoder;

/// The most a registry file may decompress to. The largest package resource of Hex.pm is a few
/// hundred kilobytes; Hex's own client limits a registry response to 16 MiB.
const MAX_DECODED: u64 = 32 << 20;

/// One release of a package resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    /// `Release.version` (field 1).
    pub version: String,
    /// `Release.outer_checksum` (field 5): the SHA-256 of the tarball; absent in files written
    /// before it was added.
    pub outer_checksum: Option<[u8; 32]>,
    /// `Release.published_at` (field 7), a `Timestamp`; absent in older files.
    pub published_at: Option<SystemTime>,
}

/// Why a file cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unreadable(pub &'static str);

/// One field of a protobuf message.
enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    /// A fixed 32- or 64-bit value, never read here.
    Fixed,
}

/// The fields of a protobuf message, in order: its field number and value. Groups (wire types
/// 3 and 4, unused by every registry message) are refused.
struct Fields<'a> {
    rest: &'a [u8],
}

fn varint(bytes: &mut &[u8]) -> Result<u64, Unreadable> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes
            .split_first()
            .ok_or(Unreadable("a varint runs past the end"))?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Ok(value);
        }
    }
    Err(Unreadable("a varint longer than ten bytes"))
}

impl<'a> Iterator for Fields<'a> {
    type Item = Result<(u64, Value<'a>), Unreadable>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let field = (|| {
            let key = varint(&mut self.rest)?;
            let value = match key & 7 {
                0 => Value::Varint(varint(&mut self.rest)?),
                1 | 5 => {
                    let size = if key & 7 == 1 { 8 } else { 4 };
                    self.rest = self
                        .rest
                        .get(size..)
                        .ok_or(Unreadable("a fixed value runs past the end"))?;
                    Value::Fixed
                }
                2 => {
                    let size = usize::try_from(varint(&mut self.rest)?)
                        .map_err(|_| Unreadable("a length too large"))?;
                    if size > self.rest.len() {
                        return Err(Unreadable("a length runs past the end"));
                    }
                    let (bytes, rest) = self.rest.split_at(size);
                    self.rest = rest;
                    Value::Bytes(bytes)
                }
                _ => return Err(Unreadable("an unknown wire type")),
            };
            Ok((key >> 3, value))
        })();
        if field.is_err() {
            // Stop after the first error: the rest cannot be framed.
            self.rest = &[];
        }
        Some(field)
    }
}

const fn fields(message: &[u8]) -> Fields<'_> {
    Fields { rest: message }
}

/// The file's protobuf: gunzipped when it starts with gzip's magic (every registry file does,
/// unless an upstream sent it with a `Content-Encoding` the core removed), bounded.
fn decoded(body: &[u8]) -> Result<Vec<u8>, Unreadable> {
    if !body.starts_with(&[0x1f, 0x8b]) {
        return Ok(body.to_vec());
    }
    let mut decoded = Vec::new();
    GzDecoder::new(body)
        .take(MAX_DECODED + 1)
        .read_to_end(&mut decoded)
        .map_err(|_| Unreadable("not gzip"))?;
    if decoded.len() as u64 > MAX_DECODED {
        return Err(Unreadable("larger than 32 MiB decoded"));
    }
    Ok(decoded)
}

/// A `Timestamp`: `seconds` (field 1) and `nanos` (field 2), before 1970 read as none.
fn timestamp(message: &[u8]) -> Result<Option<SystemTime>, Unreadable> {
    let (mut seconds, mut nanos) = (None, 0u64);
    for field in fields(message) {
        match field? {
            (1, Value::Varint(value)) => seconds = Some(value),
            (2, Value::Varint(value)) => nanos = value,
            _ => {}
        }
    }
    Ok(seconds
        .filter(|seconds| i64::try_from(*seconds).is_ok())
        .and_then(|seconds| {
            SystemTime::UNIX_EPOCH
                .checked_add(Duration::from_secs(seconds))?
                .checked_add(Duration::from_nanos(nanos.min(999_999_999)))
        }))
}

fn release(message: &[u8]) -> Result<Release, Unreadable> {
    let mut release = Release {
        version: String::new(),
        outer_checksum: None,
        published_at: None,
    };
    for field in fields(message) {
        match field? {
            (1, Value::Bytes(version)) => {
                std::str::from_utf8(version)
                    .map_err(|_| Unreadable("a version that is not UTF-8"))?
                    .clone_into(&mut release.version);
            }
            (5, Value::Bytes(checksum)) => {
                release.outer_checksum = Some(
                    checksum
                        .try_into()
                        .map_err(|_| Unreadable("an outer checksum that is not 32 bytes"))?,
                );
            }
            (7, Value::Bytes(time)) => release.published_at = timestamp(time)?,
            _ => {}
        }
    }
    Ok(release)
}

/// The package resource in `body` (`/packages/<name>` as served): its name and its releases.
///
/// # Errors
///
/// [`Unreadable`] if it is not a gzipped `Signed` message holding a `Package`.
pub(crate) fn package(body: &[u8]) -> Result<(String, Vec<Release>), Unreadable> {
    let signed = decoded(body)?;
    let mut payload = None;
    for field in fields(&signed) {
        if let (1, Value::Bytes(bytes)) = field? {
            payload = Some(bytes);
        }
    }
    let payload = payload.ok_or(Unreadable("a signed message without a payload"))?;
    let (mut name, mut releases) = (None, Vec::new());
    for field in fields(payload) {
        match field? {
            (1, Value::Bytes(message)) => releases.push(release(message)?),
            (2, Value::Bytes(bytes)) => {
                name = Some(
                    std::str::from_utf8(bytes)
                        .map_err(|_| Unreadable("a name that is not UTF-8"))?
                        .to_owned(),
                );
            }
            _ => {}
        }
    }
    Ok((
        name.ok_or(Unreadable("a package without a name"))?,
        releases,
    ))
}

/// A gzipped `Signed` message around `payload`, and the protobuf encoders the tests build
/// registry files with.
#[cfg(test)]
pub(crate) mod encode {
    use std::io::Write as _;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn varint(out: &mut Vec<u8>, mut value: u64) {
        while value >= 0x80 {
            out.push(u8::try_from(value & 0x7f).unwrap() | 0x80);
            value >>= 7;
        }
        out.push(u8::try_from(value).unwrap());
    }

    /// Field `number` as a varint.
    pub(crate) fn uint(out: &mut Vec<u8>, number: u64, value: u64) {
        varint(out, number << 3);
        varint(out, value);
    }

    /// Field `number` as bytes.
    pub(crate) fn bytes(out: &mut Vec<u8>, number: u64, value: &[u8]) {
        varint(out, number << 3 | 2);
        varint(out, value.len() as u64);
        out.extend_from_slice(value);
    }

    /// A `Release`; `published` in Unix seconds.
    pub(crate) fn release(version: &str, outer: Option<&[u8]>, published: Option<u64>) -> Vec<u8> {
        let mut out = Vec::new();
        bytes(&mut out, 1, version.as_bytes());
        bytes(&mut out, 2, &[7; 32]);
        let mut dependency = Vec::new();
        bytes(&mut dependency, 1, b"telemetry");
        bytes(&mut dependency, 2, b"~> 1.0");
        uint(&mut dependency, 3, 1);
        bytes(&mut out, 3, &dependency);
        if let Some(outer) = outer {
            bytes(&mut out, 5, outer);
        }
        if let Some(seconds) = published {
            let mut time = Vec::new();
            uint(&mut time, 1, seconds);
            uint(&mut time, 2, 5);
            bytes(&mut out, 7, &time);
        }
        out
    }

    /// A package resource as a repository serves it: gzipped, signed, the package inside.
    pub(crate) fn package(name: &str, releases: &[Vec<u8>]) -> Vec<u8> {
        let mut payload = Vec::new();
        for release in releases {
            bytes(&mut payload, 1, release);
        }
        bytes(&mut payload, 2, name.as_bytes());
        bytes(&mut payload, 3, b"hexpm");
        let mut signed = Vec::new();
        bytes(&mut signed, 1, &payload);
        bytes(&mut signed, 2, &[0x5a; 256]);
        let mut signature = Vec::new();
        bytes(&mut signature, 1, &[1; 32]);
        bytes(&mut signature, 2, &[2; 70]);
        bytes(&mut signed, 3, &signature);
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&signed).unwrap();
        gz.finish().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::{Unreadable, encode, package};

    #[test]
    fn reads_each_release_with_its_checksum_and_time() {
        let file = encode::package(
            "demo",
            &[
                encode::release("1.0.0", Some(&[0xab; 32]), Some(1_700_000_000)),
                encode::release("1.1.0-rc.0", None, None),
            ],
        );
        let (name, releases) = package(&file).unwrap();
        assert_eq!(name, "demo");
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0].version, "1.0.0");
        assert_eq!(releases[0].outer_checksum, Some([0xab; 32]));
        assert_eq!(
            releases[0].published_at,
            Some(SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 5))
        );
        assert_eq!(releases[1].version, "1.1.0-rc.0");
        assert_eq!(releases[1].outer_checksum, None);
        assert_eq!(releases[1].published_at, None);
    }

    #[test]
    fn refuses_what_is_not_a_package_resource() {
        let gz = |bytes: &[u8]| {
            use std::io::Write as _;
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gz.write_all(bytes).unwrap();
            gz.finish().unwrap()
        };
        let mut short_checksum = Vec::new();
        encode::bytes(&mut short_checksum, 5, &[1; 31]);
        let mut payload = Vec::new();
        encode::bytes(&mut payload, 1, &short_checksum);
        encode::bytes(&mut payload, 2, b"demo");
        let mut signed = Vec::new();
        encode::bytes(&mut signed, 1, &payload);
        for (body, why) in [
            (gz(&[0x0a, 0x05, 1]), "a length runs past the end"),
            (gz(&[0x0b]), "an unknown wire type"),
            (gz(&[0x08; 11]), "a varint runs past the end"),
            (gz(&[0x10, 1]), "a signed message without a payload"),
            (gz(&[0x0a, 0]), "a package without a name"),
            (gz(&signed), "an outer checksum that is not 32 bytes"),
            (b"\x1f\x8b not gzip".to_vec(), "not gzip"),
        ] {
            assert_eq!(package(&body), Err(Unreadable(why)));
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "inflates 33 MiB, minutes under Miri")]
    fn a_file_that_decompresses_past_the_limit_is_refused() {
        use std::io::Write as _;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        let zeros = vec![0u8; 1 << 20];
        for _ in 0..33 {
            gz.write_all(&zeros).unwrap();
        }
        let bomb = gz.finish().unwrap();
        assert!(bomb.len() < 100 << 10);
        assert_eq!(
            package(&bomb),
            Err(Unreadable("larger than 32 MiB decoded"))
        );
    }

    #[test]
    fn an_uncoded_file_is_read_too() {
        let mut payload = Vec::new();
        encode::bytes(&mut payload, 2, b"demo");
        let mut signed = Vec::new();
        encode::bytes(&mut signed, 1, &payload);
        assert_eq!(package(&signed).unwrap(), ("demo".to_owned(), Vec::new()));
    }
}
