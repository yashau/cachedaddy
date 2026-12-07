//! stdout's JSON lines, written straight into one buffer per thread: the same text as
//! `tracing_subscriber`'s JSON format (`timestamp`, `level`, `fields`, `target`), without its
//! generic serializer, which cost a third of a small cached answer's CPU in the access line alone.
//! An event inside a span this layer sees goes to that format instead, which also writes the spans.
//!
//! A line is written to stdout's writer here, not through the `Writer` the layer hands over: that
//! one is the layer's own `String`, which it would then copy to the writer, after this checked the
//! line is UTF-8 to put it there. The layer then writes its buffer, empty, which is nothing.

use std::cell::RefCell;
use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::fmt::format::{Format, Json, Writer};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::registry::LookupSpan;

/// The event format of stdout's JSON layer, which writes its lines to `out`: the layer's own
/// writer.
#[derive(Debug)]
pub(crate) struct Lines<W> {
    /// For events in a span, and for a clock before 1970.
    spans: Format<Json>,
    out: W,
}

impl<W> Lines<W> {
    pub(crate) fn new(out: W) -> Self {
        Self {
            spans: Format::default().json(),
            out,
        }
    }
}

/// What a thread reuses from line to line.
#[derive(Default)]
struct Scratch {
    line: Vec<u8>,
    /// A `Debug` value's text, before it is escaped into the line.
    text: String,
    stamp: Stamp,
    /// The keys and target of the callsites this thread wrote lines for, made once each.
    callsites: Vec<Rendered>,
}

/// The most callsites a thread keeps the keys of; a line from any other escapes them itself.
const CALLSITES: usize = 64;

/// A callsite's keys as a line writes them, each `"name":`, by field index, and its target as a
/// JSON string: the same in every line from it.
struct Rendered {
    callsite: &'static Metadata<'static>,
    keys: Box<[Box<[u8]>]>,
    target: Box<[u8]>,
}

impl Rendered {
    /// The rendering of `callsite`, made on its first line here; `None` when none is kept.
    fn of<'a>(
        callsites: &'a mut Vec<Self>,
        callsite: &'static Metadata<'static>,
    ) -> Option<&'a Self> {
        if let Some(at) = callsites
            .iter()
            .position(|rendered| std::ptr::eq(rendered.callsite, callsite))
        {
            return callsites.get(at);
        }
        if callsites.len() >= CALLSITES {
            return None;
        }
        let rendered = |text: &str, colon: bool| {
            let mut bytes = Vec::with_capacity(text.len() + 3);
            string(&mut bytes, text);
            if colon {
                bytes.push(b':');
            }
            bytes.into_boxed_slice()
        };
        callsites.push(Self {
            callsite,
            keys: callsite
                .fields()
                .iter()
                .map(|field| rendered(field.name(), true))
                .collect(),
            target: rendered(callsite.target(), false),
        });
        callsites.last()
    }
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::default();
}

impl<S, N, W> FormatEvent<S, N> for Lines<W>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'w> FormatFields<'w> + 'static,
    W: for<'w> MakeWriter<'w> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let since = SystemTime::now().duration_since(UNIX_EPOCH);
        let (Ok(since), None, None) = (since, event.parent(), ctx.lookup_current()) else {
            return self.spans.format_event(ctx, writer, event);
        };
        SCRATCH.with(|scratch| {
            // Taken already: a value's `Debug` logged an event of its own.
            let Ok(mut scratch) = scratch.try_borrow_mut() else {
                return self.spans.format_event(ctx, writer, event);
            };
            let Scratch {
                line,
                text,
                stamp,
                callsites,
            } = &mut *scratch;
            let rendered = Rendered::of(callsites, event.metadata());
            line.clear();
            line.extend_from_slice(b"{\"timestamp\":\"");
            stamp.write(since, line);
            line.extend_from_slice(b"\",\"level\":\"");
            line.extend_from_slice(level(*event.metadata().level()).as_bytes());
            line.extend_from_slice(b"\",\"fields\":{");
            event.record(&mut Fields {
                line,
                text,
                first: true,
                keys: rendered.map(|rendered| &*rendered.keys),
            });
            line.extend_from_slice(b"},\"target\":");
            match rendered {
                Some(rendered) => line.extend_from_slice(&rendered.target),
                None => string(line, event.metadata().target()),
            }
            line.extend_from_slice(b"}\n");
            // As the layer writes its lines: a failed write is not the format's error.
            let _ = self.out.make_writer_for(event.metadata()).write_all(line);
            Ok(())
        })
    }
}

/// The line that reports `n` lines dropped because stdout's reader fell behind ([`super::out`]):
/// a warning, as this format writes one, with target `cachedaddy::log`.
pub(super) fn dropped(n: u64) -> Vec<u8> {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut line = Vec::with_capacity(192);
    line.extend_from_slice(b"{\"timestamp\":\"");
    Stamp::default().write(since, &mut line);
    line.extend_from_slice(
        b"\",\"level\":\"WARN\",\"fields\":{\"message\":\"stdout's reader fell behind: log lines were dropped\",\"dropped\":",
    );
    line.extend_from_slice(n.to_string().as_bytes());
    line.extend_from_slice(b"},\"target\":\"cachedaddy::log\"}\n");
    line
}

fn level(level: Level) -> &'static str {
    match level {
        Level::TRACE => "TRACE",
        Level::DEBUG => "DEBUG",
        Level::INFO => "INFO",
        Level::WARN => "WARN",
        Level::ERROR => "ERROR",
    }
}

