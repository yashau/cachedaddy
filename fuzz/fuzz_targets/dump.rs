//! The metadata dump reader (`cachedaddy metadata import`): JSON lines from a file the operator
//! hands it, possibly truncated, edited or from another build.
//!
//! Invariants: reading never panics; and a dump that reads without error round-trips: written
//! again with the dump writer, it reads back as the same records and the same counts.

#![no_main]

use cachedaddy_api::dump::{DumpReader, DumpWriter, Record};

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let mut reader = DumpReader::new(data);
    let mut records = Vec::new();
    for item in reader.by_ref() {
        match item {
            Ok((_, record)) => records.push(record),
            Err(_) => return,
        }
    }
    let counts = reader.counts();
    let mut written = Vec::new();
    let mut writer = DumpWriter::new(&mut written).expect("a dump writes to memory");
    for record in &records {
        match record {
            Record::Blob(blob) => writer.blob(blob),
            Record::Entry(entry) => writer.entry(entry.clone()),
            Record::State(state) => writer.state(state),
            Record::Stats(stats) => writer.stats(stats),
        }
        .unwrap_or_else(|error| panic!("a record read back does not write: {error}"));
    }
    assert_eq!(writer.finish().expect("the end record writes"), counts);
    let mut again = DumpReader::new(&written[..]);
    let reread: Vec<Record> = again
        .by_ref()
        .map(|item| item.map(|(_, record)| record))
        .collect::<Result<_, _>>()
        .unwrap_or_else(|error| panic!("a dump written from records read does not read: {error}"));
    assert_eq!(reread, records, "records changed in a round trip");
    assert_eq!(again.counts(), counts);
});
