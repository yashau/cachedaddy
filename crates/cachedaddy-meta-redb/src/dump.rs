//! The portable dump behind `cachedaddy meta export` and `cachedaddy meta import` (R49).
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
//! in the dump: an import derives them from the entries, so they cannot disagree with them. The
//! `end` record's counts make a truncated dump an error rather than a smaller store. Nothing in
//! it is redb's: any backend can write and read it, so it moves metadata across redb majors and
//! between backends.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use cachedaddy_api::{CacheKey, Digest, Error, Result};
use redb::{Database, Durability, ReadableDatabase, ReadableTable};
use serde::{Deserialize, Serialize};

use crate::tables::{BLOBS, ENTRIES, StoredBlob, StoredEntry, Tables, backend, nanos};
use crate::{Config, cache_name, open_database};

/// The version of the dump format this build writes and reads.
pub const DUMP_VERSION: u32 = 1;

/// Records written to a write transaction at a time during an import.
const IMPORT_BATCH: usize = 4096;

/// What a dump holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    /// Blob records.
    pub blobs: u64,
    /// Entries.
    pub entries: u64,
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

/// Writes the store at `path` as a dump to `out`. The store must not be open elsewhere (stop
/// the server first); the dump is one consistent snapshot. Blocking.
///
/// # Errors
///
/// If the store cannot be opened (missing, open elsewhere, another version: an export needs the
/// build that wrote the store), or reading or writing fails.
pub fn export(path: &Path, out: impl Write) -> Result<Counts> {
    let db = open_database(path, cache_size(), false)?;
    export_from(&db, out)
}

/// Reads the dump `input` into a new store at `path`, which must not exist. The store appears at
/// `path` only once the whole dump has been read and checked; until then it is built beside it,
/// at `<path>.importing`. Blocking.
///
/// # Errors
///
/// [`Error::Invalid`] if `path` exists, or the dump is malformed, of another version, out of
/// order or truncated (naming the line); otherwise the file's error. Then nothing is at `path`.
pub fn import(input: impl BufRead, path: &Path) -> Result<Counts> {
    if path.exists() {
        return Err(Error::Invalid(format!(
            "{} exists: an import makes a new store",
            path.display()
        )));
    }
    let partial = importing(path);
    match fs::remove_file(&partial) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let db = open_database(&partial, cache_size(), true)?;
    let counts = match import_into(&db, input) {
        Ok(counts) => counts,
        Err(error) => {
            drop(db);
            let _ = fs::remove_file(&partial);
            return Err(error);
        }
    };
    drop(db);
    fs::rename(&partial, path)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        File::open(parent)?.sync_all()?;
    }
    Ok(counts)
}

fn cache_size() -> usize {
    usize::try_from(Config::default_cache_size().0).expect("64 MiB fits in usize")
}

fn importing(path: &Path) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(".importing");
    PathBuf::from(name)
}

fn write_line(out: &mut impl Write, line: &Line) -> Result<()> {
    serde_json::to_writer(&mut *out, line).map_err(|error| Error::Other(Box::new(error)))?;
    out.write_all(b"\n")?;
    Ok(())
}

pub(crate) fn export_from(db: &Database, out: impl Write) -> Result<Counts> {
    let mut out = BufWriter::new(out);
    let txn = db.begin_read().map_err(backend)?;
    let mut counts = Counts::default();
    write_line(
        &mut out,
        &Line::Dump(Header {
            version: DUMP_VERSION,
        }),
    )?;
    for row in txn
        .open_table(BLOBS)
        .map_err(backend)?
        .range(..)
        .map_err(backend)?
    {
        let (digest, blob) = row.map_err(backend)?;
        let blob = StoredBlob::from_row(blob.value());
        write_line(
            &mut out,
            &Line::Blob(BlobLine {
                digest: Digest::from_bytes(digest.value()).to_string(),
                size: blob.size,
                last_used_ns: blob.last_used,
                orphaned_at_ns: blob.orphaned_at,
            }),
        )?;
        counts.blobs += 1;
    }
    for row in txn
        .open_table(ENTRIES)
        .map_err(backend)?
        .range(..)
        .map_err(backend)?
    {
        let (key, entry) = row.map_err(backend)?;
        let (cache, key) = key.value();
        let entry = StoredEntry::from_row(entry.value());
        write_line(
            &mut out,
            &Line::Entry(EntryLine {
                cache: cache.to_owned(),
                key: key.to_owned(),
                digest: Digest::from_bytes(entry.digest).to_string(),
                size: entry.size,
                headers: entry.headers,
                etag: entry.etag,
                last_modified: entry.last_modified,
                fetched_at_ns: entry.fetched_at,
                last_used_ns: entry.last_used,
            }),
        )?;
        counts.entries += 1;
    }
    write_line(&mut out, &Line::End(counts))?;
    out.flush()?;
    Ok(counts)
}

