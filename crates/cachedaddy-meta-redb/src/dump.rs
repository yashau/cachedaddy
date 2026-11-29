//! The portable dump behind `cachedaddy meta export` and `cachedaddy meta import` (R49), for
//! redb. The format, its reader and its writer are `cachedaddy_api::dump`'s, shared by every
//! backend, so a dump moves metadata across redb majors and between backends.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use cachedaddy_api::dump::{Counts, DumpBlob, DumpEntry, DumpReader, DumpWriter, Record};
use cachedaddy_api::{CacheKey, Digest, Error, Result};
use redb::{Database, Durability, ReadableDatabase, ReadableTable};

use crate::tables::{BLOBS, ENTRIES, StoredBlob, StoredEntry, Tables, backend, nanos};
use crate::{Config, cache_name, open_database};

/// Records written to a write transaction at a time during an import.
const IMPORT_BATCH: usize = 4096;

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

pub(crate) fn export_from(db: &Database, out: impl Write) -> Result<Counts> {
    let mut dump = DumpWriter::new(BufWriter::new(out))?;
    let txn = db.begin_read().map_err(backend)?;
    for row in txn
        .open_table(BLOBS)
        .map_err(backend)?
        .range(..)
        .map_err(backend)?
    {
        let (digest, blob) = row.map_err(backend)?;
        let blob = StoredBlob::from_row(blob.value());
        dump.blob(&DumpBlob {
            digest: Digest::from_bytes(digest.value()),
            size: blob.size,
            last_used_ns: blob.last_used,
            orphaned_at_ns: blob.orphaned_at,
        })?;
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
        dump.entry(DumpEntry {
            cache: cache_name(cache)?,
            key: CacheKey::new(key),
            digest: Digest::from_bytes(entry.digest),
            size: entry.size,
            headers: entry.headers,
            etag: entry.etag,
            last_modified: entry.last_modified,
            fetched_at_ns: entry.fetched_at,
            last_used_ns: entry.last_used,
        })?;
    }
    dump.finish()
}

fn import_into(db: &Database, input: impl BufRead) -> Result<Counts> {
    let mut reader = DumpReader::new(input);
    let mut batch = Vec::with_capacity(IMPORT_BATCH);
    for record in reader.by_ref() {
        batch.push(record?);
        if batch.len() == IMPORT_BATCH {
            apply(db, &mut batch, Durability::None)?;
        }
    }
    apply(db, &mut batch, Durability::None)?;
    // A blob the dump listed as referenced, that no entry referred to, is orphaned now so the
    // sweep still finds it; then everything is made durable.
    let now = nanos(SystemTime::now())?;
    let txn = db.begin_write().map_err(backend)?;
    Tables::open(&txn)?.orphan_unreferenced(now)?;
    txn.commit().map_err(backend)?;
    Ok(reader.counts())
}

/// Writes a batch of blob and entry records in one transaction.
fn apply(db: &Database, batch: &mut Vec<(usize, Record)>, durability: Durability) -> Result<()> {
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
                Record::Blob(blob) => tables
                    .insert_blob(
                        *blob.digest.as_bytes(),
                        StoredBlob {
                            size: blob.size,
                            refs: 0,
                            last_used: blob.last_used_ns,
                            orphaned_at: blob.orphaned_at_ns,
                        },
                    )
                    .map_err(at)?,
                Record::Entry(entry) => {
                    let (cache, key) = (entry.cache, entry.key);
                    if tables.entry(cache.as_str(), key.as_str())?.is_some() {
                        return Err(Error::Invalid(format!(
                            "dump line {number}: the entry {cache}/{key} appears twice"
                        )));
                    }
                    let stored = StoredEntry {
                        digest: *entry.digest.as_bytes(),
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
            }
        }
    }
    txn.commit().map_err(backend)?;
    Ok(())
}
