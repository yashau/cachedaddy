//! The portable metadata dump behind `cachedaddy meta export` and `cachedaddy meta import` (R49):
//! one format every metadata backend writes and reads, so a dump moves metadata across a
//! backend's format versions and between backends (redb to PostgreSQL and back).
//!
//! JSON Lines, UTF-8, one record per line, each an object with one key naming its kind:
//!
//! ```text
//! {"dump":{"version":1}}
//! {"blob":{"digest":"<64 hex>","size":1234,"last_used_ns":…,"orphaned_at_ns":null}}
//! …every blob record, then…
//! {"entry":{"cache":"npm","key":"…","digest":"<64 hex>","size":1234,"headers":[["content-type","…"]],"etag":"\"abc\"","last_modified":null,"fetched_at_ns":…,"last_used_ns":…}}
//! …every entry, then…
//! {"end":{"blobs":<count>,"entries":<count>}}
//! ```
//!
//! Times are nanoseconds since the Unix epoch. Reference counts, cache sizes and indexes are not
//! in the dump: an import derives them from the entries, so they cannot disagree with them, and a
//! blob the dump calls referenced that no entry refers to is orphaned by the import. The `end`
//! record's counts make a truncated dump an error rather than a smaller store.
//!
//! A backend writes with [`DumpWriter`] and reads with [`DumpReader`], which checks the order,
//! the version, the counts and every field, naming the line of the first problem; a backend
//! checks only what needs its store (a record that appears twice).

use std::io::{BufRead, Write};

use serde::{Deserialize, Serialize};

use crate::{CacheKey, CacheName, Digest, Error, Result};

/// The version of the dump format this build writes and reads.
pub const DUMP_VERSION: u32 = 1;

/// What a dump holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    /// Blob records.
    pub blobs: u64,
    /// Entries.
    pub entries: u64,
}

/// One blob record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpBlob {
    /// The blob.
    pub digest: Digest,
    /// Its size in bytes.
    pub size: u64,
    /// When it was last used, in nanoseconds since the Unix epoch.
    pub last_used_ns: u64,
    /// When it was orphaned, if it has no references.
    pub orphaned_at_ns: Option<u64>,
}

/// One entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpEntry {
    /// Its cache.
    pub cache: CacheName,
    /// Its key within the cache.
    pub key: CacheKey,
    /// Its blob.
    pub digest: Digest,
    /// The blob's size.
    pub size: u64,
    /// The header fields replayed to clients, in order.
    pub headers: Vec<(String, String)>,
    /// The upstream `ETag`.
    pub etag: Option<String>,
    /// The upstream `Last-Modified`.
    pub last_modified: Option<String>,
    /// When it was fetched or last revalidated, in nanoseconds since the Unix epoch.
    pub fetched_at_ns: u64,
    /// When it was last used, in nanoseconds since the Unix epoch.
    pub last_used_ns: u64,
}

