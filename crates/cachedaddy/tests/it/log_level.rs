//! The log level through the binary: a mode hides what is below it (an access line counts at
//! its status's level: a 200's at `info`, a 404's at `warning`, a 502's at `error`); SIGHUP applies a changed `[log] level`; `POST /log-level` changes it for a while,
//! with `[admin] auth`, and it comes back; `serve --log-level` wins over the configuration, on a
//! reload too. No network beyond 127.0.0.1.
#![cfg(all(
    feature = "meta-redb",
    feature = "blob-fs",
    feature = "proto-http",
    feature = "auth-static"
))]

use crate::spawned;

use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use spawned::Spawned;

/// The token `ops` presents to the admin listener; the configuration holds its SHA-256.
const TOKEN: &str = "test";
const TOKEN_SHA256: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

/// The admin listener's address, with port 0.
const ADMIN: Ipv4Addr = Ipv4Addr::LOCALHOST;
/// The client listener's: another loopback address, so the two are told apart.
const LISTENER: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

/// A `cachedaddy serve` writing its log to a file.
struct Served {
    // Dropped (stopped) before its scratch directory goes.
    spawned: Spawned,
    config: PathBuf,
    admin: SocketAddr,
    listener: SocketAddr,
    origin: u16,
    scratch: tempfile::TempDir,
}

/// A request answered 200 (through `files.test`, from the origin), refused (404: a host no cache
/// serves), or failed (502: `broken.test`, whose upstream refuses connections).
#[derive(Debug, Clone, Copy)]
enum Kind {
    Answered,
    Refused,
    Failed,
}

/// An origin answering every request 200, on a thread of its own, bound to port 0 and kept
/// bound; returns its port.
fn origin() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });
    port
}

