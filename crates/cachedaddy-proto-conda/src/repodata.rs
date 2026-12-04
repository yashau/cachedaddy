//! A subdir's repodata (`repodata.json`, `current_repodata.json`) read and written again as a
//! stream: its records are the members of `packages` (`.tar.bz2` files) and `packages.conda`,
//! each a file name and the file's record. [`times`] reads the records' `timestamp`s;
//! [`filter`] writes the document again without the held files' members, every other byte as
//! upstream wrote it (members' whitespace between them aside), so what conda, mamba and pixi
//! read of it is unchanged but for the files left out. Only one record is ever held whole.

use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use std::time::SystemTime;

use serde::Deserialize;

/// The most one record may take, or one file name: conda-forge's largest records are a few
/// kilobytes.
const MAX_RECORD: usize = 16 << 20;

/// The members whose values are records keyed by file name.
const RECORDS: [&str; 2] = ["packages", "packages.conda"];

/// Why a document cannot be read.
fn invalid(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

/// The files of `document` built after `cutoff`, each at its `timestamp`. A record without one
/// (or with one that is not a time) is not listed: it is let through, as conda's own channels
/// leave some files undated.
pub(crate) fn times(
    document: &mut dyn BufRead,
    cutoff: SystemTime,
) -> io::Result<Vec<(String, SystemTime)>> {
    let mut found = Vec::new();
    let mut record = Vec::new();
    walk(document, &mut io::sink(), |file, value, _| {
        record.clear();
        value.capture(&mut record)?;
        if let Some(at) = timestamp(&record)
            && at > cutoff
        {
            found.push((file.to_owned(), at));
        }
        Ok(())
    })?;
    Ok(found)
}

/// Writes `document` to `out` without the records of the files in `held`; how many it left out.
pub(crate) fn filter(
    document: &mut dyn BufRead,
    out: &mut dyn Write,
    held: &HashSet<&str>,
) -> io::Result<usize> {
    let mut dropped = 0;
    walk(document, out, |file, value, out| {
        if held.contains(file) {
            dropped += 1;
            value.skip()
        } else {
            out.member(value)
        }
    })?;
    Ok(dropped)
}

/// A record's `timestamp`, read as shards' are.
fn timestamp(record: &[u8]) -> Option<SystemTime> {
    #[derive(Deserialize)]
    struct Stamped {
        timestamp: Option<serde_json::Number>,
    }
    let stamped: Stamped = serde_json::from_slice(record).ok()?;
    let number = stamped.timestamp?;
    number.as_u64().map_or_else(
        || number.as_f64().and_then(crate::shards::float_time),
        crate::shards::time,
    )
}

/// The bytes of a document, read one at a time from its buffer.
struct Scan<'a> {
    input: &'a mut dyn BufRead,
}