/// Where an import is in the dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Header,
    Blobs,
    Entries,
    Ended,
}

fn import_into(db: &Database, input: impl BufRead) -> Result<Counts> {
    let mut section = Section::Header;
    let mut counts = Counts::default();
    let mut batch = Vec::with_capacity(IMPORT_BATCH);
    for (index, line) in input.lines().enumerate() {
        let number = index + 1;
        let bad = |what: String| Error::Invalid(format!("dump line {number}: {what}"));
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let record: Line = serde_json::from_str(&line).map_err(|error| bad(error.to_string()))?;
        section = match (section, &record) {
            (Section::Header, Line::Dump(Header { version })) if *version == DUMP_VERSION => {
                Section::Blobs
            }
            (Section::Header, Line::Dump(Header { version })) => {
                return Err(bad(format!(
                    "dump format version {version}; this build reads version {DUMP_VERSION}"
                )));
            }
            (Section::Header, _) => return Err(bad("a dump starts with its header".to_owned())),
            (Section::Blobs, Line::Blob(_)) => Section::Blobs,
            (Section::Blobs | Section::Entries, Line::Entry(_)) => Section::Entries,
            (Section::Blobs | Section::Entries, Line::End(end)) => {
                apply(db, &mut batch, Durability::None)?;
                if *end != counts {
                    return Err(bad(format!(
                        "the dump says it holds {end:?}, but it holds {counts:?}"
                    )));
                }
                Section::Ended
            }
            (Section::Ended, _) => return Err(bad("records after the end".to_owned())),
            (_, other) => return Err(bad(format!("{other:?} is out of order"))),
        };
        match record {
            Line::Blob(blob) => {
                counts.blobs += 1;
                batch.push((number, Line::Blob(blob)));
            }
            Line::Entry(entry) => {
                counts.entries += 1;
                batch.push((number, Line::Entry(entry)));
            }
            Line::Dump(_) | Line::End(_) => {}
        }
        if batch.len() == IMPORT_BATCH {
            apply(db, &mut batch, Durability::None)?;
        }
    }
    if section != Section::Ended {
        return Err(Error::Invalid(
            "the dump ends without its end record: it is truncated".to_owned(),
        ));
    }
    // A blob the dump listed as referenced, that no entry referred to, is orphaned now so the
    // sweep still finds it; then everything is made durable.
    let now = nanos(SystemTime::now())?;
    let txn = db.begin_write().map_err(backend)?;
    Tables::open(&txn)?.orphan_unreferenced(now)?;
    txn.commit().map_err(backend)?;
    Ok(counts)
}

/// Writes a batch of blob and entry records in one transaction.
fn apply(db: &Database, batch: &mut Vec<(usize, Line)>, durability: Durability) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let mut txn = db.begin_write().map_err(backend)?;
    txn.set_durability(durability)
        .map_err(|error| Error::Other(Box::new(error)))?;
    {
        let mut tables = Tables::open(&txn)?;
        for (number, record) in batch.drain(..) {
            let at = |error: Error| match error {
                Error::Invalid(what) => Error::Invalid(format!("dump line {number}: {what}")),
                error => error,
            };
            match record {
                Line::Blob(blob) => tables
                    .insert_blob(
                        *parse_digest(&blob.digest).map_err(at)?.as_bytes(),
                        StoredBlob {
                            size: blob.size,
                            refs: 0,
                            last_used: blob.last_used_ns,
                            orphaned_at: blob.orphaned_at_ns,
                        },
                    )
                    .map_err(at)?,
                Line::Entry(entry) => {
                    let cache = cache_name(&entry.cache).map_err(|_| {
                        Error::Invalid(format!("dump line {number}: cache name {:?}", entry.cache))
                    })?;
                    let key = CacheKey::new(entry.key);
                    if tables.entry(cache.as_str(), key.as_str())?.is_some() {
                        return Err(Error::Invalid(format!(
                            "dump line {number}: the entry {cache}/{key} appears twice"
                        )));
                    }
                    let stored = StoredEntry {
                        digest: *parse_digest(&entry.digest).map_err(at)?.as_bytes(),
                        size: entry.size,
                        fetched_at: entry.fetched_at_ns,
                        last_used: entry.last_used_ns,
                        etag: entry.etag,
                        last_modified: entry.last_modified,
                        headers: entry.headers,
                    };
                    tables
                        .put_entry(cache.as_str(), key.as_str(), &stored)
                        .map_err(at)?;
                }
                Line::Dump(_) | Line::End(_) => {}
            }
        }
    }
    txn.commit().map_err(backend)?;
    Ok(())
}

fn parse_digest(hex: &str) -> Result<Digest> {
    let digest: Digest = hex.parse()?;
    if digest.to_string() != hex {
        return Err(Error::Invalid(format!("digest {hex:?} is not lowercase")));
    }
    Ok(digest)
}
