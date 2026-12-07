use std::io::{self, Write};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing_subscriber::fmt::MakeWriter as _;

use super::{Limits, Out};
use crate::config::LogOverflow;

/// Records each `write` it is given; the first one waits until `go` says so (or [`LONG`] passes).
#[derive(Clone)]
struct Recorder {
    writes: Arc<Mutex<Vec<Vec<u8>>>>,
    go: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
}

impl Recorder {
    fn new() -> (Self, mpsc::Sender<()>) {
        let (go, wait) = mpsc::channel();
        let recorder = Self {
            writes: Arc::default(),
            go: Arc::new(Mutex::new(Some(wait))),
        };
        (recorder, go)
    }

    fn text(&self) -> String {
        String::from_utf8(self.writes.lock().unwrap().concat()).unwrap()
    }
}

impl Write for Recorder {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let wait = self.go.lock().unwrap().take();
        if let Some(wait) = wait {
            // At most a while: a test that fails while the writer is held still ends.
            let _ = wait.recv_timeout(LONG);
        }
        self.writes.lock().unwrap().push(bytes.to_vec());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Limits under which every line waits for room (`overflow = "wait"`).
fn limits(bound: usize, batch: usize, gather: Duration) -> Limits {
    Limits {
        bound,
        batch,
        gather,
        overflow: LogOverflow::Wait,
    }
}

/// Limits under which a line that finds the buffer full is dropped (`overflow = "drop"`).
fn dropping(bound: usize, batch: usize, gather: Duration) -> Limits {
    Limits {
        overflow: LogOverflow::Drop,
        ..limits(bound, batch, gather)
    }
}

/// Waits until `sink` is held in its first write.
fn held(sink: &Recorder) {
    while sink.go.lock().unwrap().is_some() {
        std::thread::yield_now();
    }
}

/// Waits until `sink` has been given `n` writes.
fn writes(sink: &Recorder, n: usize) {
    let started = Instant::now();
    while sink.writes.lock().unwrap().len() < n {
        assert!(started.elapsed() < LONG, "fewer than {n} writes");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Runs `log` on a thread of its own; the receiver hears when it is done.
fn on_a_thread(log: impl FnOnce() + Send + 'static) -> mpsc::Receiver<()> {
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        log();
        let _ = done.send(());
    });
    finished
}

/// How long a thread that should not wait is given to finish; one that should wait is watched
/// for [`SHORT`].
const FINISH: Duration = Duration::from_secs(20);
const SHORT: Duration = Duration::from_millis(300);

const LONG: Duration = Duration::from_secs(30);

fn line(out: &Out, text: &str) {
    out.make_writer().write_all(text.as_bytes()).unwrap();
}

/// "line 0\n" to "line {n - 1}\n".
fn numbered(n: usize) -> String {
    (0..n)
        .map(|n| format!("line {n}\n"))
        .collect::<Vec<_>>()
        .concat()
}

#[test]
fn lines_queued_while_the_writer_is_busy_go_out_in_one_write() {
    let (sink, go) = Recorder::new();
    let (direct, _) = Recorder::new();
    let (out, flush) = Out::new(
        Box::new(sink.clone()),
        Box::new(direct),
        limits(1 << 20, 1 << 20, Duration::ZERO),
    )
    .unwrap();
    line(&out, "first\n");
    // The writer is now held in its write of the first line.
    while sink.go.lock().unwrap().is_some() {
        std::thread::yield_now();
    }
    let rest = numbered(100);
    for n in 0..100 {
        line(&out, &format!("line {n}\n"));
    }
    go.send(()).unwrap();
    drop(flush);
    assert_eq!(sink.text(), format!("first\n{rest}"));
    assert_eq!(sink.writes.lock().unwrap().len(), 2);
}

#[test]
fn every_line_arrives_in_order_through_a_small_buffer() {
    let (sink, go) = Recorder::new();
    go.send(()).unwrap();
    let (direct, _) = Recorder::new();
    let (out, flush) = Out::new(
        Box::new(sink.clone()),
        Box::new(direct),
        limits(64, 32, Duration::from_millis(1)),
    )
    .unwrap();
    let threads: Vec<_> = (0..4)
        .map(|thread| {
            let out = out.clone();
            std::thread::spawn(move || {
                for n in 0..500 {
                    line(&out, &format!("{thread} {n:04} padding padding\n"));
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    drop(flush);
    let text = sink.text();
    for thread in 0..4 {
        let theirs: Vec<_> = text
            .lines()
            .filter(|line| line.starts_with(&format!("{thread} ")))
            .collect();
        let expected: Vec<_> = (0..500)
            .map(|n| format!("{thread} {n:04} padding padding"))
            .collect();
        assert_eq!(theirs, expected);
    }
    // Never more than the bound and one line buffered between two writes.
    let longest = sink.writes.lock().unwrap().iter().map(Vec::len).max();
    assert!(longest.unwrap() <= 64 + 24, "{longest:?}");
}

#[test]
fn after_the_flush_lines_are_written_directly() {
    let (sink, go) = Recorder::new();
    go.send(()).unwrap();
    let (direct, ready) = Recorder::new();
    ready.send(()).unwrap();
    let (out, flush) = Out::new(
        Box::new(sink.clone()),
        Box::new(direct.clone()),
        limits(1 << 20, 1 << 20, LONG),
    )
    .unwrap();
    line(&out, "before\n");
    drop(flush);
    assert_eq!(sink.text(), "before\n");
    line(&out, "after\n");
    assert_eq!(direct.text(), "after\n");
    assert_eq!(sink.text(), "before\n");
}

#[test]
fn lines_logged_one_by_one_while_the_writer_gathers_go_out_together() {
    let (sink, go) = Recorder::new();
    go.send(()).unwrap();
    let (direct, _) = Recorder::new();
    let (out, flush) = Out::new(
        Box::new(sink.clone()),
        Box::new(direct),
        limits(1 << 20, 1 << 20, LONG),
    )
    .unwrap();
    for n in 0..20 {
        line(&out, &format!("line {n}\n"));
        std::thread::sleep(Duration::from_millis(2));
    }
    let started = Instant::now();
    drop(flush);
    // Stopping ends the gathering at once.
    assert!(started.elapsed() < LONG / 2);
    assert_eq!(sink.writes.lock().unwrap().len(), 1);
    let all = numbered(20);
    assert_eq!(sink.text(), all);
}

#[test]
fn a_batch_goes_out_without_waiting_out_the_gathering() {
    let (sink, go) = Recorder::new();
    go.send(()).unwrap();
    let (direct, _) = Recorder::new();
    let (out, _flush) = Out::new(
        Box::new(sink.clone()),
        Box::new(direct),
        limits(1 << 20, 100, LONG),
    )
    .unwrap();
    for n in 0..10 {
        line(&out, &format!("line {n:02} of a batch\n"));
    }
    let started = Instant::now();
    while sink.writes.lock().unwrap().is_empty() {
        assert!(started.elapsed() < LONG / 2, "nothing written");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// "line 00\n" to "line {n - 1}\n", eight bytes each.
fn short(n: usize) -> String {
    (0..n)
        .map(|n| format!("line {n:02}\n"))
        .collect::<Vec<_>>()
        .concat()
}

/// An `Out` with a 64-byte buffer whose sink holds its first write, once given "first\n".
fn behind(limits: Limits) -> (Recorder, mpsc::Sender<()>, Out, super::Flush) {
    let (sink, go) = Recorder::new();
    let (direct, _) = Recorder::new();
    let (out, flush) = Out::new(Box::new(sink.clone()), Box::new(direct), limits).unwrap();
    line(&out, "first\n");
    held(&sink);
    (sink, go, out, flush)
}

#[test]
fn a_reader_that_stops_reading_never_holds_up_logging() {
    let (sink, go, out, flush) = behind(dropping(64, 1 << 20, Duration::ZERO));
    let dropped = flush.dropped();
    // Eight of these fill the buffer; the other 92 find it full.
    let logging = out.clone();
    let finished = on_a_thread(move || {
        for line in short(100).split_inclusive('\n') {
            self::line(&logging, line);
        }
    });
    finished
        .recv_timeout(FINISH)
        .expect("logging waited for the reader");
    assert_eq!(dropped.count(), 92);
    go.send(()).unwrap();
    // "first", then the full buffer: the reader has not caught up yet, so no report.
    writes(&sink, 2);
    assert!(!sink.text().contains("dropped"), "{}", sink.text());
    // Caught up: the next buffer did not fill, and the report goes out ahead of it.
    line(&out, "after\n");
    writes(&sink, 4);
    drop(flush);
    let text = sink.text();
    let (before, report) = text.split_once("{\"timestamp\"").unwrap();
    assert_eq!(before, format!("first\n{}", short(8)));
    assert!(
        report.contains("\"level\":\"WARN\"") && report.contains("\"dropped\":92}"),
        "{report}"
    );
    assert!(report.ends_with("}\nafter\n"), "{report}");
    assert_eq!(text.matches("\"dropped\"").count(), 1, "{text}");
    assert_eq!(dropped.count(), 92);
}

#[test]
fn lines_dropped_and_not_yet_reported_are_reported_at_the_end() {
    let (sink, go, out, flush) = behind(dropping(64, 1 << 20, Duration::ZERO));
    for line in short(10).split_inclusive('\n') {
        self::line(&out, line);
    }
    go.send(()).unwrap();
    drop(flush);
    let text = sink.text();
    assert!(
        text.starts_with("first\n") && text.contains(&short(8)),
        "{text}"
    );
    assert!(text.contains("\"dropped\":2}"), "{text}");
}

#[test]
fn a_line_at_error_waits_for_the_reader_while_others_are_dropped() {
    let (sink, go, out, flush) = behind(dropping(64, 1 << 20, Duration::ZERO));
    let dropped = flush.dropped();
    line(&out, &format!("{}\n", "x".repeat(63)));
    let logging = out.clone();
    let finished = on_a_thread(move || {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logging)
            .with_ansi(false)
            .without_time()
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("an info line");
            tracing::warn!("a warning line");
            tracing::error!("an error line");
        });
    });
    assert!(
        finished.recv_timeout(SHORT).is_err(),
        "the error line did not wait"
    );
    assert_eq!(dropped.count(), 2);
    go.send(()).unwrap();
    finished
        .recv_timeout(FINISH)
        .expect("the error line was never written");
    drop(flush);
    let text = sink.text();
    assert!(text.contains("an error line"), "{text}");
    assert!(!text.contains("an info line"), "{text}");
    assert!(!text.contains("a warning line"), "{text}");
}

#[test]
fn with_wait_logging_waits_for_the_reader_and_drops_nothing() {
    let (sink, go, out, flush) = behind(limits(64, 1 << 20, Duration::ZERO));
    let dropped = flush.dropped();
    let logging = out.clone();
    let finished = on_a_thread(move || {
        for line in short(100).split_inclusive('\n') {
            self::line(&logging, line);
        }
    });
    assert!(
        finished.recv_timeout(SHORT).is_err(),
        "logging did not wait for the reader"
    );
    go.send(()).unwrap();
    finished
        .recv_timeout(FINISH)
        .expect("logging never finished");
    drop(flush);
    assert_eq!(dropped.count(), 0);
    assert_eq!(sink.text(), format!("first\n{}", short(100)));
}
