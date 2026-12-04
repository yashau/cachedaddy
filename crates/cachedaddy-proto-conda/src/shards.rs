//! Sharded repodata (CEP 16): a subdir's shard index, `repodata_shards.msgpack.zst`, maps each
//! package name to the SHA-256 of its shard, `<shards_base_url><sha256>.msgpack.zst`, which holds
//! that package's records as `repodata.json` has them (`packages`, `packages.conda`), each with
//! its `sha256` (as bytes) and, for most, its `timestamp`. Both are zstd-compressed msgpack.

use std::io::Read as _;
use std::time::{Duration, SystemTime};

use crate::msgpack::{Head, Reader};

/// The most a shard index or a shard may decode to: conda-forge's `linux-64` index decodes to
/// about 1 MB and its largest shards to a few, so this only stops a document that would not end.
pub(crate) const MAX_DECODED: u64 = 64 << 20;

/// Decodes zstd-compressed bytes (one frame or several), at most [`MAX_DECODED`] of them.
pub(crate) fn unzstd(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut source = bytes;
    let mut decoded = Vec::new();
    while !source.is_empty() {
        let frame = ruzstd::decoding::StreamingDecoder::new(&mut source)
            .map_err(|error| format!("not zstd: {error}"))?;
        let room = MAX_DECODED + 1 - decoded.len() as u64;
        frame
            .take(room)
            .read_to_end(&mut decoded)
            .map_err(|error| format!("not zstd: {error}"))?;
        if decoded.len() as u64 > MAX_DECODED {
            return Err(format!("larger than {MAX_DECODED} bytes decoded"));
        }
    }
    Ok(decoded)
}

/// What a shard index says of one package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Located {
    /// `info.shards_base_url` as written; empty when it is absent.
    pub(crate) base: String,
    /// The shard's SHA-256, lowercase hex.
    pub(crate) sha256: String,
}

/// A 32-byte SHA-256 as bytes, or as 64 hex digits (accepted too, as some writers may send it).
fn sha256(head: Head<'_>) -> Option<String> {
    match head {
        Head::Bin(bytes) if bytes.len() == 32 => Some(bytes.iter().fold(
            String::with_capacity(64),
            |mut hex, byte| {
                hex.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
                hex.push(char::from(b"0123456789abcdef"[usize::from(byte & 0x0f)]));
                hex
            },
        )),
        Head::Str(text) if text.len() == 64 && text.iter().all(u8::is_ascii_hexdigit) => {
            Some(String::from_utf8_lossy(text).to_ascii_lowercase())
        }
        _ => None,
    }
}

/// Where the shard index (decoded) puts `name`'s shard; `None` when it names no such package.
///
/// # Errors
///
/// When the index is not a shard index.
pub(crate) fn locate(index: &[u8], name: &str) -> Result<Option<Located>, String> {
    let malformed = || "not a shard index".to_owned();
    let mut base = String::new();
    let mut found = None;
    let mut reader = Reader::new(index);
    reader
        .map(|key, value| {
            match key {
                "info" => value.map(|key, value| {
                    if key == "shards_base_url" {
                        match value.head()? {
                            Head::Str(text) => {
                                std::str::from_utf8(text).ok()?.clone_into(&mut base);
                            }
                            Head::Nil => {}
                            _ => return None,
                        }
                    } else {
                        value.skip()?;
                    }
                    Some(true)
                })?,
                "shards" => value.map(|key, value| {
                    if key == name {
                        found = Some(sha256(value.head()?)?);
                    } else {
                        value.skip()?;
                    }
                    Some(true)
                })?,
                _ => value.skip()?,
            }
            Some(true)
        })
        .ok_or_else(malformed)?;
    Ok(found.map(|sha256| Located { base, sha256 }))
}

/// One file's record in a shard: what the cache reads of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Record {
    /// Its SHA-256, lowercase hex.
    pub(crate) sha256: Option<String>,
    /// When it was built, if the record says.
    pub(crate) timestamp: Option<SystemTime>,
}

/// A record's `timestamp` (msgpack), read as [`time`] and [`float_time`] say.
fn timestamp(head: Head<'_>) -> Option<SystemTime> {
    match head {
        Head::Uint(value) => time(value),
        Head::Int(value) => time(u64::try_from(value).ok()?),
        Head::Float(value) => float_time(value),
        _ => None,
    }
}

/// A `timestamp` written as a float: whole milliseconds (or seconds) as [`time`] reads them.
pub(crate) fn float_time(value: f64) -> Option<SystemTime> {
    // Whole milliseconds are enough; anything this large or negative is not a time.
    if !value.is_finite() || !(0.0..1e15).contains(&value) {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "finite, non-negative and below 1e15: it fits"
    )]
    let whole = value as u64;
    time(whole)
}

