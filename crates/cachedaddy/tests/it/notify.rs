//! `sd_notify` through the binary: a datagram socket stands where systemd's would, named by
//! `NOTIFY_SOCKET`. `READY=1` comes once the listeners serve; a SIGHUP is wrapped in
//! `RELOADING=1` (with the time) and `READY=1`; SIGTERM says `STOPPING=1`. No network beyond
//! 127.0.0.1.
#![cfg(all(feature = "meta-redb", feature = "blob-fs", feature = "proto-http"))]

use crate::spawned;

use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use spawned::Spawned;

/// The admin listener's address, with port 0.
const ADMIN: Ipv4Addr = Ipv4Addr::LOCALHOST;
/// The client listener's: another loopback address, so the two are told apart.
const LISTENER: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

/// A `cachedaddy serve` whose `NOTIFY_SOCKET` is `systemd`.
struct Served {
    // Dropped (stopped) before its scratch directory goes.
    spawned: Spawned,
    systemd: UnixDatagram,
    admin: SocketAddr,
    listener: SocketAddr,
    _scratch: tempfile::TempDir,
}

impl Served {
    /// Starts it, with the socket at a path or, for `abstract_name`, in the abstract namespace.
    fn start(abstract_name: Option<&str>) -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let (systemd, notify_socket) = match abstract_name {
            None => {
                let path = scratch.path().join("notify");
                (UnixDatagram::bind(&path).unwrap(), path.into_os_string())
            }
            Some(name) => {
                use std::os::linux::net::SocketAddrExt as _;
                let address = std::os::unix::net::SocketAddr::from_abstract_name(name).unwrap();
                (
                    UnixDatagram::bind_addr(&address).unwrap(),
                    format!("@{name}").into(),
                )
            }
        };
        systemd
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let config = scratch.path().join("config.toml");
        std::fs::write(&config, config_text(scratch.path())).unwrap();
        let mut spawned = Spawned::start(
            Command::new(env!("CARGO_BIN_EXE_cachedaddy"))
                .args(["serve", "--config"])
                .arg(&config)
                .env_clear()
                .env("NOTIFY_SOCKET", notify_socket),
            scratch.path(),
        );
        let [admin, listener] = spawned.ports([ADMIN, LISTENER]);
        Self {
            spawned,
            systemd,
            admin: SocketAddr::from((ADMIN, admin)),
            listener: SocketAddr::from((LISTENER, listener)),
            _scratch: scratch,
        }
    }

    /// The next datagram systemd would get.
    fn receive(&mut self) -> String {
        let mut buffer = [0; 4096];
        let length = self.systemd.recv(&mut buffer).unwrap_or_else(|error| {
            let exited = self.spawned.child.try_wait().unwrap();
            panic!(
                "no notification within 60 s ({error}):\n{}",
                self.spawned.report(exited)
            )
        });
        String::from_utf8(buffer[..length].to_vec()).unwrap()
    }

    /// The next datagram that is not a bare status line.
    fn receive_state(&mut self) -> String {
        loop {
            let message = self.receive();
            if !message.starts_with("STATUS=") {
                return message;
            }
        }
    }

    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .args(["-s", name, &self.spawned.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success(), "kill -s {name}: {status}");
    }
}

fn get(address: SocketAddr, path: &str) -> String {
    let mut stream =
        TcpStream::connect(address).unwrap_or_else(|error| panic!("connect to {address}: {error}"));
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn config_text(scratch: &Path) -> String {
    format!(
        r#"
        [admin]
        address = "{ADMIN}:0"

        [[listener]]
        address = "{LISTENER}:0"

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

/// `CLOCK_MONOTONIC` in microseconds, read here rather than through the binary's own function.
fn monotonic_usec() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    u64::try_from(now.tv_sec).unwrap() * 1_000_000 + u64::try_from(now.tv_nsec).unwrap() / 1_000
}

/// The `MONOTONIC_USEC` of a `RELOADING=1` message.
fn monotonic(message: &str) -> u64 {
    message
        .lines()
        .find_map(|line| line.strip_prefix("MONOTONIC_USEC="))
        .unwrap_or_else(|| panic!("no MONOTONIC_USEC in {message:?}"))
        .parse()
        .unwrap()
}

fn ready_reload_stop(abstract_name: Option<&str>) {
    let mut served = Served::start(abstract_name);

    // READY=1 only once every listener serves: at that moment both answer.
    let ready = served.receive_state();
    assert_eq!(ready, "READY=1\nSTATUS=serving 1 cache");
    let startupz = get(served.admin, "/startupz");
    assert!(startupz.starts_with("HTTP/1.1 200"), "{startupz}");
    let client = get(served.listener, "/");
    assert!(client.starts_with("HTTP/1.1 "), "{client}");

    // A reload: RELOADING=1 stamped after the signal was sent, then READY=1 once applied.
    let before = monotonic_usec();
    served.signal("HUP");
    let reloading = served.receive_state();
    let after = monotonic_usec();
    assert!(reloading.starts_with("RELOADING=1\n"), "{reloading:?}");
    let stamp = monotonic(&reloading);
    assert!(
        before <= stamp && stamp <= after,
        "MONOTONIC_USEC {stamp} not within {before}..={after}"
    );
    let reloaded = served.receive_state();
    assert_eq!(
        reloaded,
        "READY=1\nSTATUS=serving 1 cache; configuration reloaded"
    );

    // SIGTERM: STOPPING=1 as the drain starts, then a clean exit.
    served.signal("TERM");
    let stopping = served.receive_state();
    assert!(stopping.starts_with("STOPPING=1\n"), "{stopping:?}");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = served.spawned.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "still running 30 s after SIGTERM"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "{status}");
}

#[test]
fn notifies_ready_reloading_and_stopping() {
    ready_reload_stop(None);
}

#[test]
fn notifies_an_abstract_socket() {
    ready_reload_stop(Some(&format!(
        "cachedaddy-notify-binary-{}",
        std::process::id()
    )));
}
