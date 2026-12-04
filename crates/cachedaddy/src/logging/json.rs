//! stdout's JSON lines, written straight into one buffer per thread: the same text as
//! `tracing_subscriber`'s JSON format (`timestamp`, `level`, `fields`, `target`), without its
//! generic serializer, which cost a third of a small cached answer's CPU in the access line alone.
//! An event inside a span this layer sees goes to that format instead, which also writes the spans.

use std::cell::RefCell;
use std::fmt::{self, Write as _};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::{Format, Json, Writer};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

/// The event format of stdout's JSON layer.
#[derive(Debug)]
pub(crate) struct Lines {
    /// For events in a span, and for a clock before 1970.
    spans: Format<Json>,
}

impl Lines {
    pub(crate) fn new() -> Self {
        Self {
            spans: Format::default().json(),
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
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::default();
}

impl<S, N> FormatEvent<S, N> for Lines
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'w> FormatFields<'w> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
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
            let Scratch { line, text, stamp } = &mut *scratch;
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
            });
            line.extend_from_slice(b"},\"target\":");
            string(line, event.metadata().target());
            line.extend_from_slice(b"}\n");
            writer.write_str(std::str::from_utf8(line).map_err(|_| fmt::Error)?)
        })
    }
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

/// `value` as a JSON string, escaped as `serde_json` escapes it.
fn string(line: &mut Vec<u8>, value: &str) {
    json(line, value);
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
}

impl Fields<'_> {
    fn key(&mut self, field: &Field) {
        if !std::mem::replace(&mut self.first, false) {
            self.line.push(b',');
        }
        string(self.line, field.name());
        self.line.push(b':');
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