/// A record of a dump, as [`DumpReader`] yields it with its line number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// A blob record; every one comes before the first entry.
    Blob(DumpBlob),
    /// An entry.
    Entry(DumpEntry),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Line {
    Dump(Header),
    Blob(BlobLine),
    Entry(EntryLine),
    End(Counts),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    version: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BlobLine {
    digest: String,
    size: u64,
    last_used_ns: u64,
    orphaned_at_ns: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EntryLine {
    cache: String,
    key: String,
    digest: String,
    size: u64,
    headers: Vec<(String, String)>,
    etag: Option<String>,
    last_modified: Option<String>,
    fetched_at_ns: u64,
    last_used_ns: u64,
}

/// Writes a dump: the header when made, then every blob, then every entry, then
/// [`DumpWriter::finish`] writes the end record. Blobs after the first entry are refused, so a
/// writer cannot produce a dump a reader refuses.
#[derive(Debug)]
pub struct DumpWriter<W: Write> {
    out: W,
    counts: Counts,
}

impl<W: Write> DumpWriter<W> {
    /// Starts a dump on `out` with its header. `out` should be buffered.
    ///
    /// # Errors
    ///
    /// Writing fails.
    pub fn new(mut out: W) -> Result<Self> {
        write_line(
            &mut out,
            &Line::Dump(Header {
                version: DUMP_VERSION,
            }),
        )?;
        Ok(Self {
            out,
            counts: Counts::default(),
        })
    }

    /// Writes a blob record.
    ///
    /// # Errors
    ///
    /// Writing fails, or an entry was written already.
    pub fn blob(&mut self, blob: &DumpBlob) -> Result<()> {
        if self.counts.entries > 0 {
            return Err(Error::Invalid(
                "a dump lists every blob before the first entry".to_owned(),
            ));
        }
        write_line(
            &mut self.out,
            &Line::Blob(BlobLine {
                digest: blob.digest.to_string(),
                size: blob.size,
                last_used_ns: blob.last_used_ns,
                orphaned_at_ns: blob.orphaned_at_ns,
            }),
        )?;
        self.counts.blobs += 1;
        Ok(())
    }

    /// Writes an entry.
    ///
    /// # Errors
    ///
    /// Writing fails.
    pub fn entry(&mut self, entry: DumpEntry) -> Result<()> {
        write_line(
            &mut self.out,
            &Line::Entry(EntryLine {
                cache: entry.cache.as_str().to_owned(),
                key: entry.key.as_str().to_owned(),
                digest: entry.digest.to_string(),
                size: entry.size,
                headers: entry.headers,
                etag: entry.etag,
                last_modified: entry.last_modified,
                fetched_at_ns: entry.fetched_at_ns,
                last_used_ns: entry.last_used_ns,
            }),
        )?;
        self.counts.entries += 1;
        Ok(())
    }

    /// Writes the end record and flushes; returns what the dump holds.
    ///
    /// # Errors
    ///
    /// Writing fails.
    pub fn finish(mut self) -> Result<Counts> {
        write_line(&mut self.out, &Line::End(self.counts))?;
        self.out.flush()?;
        Ok(self.counts)
    }
}

fn write_line(out: &mut impl Write, line: &Line) -> Result<()> {
    serde_json::to_writer(&mut *out, line).map_err(|error| Error::Other(Box::new(error)))?;
    out.write_all(b"\n")?;
    Ok(())
}

/// Where a reader is in the dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Header,
    Blobs,
    Entries,
    Ended,
}

/// Reads a dump, checking it as it goes: an iterator of each record with its line number. It ends
/// with `None` only after a valid end record whose counts match; a truncated or malformed dump
/// yields an [`Error::Invalid`] naming the line (and then nothing more).
#[derive(Debug)]
pub struct DumpReader<R: BufRead> {
    lines: std::io::Lines<R>,
    number: usize,
    section: Section,
    counts: Counts,
    failed: bool,
}

impl<R: BufRead> DumpReader<R> {
    /// Reads `input`.
    pub fn new(input: R) -> Self {
        Self {
            lines: input.lines(),
            number: 0,
            section: Section::Header,
            counts: Counts::default(),
            failed: false,
        }
    }

    /// What the dump held: once the reader has ended, what its end record said.
    #[must_use]
    pub fn counts(&self) -> Counts {
        self.counts
    }

    fn step(&mut self) -> Option<Result<(usize, Record)>> {
        loop {
            let Some(line) = self.lines.next() else {
                return (self.section != Section::Ended).then(|| {
                    Err(Error::Invalid(
                        "the dump ends without its end record: it is truncated".to_owned(),
                    ))
                });
            };
            self.number += 1;
            let number = self.number;
            let bad = |what: String| Error::Invalid(format!("dump line {number}: {what}"));
            let line = match line {
                Ok(line) => line,
                Err(error) => return Some(Err(error.into())),
            };
            if line.is_empty() {
                continue;
            }
            let record: Line = match serde_json::from_str(&line) {
                Ok(record) => record,
                Err(error) => return Some(Err(bad(error.to_string()))),
            };
            self.section = match (self.section, &record) {
                (Section::Header, Line::Dump(Header { version })) if *version == DUMP_VERSION => {
                    Section::Blobs
                }
                (Section::Header, Line::Dump(Header { version })) => {
                    return Some(Err(bad(format!(
                        "dump format version {version}; this build reads version {DUMP_VERSION}"
                    ))));
                }
                (Section::Header, _) => {
                    return Some(Err(bad("a dump starts with its header".to_owned())));
                }
                (Section::Blobs, Line::Blob(_)) => Section::Blobs,
                (Section::Blobs | Section::Entries, Line::Entry(_)) => Section::Entries,
                (Section::Blobs | Section::Entries, Line::End(end)) => {
                    if *end != self.counts {
                        return Some(Err(bad(format!(
                            "the dump says it holds {end:?}, but it holds {:?}",
                            self.counts
                        ))));
                    }
                    Section::Ended
                }
                (Section::Ended, _) => return Some(Err(bad("records after the end".to_owned()))),
                (_, other) => return Some(Err(bad(format!("{other:?} is out of order")))),
            };
            let record = match record {
                Line::Blob(blob) => {
                    self.counts.blobs += 1;
                    parse_digest(&blob.digest).map(|digest| {
                        Record::Blob(DumpBlob {
                            digest,
                            size: blob.size,
                            last_used_ns: blob.last_used_ns,
                            orphaned_at_ns: blob.orphaned_at_ns,
                        })
                    })
                }
                Line::Entry(entry) => {
                    self.counts.entries += 1;
                    entry_record(entry)
                }
                Line::Dump(_) | Line::End(_) => continue,
            };
            return Some(
                record
                    .map(|record| (number, record))
                    .map_err(|error| match error {
                        Error::Invalid(what) => bad(what),
                        error => error,
                    }),
            );
        }
    }
}

impl<R: BufRead> Iterator for DumpReader<R> {
    type Item = Result<(usize, Record)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let item = self.step();
        if matches!(item, Some(Err(_))) {
            self.failed = true;
        }
        item
    }
}

