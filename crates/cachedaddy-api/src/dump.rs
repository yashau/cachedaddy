//! The portable metadata dump behind `cachedaddy meta export` and `cachedaddy meta import` (R49):
//! one format every metadata backend writes and reads, so a dump moves metadata across a
//! backend's format versions and between backends (redb to PostgreSQL and back).
//!
//! JSON Lines, UTF-8, one record per line, each an object with one key naming its kind:
//!
//! ```text
//! {"dump":{"version":2}}
//! {"blob":{"digest":"<64 hex>","size":1234,"last_used_ns":…,"orphaned_at_ns":null}}
//! …every blob record, then…
//! {"entry":{"cache":"npm","key":"…","digest":"<64 hex>","size":1234,"headers":[["content-type","…"]],"etag":"\"abc\"","last_modified":null,"fetched_at_ns":…,"last_used_ns":…,"group":"left-pad"}}
//! …every entry, then…
//! {"state":{"key":"acme/certificate/main","value":"<base64>"}}
//! …every state document, then…
//! {"stats":{"period":"hour","start_s":…,"cache":"npm","kind":"group","name":"lodash","counts":{"requests":…,…,"storage_bytes":null}}}
//! …every stats row, then…
//! {"end":{"blobs":<count>,"entries":<count>,"state":<count>,"stats":<count>}}
//! ```
//!
//! Times are nanoseconds since the Unix epoch, a stats bucket's start seconds. State documents
//! (the ACME account and certificates, `MetadataStore::state`) are bytes, in standard base64.
//! Stats rows (R38) carry every count by name and the storage level (`null` when the row has
//! none). Reference counts, cache sizes and indexes are not in the dump: an import derives them
//! from the entries, so they cannot disagree with them, and a blob the dump calls referenced that
//! no entry refers to is orphaned by the import. The `end` record's counts make a truncated dump
//! an error rather than a smaller store.
//!
//! A backend writes with [`DumpWriter`] and reads with [`DumpReader`], which checks the order,
//! the version, the counts and every field, naming the line of the first problem; a backend
//! checks only what needs its store (a record that appears twice).

use std::io::{BufRead, Write};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::{
    CacheKey, CacheName, Digest, Dimension, DimensionKind, Error, Period, Result, StatsCounts,
};

/// The version of the dump format this build writes and reads. Version 1 had no state documents
/// and no stats rows; it is not read (no release wrote one).
pub const DUMP_VERSION: u32 = 2;

/// What a dump holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    /// Blob records.
    pub blobs: u64,
    /// Entries.
    pub entries: u64,
    /// State documents.
    pub state: u64,
    /// Stats rows, hourly and daily.
    pub stats: u64,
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
    /// Its stats group, if any.
    pub group: Option<String>,
}

/// One state document (`MetadataStore::state`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpState {
    /// Its key, such as `acme/certificate/main`.
    pub key: String,
    /// The document.
    pub value: Vec<u8>,
}

/// One stats row (R38).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpStats {
    /// Hourly or daily.
    pub period: Period,
    /// The bucket's start, in seconds since the Unix epoch.
    pub start_s: u64,
    /// The cache.
    pub cache: CacheName,
    /// What the row counts within the cache.
    pub dimension: Dimension,
    /// The counts and the storage level.
    pub counts: StatsCounts,
}