impl Scan<'_> {
    /// The next byte, not consumed; `None` at the end.
    fn peek(&mut self) -> io::Result<Option<u8>> {
        loop {
            match self.input.fill_buf() {
                Ok(buf) => return Ok(buf.first().copied()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// The next byte past any whitespace, not consumed.
    fn token(&mut self) -> io::Result<Option<u8>> {
        while let Some(byte) = self.peek()? {
            if !matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                return Ok(Some(byte));
            }
            self.input.consume(1);
        }
        Ok(None)
    }

    /// Consumes `byte`, past any whitespace, or fails.
    fn expect(&mut self, byte: u8) -> io::Result<()> {
        if self.token()? == Some(byte) {
            self.input.consume(1);
            Ok(())
        } else {
            Err(invalid(format!("{} expected", char::from(byte))))
        }
    }

    /// A member's name: its bytes as written (with their quotes) and its text.
    fn name(&mut self) -> io::Result<(Vec<u8>, String)> {
        let mut raw = Vec::new();
        if self.token()? != Some(b'"') {
            return Err(invalid("a member name expected"));
        }
        Value { scan: self }.copy_into(&mut |chunk| {
            if raw.len() + chunk.len() > MAX_RECORD {
                return Err(invalid("a member name is too long"));
            }
            raw.extend_from_slice(chunk);
            Ok(())
        })?;
        let text: String =
            serde_json::from_slice(&raw).map_err(|_| invalid("a member name is not a string"))?;
        Ok((raw, text))
    }
}

/// One member's value, still to be read: copied, captured or skipped.
struct Value<'s, 'a> {
    scan: &'s mut Scan<'a>,
}

impl Value<'_, '_> {
    /// Passes the value's bytes, as written, to `sink` a buffer at a time.
    fn copy_into(self, sink: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        let scan = self.scan;
        let first = scan.token()?.ok_or_else(|| invalid("a value expected"))?;
        // A number or a literal: up to the next delimiter.
        if !matches!(first, b'"' | b'{' | b'[') {
            if matches!(first, b',' | b'}' | b']' | b':') {
                return Err(invalid("a value expected"));
            }
            loop {
                let buf = scan.input.fill_buf()?;
                let end = buf
                    .iter()
                    .position(|b| matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'));
                let take = end.unwrap_or(buf.len());
                if take == 0 && buf.is_empty() {
                    return Ok(());
                }
                sink(&buf[..take])?;
                scan.input.consume(take);
                if end.is_some() {
                    return Ok(());
                }
            }
        }
        let (mut depth, mut string, mut escaped) = (0_usize, false, false);
        loop {
            let buf = scan.input.fill_buf()?;
            if buf.is_empty() {
                return Err(invalid("it ends inside a value"));
            }
            let mut end = None;
            for (at, &byte) in buf.iter().enumerate() {
                if string {
                    if escaped {
                        escaped = false;
                    } else if byte == b'\\' {
                        escaped = true;
                    } else if byte == b'"' {
                        string = false;
                        if depth == 0 {
                            end = Some(at + 1);
                            break;
                        }
                    }
                    continue;
                }
                match byte {
                    b'"' => string = true,
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth = depth
                            .checked_sub(1)
                            .ok_or_else(|| invalid("a bracket closes nothing"))?;
                        if depth == 0 {
                            end = Some(at + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let take = end.unwrap_or(buf.len());
            sink(&buf[..take])?;
            scan.input.consume(take);
            if end.is_some() {
                return Ok(());
            }
        }
    }

    /// The value's bytes, appended to `into` (at most [`MAX_RECORD`] of them).
    fn capture(self, into: &mut Vec<u8>) -> io::Result<()> {
        self.copy_into(&mut |chunk| {
            if into.len() + chunk.len() > MAX_RECORD {
                return Err(invalid(format!(
                    "a record is larger than {MAX_RECORD} bytes"
                )));
            }
            into.extend_from_slice(chunk);
            Ok(())
        })
    }

    /// Reads past the value.
    fn skip(self) -> io::Result<()> {
        self.copy_into(&mut |_| Ok(()))
    }
}

/// Where kept members go: commas between them.
struct Out<'w> {
    writer: &'w mut dyn Write,
    first: bool,
    name: Vec<u8>,
}

impl Out<'_> {
    /// Writes the member whose name was read last, with `value`.
    fn member(&mut self, value: Value<'_, '_>) -> io::Result<()> {
        if !self.first {
            self.writer.write_all(b",")?;
        }
        self.first = false;
        self.writer.write_all(&self.name)?;
        self.writer.write_all(b":")?;
        value.copy_into(&mut |chunk| self.writer.write_all(chunk))
    }
}

/// Reads `document`, a JSON object, writing it to `out` with each record passed to `record` (its
/// file name, its value, and where to write it if kept); every other member is copied.
fn walk(
    document: &mut dyn BufRead,
    out: &mut dyn Write,
    mut record: impl FnMut(&str, Value<'_, '_>, &mut Out<'_>) -> io::Result<()>,
) -> io::Result<()> {
    let mut scan = Scan { input: document };
    scan.expect(b'{')?;
    let mut top = Out {
        writer: out,
        first: true,
        name: Vec::new(),
    };
    top.writer.write_all(b"{")?;
    if scan.token()? == Some(b'}') {
        scan.input.consume(1);
    } else {
        loop {
            let (raw, name) = scan.name()?;
            scan.expect(b':')?;
            top.name = raw;
            if RECORDS.contains(&name.as_str()) && scan.token()? == Some(b'{') {
                if !top.first {
                    top.writer.write_all(b",")?;
                }
                top.first = false;
                top.writer.write_all(&top.name)?;
                top.writer.write_all(b":")?;
                records(&mut scan, top.writer, &mut record)?;
            } else {
                top.member(Value { scan: &mut scan })?;
            }
            match scan.token()? {
                Some(b',') => scan.input.consume(1),
                Some(b'}') => {
                    scan.input.consume(1);
                    break;
                }
                _ => return Err(invalid(", or } expected")),
            }
        }
    }
    top.writer.write_all(b"}")?;
    if scan.token()?.is_some() {
        return Err(invalid("something follows the document"));
    }
    Ok(())
}

/// One object of records, each passed to `record`.
fn records(
    scan: &mut Scan<'_>,
    out: &mut dyn Write,
    record: &mut impl FnMut(&str, Value<'_, '_>, &mut Out<'_>) -> io::Result<()>,
) -> io::Result<()> {
    scan.expect(b'{')?;
    out.write_all(b"{")?;
    let mut inner = Out {
        writer: out,
        first: true,
        name: Vec::new(),
    };
    if scan.token()? == Some(b'}') {
        scan.input.consume(1);
    } else {
        loop {
            let (raw, file) = scan.name()?;
            scan.expect(b':')?;
            inner.name = raw;
            record(&file, Value { scan }, &mut inner)?;
            match scan.token()? {
                Some(b',') => scan.input.consume(1),
                Some(b'}') => {
                    scan.input.consume(1);
                    break;
                }
                _ => return Err(invalid(", or } expected among the records")),
            }
        }
    }
    inner.writer.write_all(b"}")
}

#[cfg(test)]
#[path = "repodata_tests.rs"]
mod tests;