fn entry_record(entry: EntryLine) -> Result<Record> {
    let cache = CacheName::new(entry.cache.as_str())
        .map_err(|_| Error::Invalid(format!("cache name {:?}", entry.cache)))?;
    Ok(Record::Entry(DumpEntry {
        cache,
        key: CacheKey::new(entry.key),
        digest: parse_digest(&entry.digest)?,
        size: entry.size,
        headers: entry.headers,
        etag: entry.etag,
        last_modified: entry.last_modified,
        fetched_at_ns: entry.fetched_at_ns,
        last_used_ns: entry.last_used_ns,
    }))
}

fn parse_digest(hex: &str) -> Result<Digest> {
    let digest: Digest = hex.parse()?;
    if digest.to_string() != hex {
        return Err(Error::Invalid(format!("digest {hex:?} is not lowercase")));
    }
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob() -> DumpBlob {
        DumpBlob {
            digest: Digest::from_bytes([7; 32]),
            size: 10,
            last_used_ns: 5,
            orphaned_at_ns: None,
        }
    }

    fn entry() -> DumpEntry {
        DumpEntry {
            cache: CacheName::new("npm").unwrap(),
            key: CacheKey::new("/left-pad"),
            digest: Digest::from_bytes([7; 32]),
            size: 10,
            headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
            etag: Some("\"e\"".to_owned()),
            last_modified: None,
            fetched_at_ns: 1,
            last_used_ns: 2,
        }
    }

    fn written() -> Vec<u8> {
        let mut out = Vec::new();
        let mut writer = DumpWriter::new(&mut out).unwrap();
        writer.blob(&blob()).unwrap();
        writer.entry(entry()).unwrap();
        assert_eq!(
            writer.finish().unwrap(),
            Counts {
                blobs: 1,
                entries: 1
            }
        );
        out
    }

    #[test]
    fn a_written_dump_reads_back() {
        let out = written();
        let mut reader = DumpReader::new(out.as_slice());
        let records: Vec<_> = reader.by_ref().collect::<Result<_>>().unwrap();
        assert_eq!(
            records,
            [(2, Record::Blob(blob())), (3, Record::Entry(entry()))]
        );
        assert_eq!(
            reader.counts(),
            Counts {
                blobs: 1,
                entries: 1
            }
        );
    }

    #[test]
    fn a_writer_refuses_a_blob_after_an_entry() {
        let mut writer = DumpWriter::new(Vec::new()).unwrap();
        writer.entry(entry()).unwrap();
        assert!(matches!(writer.blob(&blob()), Err(Error::Invalid(_))));
    }

    #[test]
    fn a_reader_stops_at_the_first_problem() {
        let text = String::from_utf8(written()).unwrap();
        let truncated = text.lines().take(3).collect::<Vec<_>>().join("\n");
        let mut reader = DumpReader::new(truncated.as_bytes());
        assert!(reader.next().unwrap().is_ok());
        assert!(reader.next().unwrap().is_ok());
        let error = reader.next().unwrap().unwrap_err();
        assert!(error.to_string().contains("truncated"), "{error}");
        assert!(reader.next().is_none());

        let upper = text.replace(&"07".repeat(32), &"0A".repeat(32));
        let error = DumpReader::new(upper.as_bytes())
            .find_map(Result::err)
            .unwrap();
        assert!(
            error.to_string().contains("dump line 2") && error.to_string().contains("lowercase"),
            "{error}"
        );
    }
}
