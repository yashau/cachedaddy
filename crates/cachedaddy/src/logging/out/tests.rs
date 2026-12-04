use std::io::{self, Write};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing_subscriber::fmt::MakeWriter as _;

use super::{Limits, Out};

/// Records each `write` it is given; the first one waits until `go` says so.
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
            wait.recv().unwrap();
        }
        self.writes.lock().unwrap().push(bytes.to_vec());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn limits(bound: usize, batch: usize, gather: Duration) -> Limits {
    Limits {
        bound,
        batch,
        gather,
    }
}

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
