//! A repository's sync database, `<repo>.db`: a tar archive (`repo-add` writes it gzip-compressed
//! by default, or zstd, or plain) holding one directory per package, `<name>-<version>-<release>/`,
//! with a `desc` file of `%FIELD%` sections. Read here for one thing: the `%SHA256SUM%` of the
//! package whose `%FILENAME%` a request names, so the cache verifies the package against it.
//!
//! The archive is decoded as a stream and read only up to that package's `desc`: nothing but the
//! current entry is held, and only a `desc` in a directory the file name could belong to is read.

use std::io::{self, Read};

use cachedaddy_api::{Algorithm, Checksum};
use flate2::read::MultiGzDecoder;

/// The most a database may decode to: Arch Linux's largest, `extra.db`, decodes to some tens of
/// megabytes, so this only stops an archive that would not end.
pub(crate) const MAX_DECODED: u64 = 1 << 30;

/// The most one `desc` (or one pax header, or GNU long name) may hold: a few kilobytes in
/// practice.
const MAX_ENTRY: u64 = 1 << 20;

const BLOCK: usize = 512;

/// The `%SHA256SUM%` the database gives the package file `filename`, when its `desc` names that
/// `%FILENAME%`. `None` for a database that cannot be read (an unknown compression, not a tar
/// archive, cut short), a package it does not list, or no SHA-256 for it, which leaves the
/// package unverified rather than refused.
#[must_use]
pub fn sha256(database: &[u8], filename: &str) -> Option<Checksum> {
    let mut archive = decoder(database)?.take(MAX_DECODED);
    let mut long_name: Option<String> = None;
    let mut header = [0u8; BLOCK];
    loop {
        archive.read_exact(&mut header).ok()?;
        if header.iter().all(|&b| b == 0) {
            return None;
        }
        let size = octal(&header[124..136])?;
        let padded = size.div_ceil(BLOCK as u64) * BLOCK as u64;
        let name = long_name.take().unwrap_or_else(|| ustar_name(&header));
        match header[156] {
            // A pax extended header: its `path` names the next entry.
            b'x' => {
                let records = read(&mut archive, size, padded)?;
                long_name = pax_path(&records);
            }
            // A GNU long name: the next entry's name.
            b'L' => {
                let bytes = read(&mut archive, size, padded)?;
                let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                long_name = Some(String::from_utf8_lossy(&bytes[..end]).into_owned());
            }
            b'0' | 0 if wanted(&name, filename) => {
                let desc = read(&mut archive, size, padded)?;
                if let Some(checksum) = desc_sha256(&desc, filename) {
                    return Some(checksum);
                }
            }
            _ => skip(&mut archive, padded)?,
        }
    }
}

/// The archive's bytes, decoded by their magic number: gzip, zstd, or a plain tar archive.
fn decoder(database: &[u8]) -> Option<Box<dyn Read + '_>> {
    match database {
        [0x1f, 0x8b, ..] => Some(Box::new(MultiGzDecoder::new(database))),
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Some(Box::new(
            ruzstd::decoding::StreamingDecoder::new(database).ok()?,
        )),
        _ if database.len() >= BLOCK && &database[257..262] == b"ustar" => Some(Box::new(database)),
        _ => None,
    }
}

/// Whether an entry is the `desc` of a package `filename` could be: in `<name>-<version>-<release>/`
/// where the file name is `<name>-<version>-<release>-<arch>.pkg.tar...`.
fn wanted(entry: &str, filename: &str) -> bool {
    entry
        .strip_suffix("/desc")
        .and_then(|directory| filename.strip_prefix(directory))
        .is_some_and(|rest| rest.starts_with('-') && !rest.contains('/'))
}

/// An entry's name from a ustar header: `prefix/name`, or `name` alone.
fn ustar_name(header: &[u8; BLOCK]) -> String {
    let field = |bytes: &[u8]| {
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    };
    let name = field(&header[..100]);
    // POSIX ustar only: the old GNU format ("ustar  ") keeps times where the prefix would be.
    if &header[257..263] == b"ustar\0" {
        let prefix = field(&header[345..500]);
        if !prefix.is_empty() {
            return format!("{prefix}/{name}");
        }
    }
    name
}