/// A record's `timestamp`: milliseconds since 1970 as conda-build and rattler-build write it; a
/// value too small to be milliseconds of any date after 1973 is read as seconds, as older
/// channels wrote it.
pub(crate) fn time(value: u64) -> Option<SystemTime> {
    let duration = if value < 100_000_000_000 {
        Duration::from_secs(value)
    } else {
        Duration::from_millis(value)
    };
    SystemTime::UNIX_EPOCH.checked_add(duration)
}

/// Reads one record (a map), keeping its `sha256` and `timestamp`.
fn record(value: &mut Reader<'_>) -> Option<Record> {
    let mut record = Record::default();
    value.map(|key, value| {
        match key {
            "sha256" => record.sha256 = sha256(value.head()?),
            "timestamp" => record.timestamp = timestamp(value.head()?),
            _ => value.skip()?,
        }
        Some(true)
    })?;
    Some(record)
}

/// Every record of a shard (decoded), by file name, `.tar.bz2` ones and `.conda` ones alike.
///
/// # Errors
///
/// When the shard is not one.
pub(crate) fn records(shard: &[u8]) -> Result<Vec<(String, Record)>, String> {
    let mut all = Vec::new();
    Reader::new(shard)
        .map(|key, value| {
            if matches!(key, "packages" | "packages.conda") {
                value.map(|file, value| {
                    all.push((file.to_owned(), record(value)?));
                    Some(true)
                })?;
            } else {
                value.skip()?;
            }
            Some(true)
        })
        .ok_or_else(|| "not a shard".to_owned())?;
    Ok(all)
}

/// Whether `file` is a `.conda` package (conda's file names are case-sensitive).
fn is_conda(file: &str) -> bool {
    file.rsplit_once('.')
        .is_some_and(|(_, extension)| extension == "conda")
}