impl Served {
    fn start(level: &str, args: &[&str]) -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let origin = origin();
        let config = scratch.path().join("config.toml");
        std::fs::write(&config, config_text(scratch.path(), origin, level)).unwrap();
        let mut spawned = Spawned::start(
            Command::new(env!("CARGO_BIN_EXE_cachedaddy"))
                .args(["serve", "--config"])
                .arg(&config)
                .args(args)
                .env_clear(),
            scratch.path(),
        );
        let [admin, listener] = spawned.ports([ADMIN, LISTENER]);
        let admin = SocketAddr::from((ADMIN, admin));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !request(admin, "GET", "/startupz", "").starts_with("HTTP/1.1 200") {
            spawned.check(deadline, "never started");
            thread::sleep(Duration::from_millis(20));
        }
        Self {
            spawned,
            config,
            admin,
            listener: SocketAddr::from((LISTENER, listener)),
            origin,
            scratch,
        }
    }

    /// Writes the configuration again with `level`, and sends SIGHUP.
    fn reload(&self, level: &str) {
        let text = config_text(self.scratch.path(), self.origin, level);
        std::fs::write(&self.config, text).unwrap();
        let status = Command::new("kill")
            .args(["-s", "HUP", &self.spawned.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.spawned.stdout).unwrap()
    }

    /// Waits until the log holds `text`.
    fn wait_for(&self, text: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let log = self.log();
            if log.contains(text) {
                return log;
            }
            assert!(Instant::now() < deadline, "no {text:?} in:\n{log}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The number of access lines written so far.
    fn access_lines(&self) -> usize {
        self.log()
            .matches(r#""target":"cachedaddy::access""#)
            .count()
    }

    /// A client request of `kind`, then whether its access line was written (a line follows its
    /// response quickly; a missing one is given a moment).
    fn logs(&self, kind: Kind) -> bool {
        let before = self.access_lines();
        let host = match kind {
            Kind::Answered => "files.test",
            Kind::Refused => "nothing.test",
            Kind::Failed => "broken.test",
        };
        let answer = request_to(self.listener, host, "GET", "/", "");
        let status = match kind {
            Kind::Answered => "HTTP/1.1 200",
            Kind::Refused => "HTTP/1.1 404",
            Kind::Failed => "HTTP/1.1 502",
        };
        assert!(answer.starts_with(status), "{kind:?}: {answer}");
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if self.access_lines() > before {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

fn request(address: SocketAddr, method: &str, path: &str, headers: &str) -> String {
    request_to(address, "files.test", method, path, headers)
}

fn request_to(address: SocketAddr, host: &str, method: &str, path: &str, headers: &str) -> String {
    let Ok(mut stream) = TcpStream::connect(address) else {
        return String::new();
    };
    let _ = write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}

fn config_text(scratch: &Path, origin: u16, level: &str) -> String {
    format!(
        r#"
        [log]
        level = "{level}"

        [admin]
        address = "{ADMIN}:0"
        auth = ["local"]

        [[auth]]
        name = "local"
        type = "static"
        principals = [{{ name = "ops", token_sha256 = "{TOKEN_SHA256}" }}]

        [[listener]]
        address = "{LISTENER}:0"

        [[cache]]
        name = "files"
        type = "http"
        hosts = ["files.test"]
        upstream = "http://127.0.0.1:{origin}"
        paths = ["/**"]

        [[cache]]
        name = "broken"
        type = "http"
        hosts = ["broken.test"]
        upstream = "http://127.0.0.1:9"
        paths = ["/**"]

        [blob]
        type = "fs"
        path = "{blobs}"

        [metadata]
        type = "redb"
        path = "{metadata}"

        [spool]
        path = "{spool}"
        "#,
        blobs = scratch.join("blobs").display(),
        metadata = scratch.join("metadata.redb").display(),
        spool = scratch.join("spool").display(),
    )
}

#[test]
fn a_reload_and_the_admin_endpoint_change_the_level_while_it_runs() {
    let served = Served::start("warning", &[]);
    // At `warning`: no info lines but the refused and failed requests' access lines.
    assert!(!served.logs(Kind::Answered));
    assert!(served.logs(Kind::Refused));
    assert!(served.logs(Kind::Failed));
    let log = served.log();
    assert!(
        log.lines()
            .filter(|line| line.contains(r#""level":"INFO""#))
            .all(|line| line.contains(r#""target":"cachedaddy::access""#)),
        "{log}"
    );
    // An access line's message comes first among its fields, as the documentation shows it.
    assert!(
        log.lines()
            .filter(|line| line.contains(r#""target":"cachedaddy::access""#))
            .all(|line| line.contains(r#""fields":{"message":"request","method":"#)),
        "{log}"
    );

    // SIGHUP with `info`: the access lines come back, without a restart.
    served.reload("info");
    let log = served.wait_for("SIGHUP: log level changed");
    assert!(
        !log.contains("apply only after a restart"),
        "the level needs no restart:\n{log}"
    );
    assert!(served.logs(Kind::Answered));

    // `POST /log-level`: credentials first; then `error` for a few seconds, and back to `info`.
    let set = "/log-level?level=error&for=3s";
    let refused = request(served.admin, "POST", set, "");
    assert!(refused.starts_with("HTTP/1.1 401"), "{refused}");
    let bearer = format!("Authorization: Bearer {TOKEN}\r\n");
    let answer = request(served.admin, "POST", set, &bearer);
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.contains(r#""level": "error""#), "{answer}");
    let log = served.wait_for("log level changed on request");
    let changed = log
        .lines()
        .find(|line| line.contains("log level changed on request"))
        .unwrap();
    assert!(
        changed.contains(r#""level":"WARN""#) && changed.contains(r#""principal":"ops""#),
        "{changed}"
    );
    // At `error`: the failed requests' access lines only.
    assert!(served.logs(Kind::Failed));
    assert!(!served.logs(Kind::Refused));
    assert!(!served.logs(Kind::Answered));
    served.wait_for("log level back to the configured one");
    assert!(served.logs(Kind::Answered));
}

#[test]
fn serve_log_level_wins_over_the_configuration_on_a_reload_too() {
    let served = Served::start("debug", &["--log-level", "error"]);
    assert!(!served.logs(Kind::Answered));
    assert!(
        !served.log().contains(r#""level":"DEBUG""#),
        "{}",
        served.log()
    );
    // A reload that changes `[log] level` changes nothing: the flag still says `error`. A
    // reload logs at info and warn, which `error` hides; the admin endpoint shows the level.
    served.reload("info");
    thread::sleep(Duration::from_secs(1));
    assert!(!served.logs(Kind::Answered));
    let bearer = format!("Authorization: Bearer {TOKEN}\r\n");
    let answer = request(
        served.admin,
        "POST",
        "/log-level?level=error&for=1s",
        &bearer,
    );
    assert!(answer.contains(r#""configured": "error""#), "{answer}");
}