/// A tar size field: octal digits, padded with spaces or NULs. The base-256 form (for sizes past
/// 8 GiB) is refused: no database entry is that large.
fn octal(field: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(field).ok()?;
    let digits = text.trim_matches(|c: char| c == ' ' || c == '\0');
    if digits.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(digits, 8).ok()
}

/// An entry's data, `size` bytes of `padded`, at most [`MAX_ENTRY`].
fn read(archive: &mut impl Read, size: u64, padded: u64) -> Option<Vec<u8>> {
    if size > MAX_ENTRY {
        return None;
    }
    let mut data = vec![0; usize::try_from(padded).ok()?];
    archive.read_exact(&mut data).ok()?;
    data.truncate(usize::try_from(size).ok()?);
    Some(data)
}

fn skip(archive: &mut impl Read, padded: u64) -> Option<()> {
    let skipped = io::copy(&mut archive.take(padded), &mut io::sink()).ok()?;
    (skipped == padded).then_some(())
}

/// The `path` of pax extended header records, `<length> <key>=<value>\n` each.
fn pax_path(records: &[u8]) -> Option<String> {
    let mut rest = records;
    let mut path = None;
    while !rest.is_empty() {
        let space = rest.iter().position(|&b| b == b' ')?;
        let length: usize = std::str::from_utf8(&rest[..space]).ok()?.parse().ok()?;
        if length <= space || length > rest.len() {
            return path;
        }
        let record = &rest[space + 1..length];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(value) = record.strip_prefix(b"path=") {
            path = Some(String::from_utf8_lossy(value).into_owned());
        }
        rest = &rest[length..];
    }
    path
}

