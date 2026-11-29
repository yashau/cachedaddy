//! Signals during startup, through the binary. A PostgreSQL metadata store whose address
//! accepts connections and never answers holds the startup in opening `[metadata]`, so each
//! signal lands mid-startup, after the blob store has opened. No network beyond 127.0.0.1, and
//! the server never gets as far as listening.
#![cfg(all(feature = "meta-pg", feature = "blob-fs", feature = "proto-http"))]

use std::io::Read as _;
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// A `cachedaddy serve` held in its startup, opening a metadata store that never answers.
struct Starting {
    child: Child,
    /// The store's one connection, kept open (and silent) so the open neither fails nor retries.
    _connection: TcpStream,
    _scratch: tempfile::TempDir,
}

impl Starting {
    /// Starts the server and returns once it is opening the metadata store.
    fn start() -> Self {
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let config = scratch.path().join("config.toml");
        std::fs::write(
            &config,
            config_text(scratch.path(), silent.local_addr().unwrap().port()),
        )
        .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_cachedaddy"))
            .args(["serve", "--config"])
            .arg(&config)
            .env_clear()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        silent.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let connection = loop {
            match silent.accept() {
                Ok((connection, _)) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "the server never opened the store"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept: {error}"),
            }
        };
        Self {
            child,
            _connection: connection,
            _scratch: scratch,
        }
    }

    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .args(["-s", name, &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success(), "kill -s {name}: {status}");
    }

    /// Its exit status, once it has exited within `limit`; `None` if it is still running.
    fn exit_within(&mut self, limit: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Everything it wrote, once it has exited.
    fn output(&mut self) -> String {
        let mut text = String::new();
        if let Some(mut stdout) = self.child.stdout.take() {
            stdout.read_to_string(&mut text).unwrap();
        }
        if let Some(mut stderr) = self.child.stderr.take() {
            stderr.read_to_string(&mut text).unwrap();
        }
        text
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn config_text(scratch: &Path, port: u16) -> String {
    format!(
        r#"
        [admin]
        address = "127.0.0.1:0"

        [[listener]]
        address = "127.0.0.1:0"

        [[cache]]
        name = "files"
        type = "http"
        hosts = ["files.test"]
        upstream = "http://127.0.0.1:9"
        paths = ["/**"]

        [blob]
        type = "fs"
        path = "{blobs}"

        [metadata]
        type = "postgres"
        host = "127.0.0.1"
        port = {port}
        user = "cachedaddy"
        database = "cachedaddy"
        tls = "disable"
        pool = {{ acquire_timeout = "10m" }}

        [spool]
        path = "{spool}"
        "#,
        blobs = scratch.join("blobs").display(),
        spool = scratch.join("spool").display(),
    )
}

/// SIGTERM or SIGINT mid-startup stops it cleanly: the normal exit, not death by the signal.
fn stops_cleanly(name: &str) {
    let mut server = Starting::start();
    server.signal(name);
    let status = server
        .exit_within(Duration::from_secs(30))
        .unwrap_or_else(|| panic!("still running 30 s after {name}"));
    let output = server.output();
    assert!(
        status.success(),
        "{name} during startup: {status} (signal {:?}):\n{output}",
        status.signal()
    );
    assert!(
        output.contains("stopping during startup") && output.contains("stopped"),
        "{output}"
    );
}

#[test]
fn sigterm_during_startup_stops_it_cleanly() {
    stops_cleanly("TERM");
}

#[test]
fn sigint_during_startup_stops_it_cleanly() {
    stops_cleanly("INT");
}

/// SIGHUP mid-startup is kept for once started; the startup carries on, and SIGTERM still stops
/// it cleanly.
#[test]
fn sighup_during_startup_is_harmless() {
    let mut server = Starting::start();
    server.signal("HUP");
    let early = server.exit_within(Duration::from_millis(500));
    if let Some(status) = early {
        panic!(
            "SIGHUP during startup ended it: {status} (signal {:?}):\n{}",
            status.signal(),
            server.output()
        );
    }
    server.signal("TERM");
    let status = server
        .exit_within(Duration::from_secs(30))
        .expect("still running 30 s after SIGTERM");
    let output = server.output();
    assert!(status.success(), "{status}:\n{output}");
    assert!(
        output.contains("SIGHUP during startup: the configuration is loaded again once started"),
        "{output}"
    );
}