/// A record of a dump, as [`DumpReader`] yields it with its line number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// A blob record; every one comes before the first entry.
    Blob(DumpBlob),
    /// An entry; every one comes before the first state document.
    Entry(DumpEntry),
    /// A state document; every one comes before the first stats row.
    State(DumpState),
    /// A stats row.
    Stats(DumpStats),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Line {
    Dump(Header),
    Blob(BlobLine),
    Entry(EntryLine),
    State(StateLine),
    Stats(StatsLine),
    End(Counts),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateLine {
    key: String,
    value: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StatsLine {
    period: String,
    start_s: u64,
    cache: String,
    kind: String,
    name: String,
    counts: CountsLine,
}

/// A stats row's counts, every one by name: nothing defaults, so a field left out is an error,
/// but for the counts added after the format's first stats rows, which a dump written before
/// them lacks (they were zero then).
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CountsLine {
    requests: u64,
    hits: u64,
    misses: u64,
    revalidated: u64,
    stale: u64,
    coalesced: u64,
    negative: u64,
    errors: u64,
    bytes_served: u64,
    upstream_bytes: u64,
    upstream_errors: u64,
    evictions: u64,
    #[serde(default)]
    upstream_requests: u64,
    #[serde(default)]
    upstream_not_found: u64,
    #[serde(default)]
    saves: u64,
    #[serde(default)]
    saved_bytes: u64,
    #[serde(default)]
    refetched: u64,
    storage_bytes: Option<u64>,
}

impl From<&StatsCounts> for CountsLine {
    fn from(c: &StatsCounts) -> Self {
        Self {
            requests: c.requests,
            hits: c.hits,
            misses: c.misses,
            revalidated: c.revalidated,
            stale: c.stale,
            coalesced: c.coalesced,
            negative: c.negative,
            errors: c.errors,
            bytes_served: c.bytes_served,
            upstream_bytes: c.upstream_bytes,
            upstream_errors: c.upstream_errors,
            evictions: c.evictions,
            upstream_requests: c.upstream_requests,
            upstream_not_found: c.upstream_not_found,
            saves: c.saves,
            saved_bytes: c.saved_bytes,
            refetched: c.refetched,
            storage_bytes: c.storage_bytes,
        }
    }
}

impl From<CountsLine> for StatsCounts {
    fn from(c: CountsLine) -> Self {
        Self {
            requests: c.requests,
            hits: c.hits,
            misses: c.misses,
            revalidated: c.revalidated,
            stale: c.stale,
            coalesced: c.coalesced,
            negative: c.negative,
            errors: c.errors,
            bytes_served: c.bytes_served,
            upstream_bytes: c.upstream_bytes,
            upstream_errors: c.upstream_errors,
            evictions: c.evictions,
            upstream_requests: c.upstream_requests,
            upstream_not_found: c.upstream_not_found,
            saves: c.saves,
            saved_bytes: c.saved_bytes,
            refetched: c.refetched,
            storage_bytes: c.storage_bytes,
        }
    }
}

/// A period as dumped.
const fn period_name(period: Period) -> &'static str {
    match period {
        Period::Hour => "hour",
        Period::Day => "day",
    }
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
    group: Option<String>,
}

/// Writes a dump: the header when made, then every blob, every entry, every state document and
/// every stats row, then [`DumpWriter::finish`] writes the end record. A record of an earlier
/// kind after one of a later kind is refused, so a writer cannot produce a dump a reader refuses.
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
        if self.counts.entries + self.counts.state + self.counts.stats > 0 {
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
    /// Writing fails, or a state document or stats row was written already.
    pub fn entry(&mut self, entry: DumpEntry) -> Result<()> {
        if self.counts.state + self.counts.stats > 0 {
            return Err(Error::Invalid(
                "a dump lists every entry before the first state document".to_owned(),
            ));
        }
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
                group: entry.group,
            }),
        )?;
        self.counts.entries += 1;
        Ok(())
    }

    /// Writes a state document.
    ///
    /// # Errors
    ///
    /// Writing fails, or a stats row was written already.
    pub fn state(&mut self, state: &DumpState) -> Result<()> {
        if self.counts.stats > 0 {
            return Err(Error::Invalid(
                "a dump lists every state document before the first stats row".to_owned(),
            ));
        }
        write_line(
            &mut self.out,
            &Line::State(StateLine {
                key: state.key.clone(),
                value: STANDARD.encode(&state.value),
            }),
        )?;
        self.counts.state += 1;
        Ok(())
    }

    /// Writes a stats row.
    ///
    /// # Errors
    ///
    /// Writing fails.
    pub fn stats(&mut self, row: &DumpStats) -> Result<()> {
        write_line(
            &mut self.out,
            &Line::Stats(StatsLine {
                period: period_name(row.period).to_owned(),
                start_s: row.start_s,
                cache: row.cache.as_str().to_owned(),
                kind: row.dimension.kind().as_str().to_owned(),
                name: row.dimension.name().to_owned(),
                counts: CountsLine::from(&row.counts),
            }),
        )?;
        self.counts.stats += 1;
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
    State,
    Stats,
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
                (Section::Blobs | Section::Entries | Section::State, Line::State(_)) => {
                    Section::State
                }
                (
                    Section::Blobs | Section::Entries | Section::State | Section::Stats,
                    Line::Stats(_),
                ) => Section::Stats,
                (
                    Section::Blobs | Section::Entries | Section::State | Section::Stats,
                    Line::End(end),
                ) => {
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
            let Some(record) = self.record(record) else {
                continue;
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

impl<R: BufRead> DumpReader<R> {
    /// A record line as a record, counted; `None` for the header and the end.
    fn record(&mut self, line: Line) -> Option<Result<Record>> {
        Some(match line {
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
            Line::State(state) => {
                self.counts.state += 1;
                STANDARD
                    .decode(&state.value)
                    .map(|value| {
                        Record::State(DumpState {
                            key: state.key,
                            value,
                        })
                    })
                    .map_err(|error| Error::Invalid(format!("state value: {error}")))
            }
            Line::Stats(stats) => {
                self.counts.stats += 1;
                stats_record(stats)
            }
            Line::Dump(_) | Line::End(_) => return None,
        })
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
        group: entry.group,
    }))
}

fn stats_record(stats: StatsLine) -> Result<Record> {
    let period = match stats.period.as_str() {
        "hour" => Period::Hour,
        "day" => Period::Day,
        other => {
            return Err(Error::Invalid(format!(
                "stats period {other:?}; it is hour or day"
            )));
        }
    };
    let cache = CacheName::new(stats.cache.as_str())
        .map_err(|_| Error::Invalid(format!("cache name {:?}", stats.cache)))?;
    let dimension = Dimension::from_stored(&stats.kind, &stats.name).ok_or_else(|| {
        Error::Invalid(format!(
            "stats kind {:?}; it is cache, group, client or type",
            stats.kind
        ))
    })?;
    // The whole cache's row has no name; a group's or a client's has one.
    if (dimension.kind() == DimensionKind::Cache) != stats.name.is_empty() {
        return Err(Error::Invalid(format!(
            "a stats row of kind {} named {:?}",
            stats.kind, stats.name
        )));
    }
    Ok(Record::Stats(DumpStats {
        period,
        start_s: stats.start_s,
        cache,
        dimension,
        counts: stats.counts.into(),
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

    const ALL: Counts = Counts {
        blobs: 1,
        entries: 1,
        state: 1,
        stats: 2,
    };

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
            group: Some("left-pad".to_owned()),
        }
    }

    fn state() -> DumpState {
        DumpState {
            key: "acme/certificate/main".to_owned(),
            // Not UTF-8, so only base64 carries it.
            value: vec![0, 159, 146, 150, b'{', b'}'],
        }
    }

    fn stats() -> [DumpStats; 2] {
        [
            DumpStats {
                period: Period::Hour,
                start_s: 1_764_403_200,
                cache: CacheName::new("npm").unwrap(),
                dimension: Dimension::Cache,
                counts: StatsCounts {
                    requests: 3,
                    hits: 2,
                    upstream_bytes: 99,
                    storage_bytes: Some(1000),
                    ..StatsCounts::default()
                },
            },
            DumpStats {
                period: Period::Day,
                start_s: 1_764_374_400,
                cache: CacheName::new("npm").unwrap(),
                dimension: Dimension::Group("left-pad".to_owned()),
                counts: StatsCounts {
                    requests: 3,
                    evictions: 1,
                    ..StatsCounts::default()
                },
            },
        ]
    }

    fn written() -> Vec<u8> {
        let mut out = Vec::new();
        let mut writer = DumpWriter::new(&mut out).unwrap();
        writer.blob(&blob()).unwrap();
        writer.entry(entry()).unwrap();
        writer.state(&state()).unwrap();
        for row in stats() {
            writer.stats(&row).unwrap();
        }
        assert_eq!(writer.finish().unwrap(), ALL);
        out
    }

    #[test]
    fn a_written_dump_reads_back() {
        let out = written();
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(text.starts_with("{\"dump\":{\"version\":2}}\n"), "{text}");
        assert!(
            text.contains("{\"state\":{\"key\":\"acme/certificate/main\",\"value\":\"AJ+Slnt9\"}}"),
            "{text}"
        );
        assert!(
            text.contains(
                "{\"stats\":{\"period\":\"day\",\"start_s\":1764374400,\"cache\":\"npm\",\
                 \"kind\":\"group\",\"name\":\"left-pad\",\"counts\":{\"requests\":3,"
            ),
            "{text}"
        );
        let mut reader = DumpReader::new(out.as_slice());
        let records: Vec<_> = reader.by_ref().collect::<Result<_>>().unwrap();
        let [hourly, daily] = stats();
        assert_eq!(
            records,
            [
                (2, Record::Blob(blob())),
                (3, Record::Entry(entry())),
                (4, Record::State(state())),
                (5, Record::Stats(hourly)),
                (6, Record::Stats(daily)),
            ]
        );
        assert_eq!(reader.counts(), ALL);
    }

    #[test]
    fn a_writer_refuses_records_out_of_order() {
        let mut writer = DumpWriter::new(Vec::new()).unwrap();
        writer.entry(entry()).unwrap();
        assert!(matches!(writer.blob(&blob()), Err(Error::Invalid(_))));
        writer.state(&state()).unwrap();
        assert!(matches!(writer.entry(entry()), Err(Error::Invalid(_))));
        writer.stats(&stats()[0]).unwrap();
        assert!(matches!(writer.state(&state()), Err(Error::Invalid(_))));
        assert!(matches!(writer.blob(&blob()), Err(Error::Invalid(_))));
    }

    #[test]
    fn a_reader_stops_at_the_first_problem() {
        let text = String::from_utf8(written()).unwrap();
        let truncated = text.lines().take(5).collect::<Vec<_>>().join("\n");
        let mut reader = DumpReader::new(truncated.as_bytes());
        for _ in 0..4 {
            assert!(reader.next().unwrap().is_ok());
        }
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

    /// The first error a reader yields for `text`.
    fn refusal(text: &str) -> String {
        DumpReader::new(text.as_bytes())
            .find_map(Result::err)
            .unwrap()
            .to_string()
    }

    #[test]
    fn a_reader_checks_state_and_stats() {
        let text = String::from_utf8(written()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // A state document after a stats row, or an entry after a state document.
        let swapped = [lines[0], lines[1], lines[2], lines[4], lines[3]].join("\n");
        let error = refusal(&swapped);
        assert!(
            error.contains("dump line 5") && error.contains("out of order"),
            "{error}"
        );
        let swapped = [lines[0], lines[1], lines[3], lines[2]].join("\n");
        assert!(refusal(&swapped).contains("dump line 4"), "{swapped}");
        for (from, to, expect) in [
            (
                "\"AJ+Slnt9\"",
                "\"not base64!\"",
                "dump line 4: state value",
            ),
            (
                "\"period\":\"day\"",
                "\"period\":\"week\"",
                "dump line 6: stats period",
            ),
            (
                "\"kind\":\"group\"",
                "\"kind\":\"package\"",
                "dump line 6: stats kind",
            ),
            (
                "\"name\":\"left-pad\"",
                "\"name\":\"\"",
                "dump line 6: a stats row of kind group",
            ),
            (
                "\"kind\":\"cache\",\"name\":\"\"",
                "\"kind\":\"cache\",\"name\":\"x\"",
                "dump line 5",
            ),
            (
                "\"evictions\":1,",
                "",
                "dump line 6: missing field `evictions`",
            ),
            ("\"stats\":2}", "\"stats\":3}", "it holds"),
            (
                "{\"dump\":{\"version\":2}}",
                "{\"dump\":{\"version\":1}}",
                "version 1",
            ),
        ] {
            assert!(text.contains(from), "{from}");
            let error = refusal(&text.replace(from, to));
            assert!(error.contains(expect), "{from} -> {to}: {error}");
        }
    }

    #[test]
    fn counts_added_since_read_as_zero_and_types_round_trip() {
        let text = String::from_utf8(written()).unwrap();
        // A dump written before the upstream request, not-found, save and refetch counts.
        let older = text.replace(
            ",\"upstream_requests\":0,\"upstream_not_found\":0,\"saves\":0,\"saved_bytes\":0,\"refetched\":0",
            "",
        );
        assert_ne!(older, text);
        let read: Vec<_> = DumpReader::new(older.as_bytes())
            .collect::<Result<_>>()
            .unwrap();
        let [hourly, daily] = stats();
        assert_eq!(read[3], (5, Record::Stats(hourly)));
        assert_eq!(read[4], (6, Record::Stats(daily)));

        let typed = DumpStats {
            period: Period::Hour,
            start_s: 1_764_403_200,
            cache: CacheName::new("oci").unwrap(),
            dimension: Dimension::Type("manifest".to_owned()),
            counts: StatsCounts {
                requests: 4,
                upstream_requests: 2,
                upstream_not_found: 1,
                saves: 3,
                saved_bytes: 7,
                refetched: 1,
                ..StatsCounts::default()
            },
        };
        let mut out = Vec::new();
        let mut writer = DumpWriter::new(&mut out).unwrap();
        writer.stats(&typed).unwrap();
        writer.finish().unwrap();
        let read: Vec<_> = DumpReader::new(out.as_slice())
            .collect::<Result<_>>()
            .unwrap();
        assert_eq!(read, [(2, Record::Stats(typed))]);
    }
}
