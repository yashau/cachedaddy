use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tracing_subscriber::Layer as _;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt as _;

use super::{Lines, Stamp, civil, string};

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Buffer {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

#[derive(Debug)]
struct Failed;

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("it \"failed\"\n badly")
    }
}

impl std::error::Error for Failed {}

/// Events with every kind of field, in and out of spans.
fn events() {
    let none: Option<u64> = None;
    tracing::info!(
        target: "cachedaddy::access",
        method = %"GET",
        host = "example.org",
        path = %"/files/a \"quoted\"\tname\u{1}\u{7f}é/ü",
        status = Some(200_u16),
        bytes = 10_240_u64,
        complete = true,
        duration_ms = 0.035_126_000_000_000_004_f64,
        upstream_ms = none,
        whole = 2.0_f64,
        tiny = 1e-7_f64,
        huge = 1e300_f64,
        nan = f64::NAN,
        negative = -5_i64,
        wide = u128::MAX,
        odd = ?Some("x\"y"),
        client = %std::net::Ipv6Addr::LOCALHOST,
        "request"
    );
    tracing::warn!(
        error = &Failed as &dyn std::error::Error,
        "cannot {} {}",
        "do",
        42
    );
    tracing::error!(target: "cachedaddy::panic", "line one\nline two");
    tracing::debug!(message = "explicit");
    tracing::info!("");
    let span = tracing::info_span!("work", id = 7, name = "a\"b");
    {
        let _entered = span.enter();
        tracing::info!(inner = 1, "in a span");
        let child = tracing::info_span!("child");
        let _child = child.enter();
        tracing::info!("in two spans");
    }
    tracing::info!(parent: &span, "with a parent");
    tracing::info!(parent: None, "without a parent");
    tracing::info!(target: "odd\"target", plain = 0, "quoted\"key" = 1, "tab\tkey" = "v", "odd");
}

/// What `layer` writes for [`events`], each timestamp taken out.
fn lines(fast: bool) -> Vec<String> {
    let buffer = Buffer::default();
    let layer = tracing_subscriber::fmt::layer()
        .json()
        .with_writer(buffer.clone());
    let subscriber = tracing_subscriber::registry().with(if fast {
        layer.event_format(Lines::new(buffer.clone())).boxed()
    } else {
        layer.boxed()
    });
    // Twice: a callsite's first line makes its keys, the next ones reuse them.
    tracing::subscriber::with_default(subscriber, || {
        events();
        events();
    });
    let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    text.split_inclusive('\n').map(untimed).collect()
}

/// `line` with its timestamp taken out.
fn untimed(line: &str) -> String {
    let start = line.find("\"timestamp\":\"").unwrap() + 13;
    let end = start + line[start..].find('"').unwrap();
    assert_eq!(line[start..end].len(), 27, "{line}");
    format!("{}{}", &line[..start], &line[end..])
}

#[test]
fn the_dropped_lines_report_is_a_warning_as_the_format_writes_one() {
    let buffer = Buffer::default();
    let layer = tracing_subscriber::fmt::layer()
        .json()
        .with_writer(buffer.clone());
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!(
            target: "cachedaddy::log",
            dropped = 1234_u64,
            "stdout's reader fell behind: log lines were dropped"
        );
    });
    let reference = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    let report = String::from_utf8(super::dropped(1234)).unwrap();
    assert_eq!(untimed(&report), untimed(&reference));
}

#[test]
fn lines_are_tracing_subscribers_json_byte_for_byte() {
    let reference = lines(false);
    let fast = lines(true);
    assert_eq!(reference.len(), 20, "{reference:#?}");
    for (fast, reference) in fast.iter().zip(&reference) {
        assert_eq!(fast, reference);
    }
    assert_eq!(fast.len(), reference.len());
}

#[test]
fn strings_escape_as_serde_json_does() {
    let check = |value: &str| {
        let mut line = Vec::new();
        string(&mut line, value);
        assert_eq!(
            String::from_utf8(line).unwrap(),
            serde_json::to_string(value).unwrap(),
            "{value:?}"
        );
    };
    check("");
    // Every ASCII character, at every place in and around the eight bytes checked at once.
    for c in (0..=0x7f_u8).map(char::from) {
        for len in 1..=19 {
            for at in 0..len {
                let mut value: String = "a".repeat(len);
                value.replace_range(at..=at, c.encode_utf8(&mut [0; 4]));
                check(&value);
            }
        }
    }
    // Text beyond ASCII is copied as it is, whatever its bytes.
    for value in [
        "caf\u{e9} \u{20ac}\u{1f600}\"\u{7f}\u{80}\u{ff}\\",
        "\u{100}\u{120}\u{15c}\u{122}\u{8a2}\u{1e0c}\u{fffd}\u{10ffff}\n",
        "GET /simple/numpy/ 200 \u{2028}\u{2029}",
    ] {
        check(value);
    }
}

fn stamp(stamp: &mut Stamp, seconds: u64, micros: u32) -> String {
    let mut line = Vec::new();
    stamp.write(Duration::new(seconds, micros * 1000 + 999), &mut line);
    String::from_utf8(line).unwrap()
}

#[test]
fn timestamps_are_rfc_3339_in_microseconds() {
    let mut s = Stamp::default();
    assert_eq!(stamp(&mut s, 0, 0), "1970-01-01T00:00:00.000000Z");
    assert_eq!(stamp(&mut s, 0, 1), "1970-01-01T00:00:00.000001Z");
    assert_eq!(stamp(&mut s, 1, 0), "1970-01-01T00:00:01.000000Z");
    assert_eq!(
        stamp(&mut s, 1_796_371_447, 921_308),
        "2026-12-04T08:04:07.921308Z"
    );
    assert_eq!(
        stamp(&mut s, 951_782_400, 10),
        "2000-02-29T00:00:00.000010Z"
    );
    assert_eq!(
        stamp(&mut s, 1_709_251_199, 999_999),
        "2024-02-29T23:59:59.999999Z"
    );
    assert_eq!(
        stamp(&mut s, 4_102_444_800, 0),
        "2100-01-01T00:00:00.000000Z"
    );
    // Back to an earlier second: worked out again, not the last one's.
    assert_eq!(
        stamp(&mut s, 1_796_371_447, 5),
        "2026-12-04T08:04:07.000005Z"
    );
    assert_eq!(
        stamp(&mut s, 253_402_300_799, 0),
        "9999-12-31T23:59:59.000000Z"
    );
    assert_eq!(
        stamp(&mut s, 253_402_300_800, 0),
        "+10000-01-01T00:00:00.000000Z"
    );
}

#[test]
fn every_day_follows_the_last() {
    let leap = |year: u64| {
        year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
    };
    let (mut year, mut month, mut day) = (1970, 1, 1);
    for days in 0..800_000 {
        assert_eq!(civil(days), (year, month, day), "day {days}");
        let length = match month {
            2 if leap(year) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        day += 1;
        if day > length {
            day = 1;
            month += 1;
            if month > 12 {
                month = 1;
                year += 1;
            }
        }
    }
}