/// The record of `file` in a shard (decoded), if it has one: under `packages.conda` for a
/// `.conda` file, `packages` for a `.tar.bz2`.
///
/// # Errors
///
/// When the shard is not one.
pub(crate) fn find(shard: &[u8], file: &str) -> Result<Option<Record>, String> {
    let section = if is_conda(file) {
        "packages.conda"
    } else {
        "packages"
    };
    let mut found = None;
    Reader::new(shard)
        .map(|key, value| {
            if key == section {
                value.map(|name, value| {
                    if name == file {
                        found = Some(record(value)?);
                        return Some(false);
                    }
                    value.skip()?;
                    Some(true)
                })?;
                if found.is_some() {
                    return Some(false);
                }
            } else {
                value.skip()?;
            }
            Some(true)
        })
        .ok_or_else(|| "not a shard".to_owned())?;
    Ok(found)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::{Duration, SystemTime};

    use super::{Located, Record, find, locate, records, unzstd};

    /// msgpack writers for the tests' documents.
    pub(crate) fn str(text: &str) -> Vec<u8> {
        let mut out = vec![0xd9, u8::try_from(text.len()).unwrap()];
        out.extend_from_slice(text.as_bytes());
        out
    }

    pub(crate) fn bin(bytes: &[u8]) -> Vec<u8> {
        let mut out = vec![0xc4, u8::try_from(bytes.len()).unwrap()];
        out.extend_from_slice(bytes);
        out
    }

    pub(crate) fn uint(value: u64) -> Vec<u8> {
        let mut out = vec![0xcf];
        out.extend_from_slice(&value.to_be_bytes());
        out
    }

    pub(crate) fn map(pairs: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut out = vec![0xde];
        out.extend_from_slice(&u16::try_from(pairs.len()).unwrap().to_be_bytes());
        for (key, value) in pairs {
            out.extend(str(key));
            out.extend_from_slice(value);
        }
        out
    }

    /// One zstd frame of raw blocks (RFC 8878 3.1.1): what any zstd decoder reads, written
    /// without an encoder.
    pub(crate) fn zstd(data: &[u8]) -> Vec<u8> {
        // Magic, then a frame header: single segment, an 8-byte content size.
        let mut out = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe0];
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        let chunks: Vec<&[u8]> = if data.is_empty() {
            vec![&[]]
        } else {
            data.chunks(1 << 16).collect()
        };
        for (i, chunk) in chunks.iter().enumerate() {
            let last = u32::from(i + 1 == chunks.len());
            let header = (u32::try_from(chunk.len()).unwrap() << 3) | last;
            out.extend_from_slice(&header.to_le_bytes()[..3]);
            out.extend_from_slice(chunk);
        }
        out
    }

    pub(crate) fn index(base: Option<&str>, shards: &[(&str, [u8; 32])]) -> Vec<u8> {
        let mut info = vec![("subdir", str("linux-64"))];
        if let Some(base) = base {
            info.push(("shards_base_url", str(base)));
        }
        let shards: Vec<(&str, Vec<u8>)> = shards
            .iter()
            .map(|(name, hash)| (*name, bin(hash)))
            .collect();
        map(&[
            ("version", vec![0x01]),
            ("info", map(&info)),
            ("shards", map(&shards)),
        ])
    }

    /// A shard: each `(file, sha256, timestamp in ms)`.
    pub(crate) fn shard(files: &[(&str, [u8; 32], Option<u64>)]) -> Vec<u8> {
        let record = |sha: &[u8; 32], at: Option<u64>| {
            let mut pairs = vec![
                ("name", str("numpy")),
                ("depends", vec![0x92, 0xa1, b'a', 0xa1, b'b']),
                ("sha256", bin(sha)),
                ("md5", bin(&[0; 16])),
            ];
            if let Some(at) = at {
                pairs.push(("timestamp", uint(at)));
            }
            map(&pairs)
        };
        let section = |conda: bool| {
            let pairs: Vec<(&str, Vec<u8>)> = files
                .iter()
                .filter(|(file, _, _)| super::is_conda(file) == conda)
                .map(|(file, sha, at)| (*file, record(sha, *at)))
                .collect();
            map(&pairs)
        };
        map(&[
            ("packages", section(false)),
            ("packages.conda", section(true)),
            ("removed", vec![0x91, 0xa1, b'x']),
        ])
    }

    #[test]
    fn zstd_frames_decode_and_a_bomb_or_garbage_is_refused() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        assert_eq!(unzstd(&zstd(&data)).unwrap(), data);
        let two = [zstd(b"ab"), zstd(b"cd")].concat();
        assert_eq!(unzstd(&two).unwrap(), b"abcd");
        assert_eq!(unzstd(&[]).unwrap(), b"");
        assert!(unzstd(b"not zstd at all").is_err());
        assert!(unzstd(&zstd(b"cut short")[..12]).is_err());
    }

    #[test]
    fn the_index_locates_a_package_and_its_base() {
        let index = index(
            Some("./shards/"),
            &[("numpy", [0xab; 32]), ("python", [1; 32])],
        );
        assert_eq!(
            locate(&index, "numpy").unwrap(),
            Some(Located {
                base: "./shards/".to_owned(),
                sha256: "ab".repeat(32),
            })
        );
        assert_eq!(locate(&index, "pandas").unwrap(), None);
        let bare = super::tests::index(None, &[("numpy", [0xab; 32])]);
        assert_eq!(locate(&bare, "numpy").unwrap().unwrap().base, "");
        assert!(locate(b"\x92\x01\x02", "numpy").is_err());
        assert!(locate(&index[..index.len() - 3], "python").is_err());
    }

    #[test]
    fn a_shard_names_each_files_digest_and_time() {
        let at = 1_700_000_000_123;
        let shard = shard(&[
            ("numpy-2.3.0-py312h_0.conda", [7; 32], Some(at)),
            ("numpy-1.10.4-py27_0.tar.bz2", [8; 32], None),
        ]);
        let when = SystemTime::UNIX_EPOCH + Duration::from_millis(at);
        assert_eq!(
            find(&shard, "numpy-2.3.0-py312h_0.conda").unwrap(),
            Some(Record {
                sha256: Some("07".repeat(32)),
                timestamp: Some(when),
            })
        );
        assert_eq!(
            find(&shard, "numpy-1.10.4-py27_0.tar.bz2").unwrap(),
            Some(Record {
                sha256: Some("08".repeat(32)),
                timestamp: None,
            })
        );
        // Each file in its own section only.
        assert_eq!(find(&shard, "numpy-1.10.4-py27_0.conda").unwrap(), None);
        assert_eq!(find(&shard, "numpy-2.3.0-py312h_0.tar.bz2").unwrap(), None);
        let all = records(&shard).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].0, "numpy-1.10.4-py27_0.tar.bz2");
        assert!(records(b"\xc0").is_err());
    }

    #[test]
    fn timestamps_in_seconds_or_floats_are_read_too() {
        let read =
            |bytes: &[u8]| super::timestamp(crate::msgpack::Reader::new(bytes).head().unwrap());
        let seconds = SystemTime::UNIX_EPOCH + Duration::from_mins(25_000_000);
        assert_eq!(read(&uint(1_500_000_000)), Some(seconds));
        assert_eq!(read(&uint(1_500_000_000_000)), Some(seconds));
        let mut float = vec![0xcb];
        float.extend_from_slice(&1_500_000_000_000f64.to_bits().to_be_bytes());
        assert_eq!(read(&float), Some(seconds));
        assert_eq!(read(&[0xa1, b'x']), None);
        assert_eq!(read(&[0xff]), None, "a negative time");
    }
}