/// `value` as a JSON string, escaped as `serde_json` escapes it: `"`, `\\` and the control
/// characters below U+0020, nothing else. Nearly every string in a line (the keys, a method, a
/// path, a cache's name) needs no escape: checked eight bytes at a time (see [`dirty`]), it is
/// copied whole. `serde_json`'s table, a byte at a time, was a third of an access line.
fn string(line: &mut Vec<u8>, value: &str) {
    let bytes = value.as_bytes();
    line.reserve(bytes.len() + 2);
    line.push(b'"');
    if dirty(bytes) {
        let mut start = 0;
        for (at, &byte) in bytes.iter().enumerate() {
            if ESCAPED[usize::from(byte)] {
                line.extend_from_slice(&bytes[start..at]);
                escape(line, byte);
                start = at + 1;
            }
        }
        line.extend_from_slice(&bytes[start..]);
    } else {
        line.extend_from_slice(bytes);
    }
    line.push(b'"');
}

/// The bytes a JSON string escapes.
static ESCAPED: [bool; 256] = {
    let mut escaped = [false; 256];
    let mut byte = 0;
    while byte < 0x20 {
        escaped[byte] = true;
        byte += 1;
    }
    escaped[b'"' as usize] = true;
    escaped[b'\\' as usize] = true;
    escaped
};

/// Whether any byte of `bytes` needs an escape: eight at a time as one word, then the rest.
fn dirty(bytes: &[u8]) -> bool {
    const ONES: u64 = u64::from_le_bytes([1; 8]);
    const HIGH: u64 = u64::from_le_bytes([0x80; 8]);
    // Sets a byte's high bit where it is zero (presence is exact; which byte, not always).
    let zero = |word: u64| word.wrapping_sub(ONES) & !word & HIGH;
    let (words, rest) = bytes.as_chunks::<8>();
    for &word in words {
        let word = u64::from_le_bytes(word);
        // Below 0x20, `"` or `\\` (a byte of 0x80 or more is none of them).
        let below = word.wrapping_sub(ONES * 0x20) & !word & HIGH;
        let quote = zero(word ^ (ONES * u64::from(b'"')));
        let backslash = zero(word ^ (ONES * u64::from(b'\\')));
        if below | quote | backslash != 0 {
            return true;
        }
    }
    rest.iter().any(|&byte| ESCAPED[usize::from(byte)])
}

/// The escape `serde_json` writes for `byte`, one that needs it.
fn escape(line: &mut Vec<u8>, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let short = match byte {
        b'"' => b'"',
        b'\\' => b'\\',
        0x08 => b'b',
        0x0c => b'f',
        b'\n' => b'n',
        b'\r' => b'r',
        b'\t' => b't',
        _ => {
            line.extend_from_slice(b"\\u00");
            line.push(HEX[usize::from(byte >> 4)]);
            line.push(HEX[usize::from(byte & 0xf)]);
            return;
        }
    };
    line.extend_from_slice(&[b'\\', short]);
}

/// `value` in JSON. Writing to a `Vec` cannot fail, and every value here serializes.
fn json<T: serde::Serialize + ?Sized>(line: &mut Vec<u8>, value: &T) {
    if serde_json::to_writer(&mut *line, value).is_err() {
        line.extend_from_slice(b"null");
    }
}

/// An event's fields as the members of a JSON object, as `tracing_serde` writes them: what
/// `Visit` does not name here reaches `record_debug`, as it does there.
struct Fields<'a> {
    line: &'a mut Vec<u8>,
    text: &'a mut String,
    first: bool,
    /// The callsite's keys, rendered (see [`Rendered`]).
    keys: Option<&'a [Box<[u8]>]>,
}

impl Fields<'_> {
    fn key(&mut self, field: &Field) {
        if !std::mem::replace(&mut self.first, false) {
            self.line.push(b',');
        }
        if let Some(key) = self.keys.and_then(|keys| keys.get(field.index())) {
            self.line.extend_from_slice(key);
        } else {
            string(self.line, field.name());
            self.line.push(b':');
        }
    }
}

impl Visit for Fields<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.key(field);
        self.text.clear();
        // Into a `String`, which cannot fail; a `Debug` that fails leaves what it wrote.
        let _ = write!(self.text, "{value:?}");
        string(self.line, self.text);
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.key(field);
        string(self.line, value);
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.key(field);
        json(self.line, &value);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.key(field);
        json(self.line, &value);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.key(field);
        json(self.line, &value);
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.key(field);
        json(self.line, &value);
    }
}

/// The RFC 3339 time `tracing_subscriber` writes (UTC, microseconds), its date and time of day
/// worked out once a second.
#[derive(Default)]
struct Stamp {
    /// The second `text` is for, plus one (zero: none yet).
    second: u64,
    text: String,
}

impl Stamp {
    fn write(&mut self, since: Duration, line: &mut Vec<u8>) {
        let second = since.as_secs();
        if self.second != second + 1 {
            self.second = second + 1;
            self.text.clear();
            let (year, month, day) = civil(second / 86_400);
            let time = second % 86_400;
            // `tracing_subscriber`'s `DateTime` (never before 1970 here).
            if year > 9999 {
                let _ = write!(self.text, "+{year}");
            } else {
                let _ = write!(self.text, "{year:04}");
            }
            let _ = write!(
                self.text,
                "-{month:02}-{day:02}T{:02}:{:02}:{:02}.",
                time / 3600,
                time / 60 % 60,
                time % 60
            );
        }
        line.extend_from_slice(self.text.as_bytes());
        let micros = since.subsec_micros();
        let mut digits = [b'0'; 6];
        let mut rest = micros;
        for digit in digits.iter_mut().rev() {
            *digit = b'0' + u8::try_from(rest % 10).unwrap_or(0);
            rest /= 10;
        }
        line.extend_from_slice(&digits);
        line.push(b'Z');
    }
}

/// The year, month and day of `days` after 1970-01-01, in the proleptic Gregorian calendar
/// (Howard Hinnant's `civil_from_days`).
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests;