/// The SHA-256 a `desc` gives, if its `%FILENAME%` is `filename`. A `desc` is `%FIELD%` lines,
/// each followed by its values, one per line, and a blank line.
fn desc_sha256(desc: &[u8], filename: &str) -> Option<Checksum> {
    let text = std::str::from_utf8(desc).ok()?;
    let mut field = "";
    let (mut named, mut sha256) = (None, None);
    for line in text.lines() {
        if line.is_empty() {
            field = "";
        } else if line.len() > 2 && line.starts_with('%') && line.ends_with('%') {
            field = line;
        } else {
            match field {
                "%FILENAME%" => named = Some(line),
                "%SHA256SUM%" => sha256 = Some(line),
                _ => {}
            }
        }
    }
    if named? != filename {
        return None;
    }
    Checksum::from_hex(sha256?.trim()).filter(|checksum| checksum.algorithm == Algorithm::Sha256)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write as _;

    use cachedaddy_api::Checksum;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::sha256;

    pub(crate) const SHA: &str = "4f91ba38153532356274486d93c1d5c94d6f3781c0a2ef59bc3994f2164a8ba1";

    /// One ustar header and its padded data; a name past 100 bytes goes in a pax header first.
    fn entry(archive: &mut Vec<u8>, name: &str, kind: u8, data: &[u8]) {
        if name.len() > 100 {
            let body = format!(" path={name}\n");
            let mut length = body.len() + 1;
            while length != body.len() + length.to_string().len() {
                length = body.len() + length.to_string().len();
            }
            let record = format!("{length}{body}");
            entry(archive, "PaxHeader/x", b'x', record.as_bytes());
            entry(archive, &name[..100], kind, data);
            return;
        }
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..108].copy_from_slice(b"0000644\0");
        header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        header[156] = kind;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[148..156].copy_from_slice(b"        ");
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        archive.extend_from_slice(&header);
        archive.extend_from_slice(data);
        archive.resize(archive.len().div_ceil(512) * 512, 0);
    }

    pub(crate) fn desc(name: &str, version: &str, filename: &str, sha256: &str) -> String {
        format!(
            "%FILENAME%\n{filename}\n\n%NAME%\n{name}\n\n%BASE%\n{name}\n\n%VERSION%\n{version}\n\n\
             %DESC%\nA package\n\n%CSIZE%\n1024\n\n%MD5SUM%\n0123456789abcdef0123456789abcdef\n\n\
             %SHA256SUM%\n{sha256}\n\n%PGPSIG%\niQEzBAABCAAdFiEE\n\n%ARCH%\nx86_64\n\n"
        )
    }

    /// A plain tar database of these `(name, version, file name, sha256)` packages.
    pub(crate) fn tar(packages: &[(&str, &str, &str, &str)]) -> Vec<u8> {
        let mut archive = Vec::new();
        for (name, version, filename, sum) in packages {
            let directory = format!("{name}-{version}");
            entry(&mut archive, &format!("{directory}/"), b'5', b"");
            entry(
                &mut archive,
                &format!("{directory}/desc"),
                b'0',
                desc(name, version, filename, sum).as_bytes(),
            );
        }
        archive.extend_from_slice(&[0; 1024]);
        archive
    }

    pub(crate) fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    /// The same bytes as one zstd frame of raw (uncompressed) blocks, which every decoder reads.
    fn zstd(bytes: &[u8]) -> Vec<u8> {
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd];
        // Frame header: single segment, 4-byte content size.
        frame.push(0b1010_0000);
        frame.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
        let chunks: Vec<&[u8]> = bytes.chunks(100_000).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let last = u32::from(i + 1 == chunks.len());
            let header = last | (u32::try_from(chunk.len()).unwrap() << 3);
            frame.extend_from_slice(&header.to_le_bytes()[..3]);
            frame.extend_from_slice(chunk);
        }
        frame
    }

    const OTHER: &str = "c198149fd57a658f4e2e9fc48d65dfa982b3bc1ddc34a0d2489373f064d7d0b7";

    fn packages() -> Vec<u8> {
        tar(&[
            ("acl", "2.3.2-1", "acl-2.3.2-1-x86_64.pkg.tar.zst", OTHER),
            (
                "pacman",
                "7.0.0.r6.gc685ae6-6",
                "pacman-7.0.0.r6.gc685ae6-6-x86_64.pkg.tar.zst",
                SHA,
            ),
            (
                "pacman-contrib",
                "1.10.6-2",
                "pacman-contrib-1.10.6-2-x86_64.pkg.tar.zst",
                OTHER,
            ),
        ])
    }

    #[test]
    fn a_listed_package_has_its_sha256_in_every_compression() {
        let want = Checksum::from_hex(SHA);
        let file = "pacman-7.0.0.r6.gc685ae6-6-x86_64.pkg.tar.zst";
        let plain = packages();
        assert_eq!(sha256(&plain, file), want);
        assert_eq!(sha256(&gzip(&plain), file), want);
        assert_eq!(sha256(&zstd(&plain), file), want);
        assert_eq!(
            sha256(&plain, "pacman-contrib-1.10.6-2-x86_64.pkg.tar.zst"),
            Checksum::from_hex(OTHER)
        );
    }

    #[test]
    fn an_unlisted_package_or_another_file_name_names_nothing() {
        let plain = packages();
        for file in [
            "pacman-7.0.0.r6.gc685ae6-5-x86_64.pkg.tar.zst",
            // The directory matches, the %FILENAME% does not.
            "pacman-7.0.0.r6.gc685ae6-6-any.pkg.tar.zst",
            "pacman-7.0.0.r6.gc685ae6-6-x86_64.pkg.tar.zst.sig",
            "zlib-1:1.3.1-2-x86_64.pkg.tar.zst",
        ] {
            assert_eq!(sha256(&plain, file), None, "{file}");
        }
    }

    #[test]
    fn a_long_name_in_a_pax_header_is_followed() {
        let name = "a".repeat(90);
        let file = format!("{name}-1.0-1-any.pkg.tar.zst");
        let plain = tar(&[(&name, "1.0-1", &file, SHA)]);
        assert_eq!(sha256(&plain, &file), Checksum::from_hex(SHA));
    }

    #[test]
    fn a_database_that_cannot_be_read_names_nothing() {
        let file = "pacman-7.0.0.r6.gc685ae6-6-x86_64.pkg.tar.zst";
        let plain = packages();
        let cut = gzip(&plain[..plain.len() / 2]);
        for database in [
            &b""[..],
            b"\x1f\x8b not gzip",
            b"<html><body>502</body></html>",
            &[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00],
            &plain[..700],
            &cut,
        ] {
            assert_eq!(sha256(database, file), None);
        }
        let weak = tar(&[("acl", "2.3.2-1", "acl-2.3.2-1-x86_64.pkg.tar.zst", "abcd")]);
        assert_eq!(sha256(&weak, "acl-2.3.2-1-x86_64.pkg.tar.zst"), None);
    }
}
