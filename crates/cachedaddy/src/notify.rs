//! Service state for systemd: `sd_notify(3)`'s datagrams to `$NOTIFY_SOCKET`, without libsystemd.
//!
//! Under `Type=notify` or `Type=notify-reload` systemd counts the service as started only once it
//! says `READY=1`, and holds `systemctl reload` back until then. `serve` says `READY=1` once every
//! listener is bound and serving; around a reload, `RELOADING=1` with `MONOTONIC_USEC` (the
//! `Type=notify-reload` protocol, systemd 253 and later) and then `READY=1`; `STOPPING=1` when the
//! drain starts; and a `STATUS=` line with each. With `WatchdogSec=` in the unit it also says
//! `WATCHDOG=1` at half the interval systemd gives (see [`Notifier::watchdog`]).
//!
//! Without `NOTIFY_SOCKET` every call does nothing. The variables are left set: cachedaddy starts
//! no child processes, and unsetting a variable is `unsafe` in a running process.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::time::Duration;

/// Where systemd listens for this service's state, and the watchdog interval it asks for.
#[derive(Debug, Default)]
pub struct Notifier {
    socket: Option<(UnixDatagram, SocketAddr)>,
    watchdog: Option<Duration>,
}

impl Notifier {
    /// The notifier systemd's variables describe: `NOTIFY_SOCKET`, and `WATCHDOG_USEC` with
    /// `WATCHDOG_PID`. Without `NOTIFY_SOCKET`, one that does nothing.
    ///
    /// # Errors
    ///
    /// `NOTIFY_SOCKET` is set but names no Unix socket this process can send to (a `vsock:`
    /// address, say), or a socket cannot be made.
    pub fn from_env() -> io::Result<Self> {
        Self::from_vars(
            std::env::var_os("NOTIFY_SOCKET").as_deref(),
            std::env::var_os("WATCHDOG_USEC").as_deref(),
            std::env::var_os("WATCHDOG_PID").as_deref(),
        )
    }

    /// As [`Notifier::from_env`], from the variables' values.
    ///
    /// # Errors
    ///
    /// As [`Notifier::from_env`].
    pub fn from_vars(
        notify_socket: Option<&OsStr>,
        watchdog_usec: Option<&OsStr>,
        watchdog_pid: Option<&OsStr>,
    ) -> io::Result<Self> {
        let Some(path) = notify_socket.filter(|path| !path.is_empty()) else {
            return Ok(Self::default());
        };
        let address = address(path)?;
        let socket = UnixDatagram::unbound()?;
        // Never hold the runtime up: systemd's queue is large, and a full one is reported.
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket: Some((socket, address)),
            watchdog: watchdog(watchdog_usec, watchdog_pid),
        })
    }

    /// Whether there is anyone to tell.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.socket.is_some()
    }

    /// How often to say `WATCHDOG=1`: half of `WATCHDOG_USEC`, if it is meant for this process.
    #[must_use]
    pub fn watchdog(&self) -> Option<Duration> {
        self.watchdog.map(|interval| interval / 2)
    }

    /// Started and serving.
    pub fn ready(&self, status: &str) {
        self.send(&format!("READY=1\nSTATUS={}", one_line(status)));
    }

    /// A reload starts. Sent after the signal arrived, so its time is after systemd sent it.
    pub fn reloading(&self, status: &str) {
        self.send(&format!(
            "RELOADING=1\nMONOTONIC_USEC={}\nSTATUS={}",
            monotonic_usec(),
            one_line(status)
        ));
    }

    /// The drain starts.
    pub fn stopping(&self, status: &str) {
        self.send(&format!("STOPPING=1\nSTATUS={}", one_line(status)));
    }

    /// Still alive (`WatchdogSec=`).
    pub fn watchdog_ping(&self) {
        self.send("WATCHDOG=1");
    }

    /// A free-form status line for `systemctl status`.
    pub fn status(&self, status: &str) {
        self.send(&format!("STATUS={}", one_line(status)));
    }

    fn send(&self, message: &str) {
        let Some((socket, address)) = &self.socket else {
            return;
        };
        if let Err(error) = socket.send_to_addr(message.as_bytes(), address) {
            let state = message.lines().next().unwrap_or_default();
            tracing::warn!(%error, state, "cannot tell systemd the service's state");
        }
    }
}

/// A status as one line: a line break in it would start another assignment.
fn one_line(status: &str) -> String {
    status.replace(['\n', '\r'], " ")
}

/// The address `NOTIFY_SOCKET` names: an absolute path, or `@` and an abstract name.
fn address(value: &OsStr) -> io::Result<SocketAddr> {
    match value.as_bytes() {
        [b'/', ..] => SocketAddr::from_pathname(value),
        [b'@', name @ ..] => abstract_address(name),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "NOTIFY_SOCKET={}: neither an absolute path nor @ and an abstract name",
                OsString::from(value).display()
            ),
        )),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn abstract_address(name: &[u8]) -> io::Result<SocketAddr> {
    use std::os::linux::net::SocketAddrExt as _;
    SocketAddr::from_abstract_name(name)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn abstract_address(_name: &[u8]) -> io::Result<SocketAddr> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "NOTIFY_SOCKET names an abstract socket, which only Linux has",
    ))
}

/// The watchdog interval, if systemd set one for this process: `WATCHDOG_PID`, when set, must be
/// this process's id (a child that inherited the variables does not answer for the service).
fn watchdog(usec: Option<&OsStr>, pid: Option<&OsStr>) -> Option<Duration> {
    let usec: u64 = usec?.to_str()?.parse().ok().filter(|&usec| usec > 0)?;
    if let Some(pid) = pid
        && pid.to_str()?.parse::<u32>().ok()? != std::process::id()
    {
        return None;
    }
    Some(Duration::from_micros(usec))
}

/// `CLOCK_MONOTONIC` in microseconds, the clock systemd compares `MONOTONIC_USEC` with.
#[must_use]
fn monotonic_usec() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    let seconds = u64::try_from(now.tv_sec).unwrap_or_default();
    let micros = u64::try_from(now.tv_nsec / 1_000).unwrap_or_default();
    seconds * 1_000_000 + micros
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::net::UnixDatagram;
    use std::time::Duration;

    use super::Notifier;

    /// `CLOCK_MONOTONIC` in microseconds, read independently of the module's own function.
    fn monotonic_usec() -> u64 {
        let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        u64::try_from(now.tv_sec).unwrap() * 1_000_000 + u64::try_from(now.tv_nsec).unwrap() / 1_000
    }

    fn receive(socket: &UnixDatagram) -> String {
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut buffer = [0; 4096];
        let length = socket
            .recv(&mut buffer)
            .expect("nothing received within 5 s");
        String::from_utf8(buffer[..length].to_vec()).unwrap()
    }

    #[test]
    fn without_notify_socket_it_does_nothing() {
        let notifier = Notifier::from_vars(None, Some(OsStr::new("1000000")), None).unwrap();
        assert!(!notifier.enabled());
        assert_eq!(notifier.watchdog(), None);
        notifier.ready("serving");
        let empty = Notifier::from_vars(Some(OsStr::new("")), None, None).unwrap();
        assert!(!empty.enabled());
    }

    #[test]
    fn sends_each_state_to_a_path() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("notify");
        let systemd = UnixDatagram::bind(&path).unwrap();
        let notifier = Notifier::from_vars(Some(path.as_os_str()), None, None).unwrap();
        assert!(notifier.enabled());
        notifier.ready("serving 2 caches");
        assert_eq!(receive(&systemd), "READY=1\nSTATUS=serving 2 caches");
        let before = monotonic_usec();
        notifier.reloading("reloading");
        let after = monotonic_usec();
        let reloading = receive(&systemd);
        let mut lines = reloading.lines();
        assert_eq!(lines.next(), Some("RELOADING=1"));
        let usec: u64 = lines
            .next()
            .and_then(|line| line.strip_prefix("MONOTONIC_USEC="))
            .unwrap()
            .parse()
            .unwrap();
        assert!(before <= usec && usec <= after, "{before} {usec} {after}");
        assert_eq!(lines.next(), Some("STATUS=reloading"));
        notifier.stopping("draining");
        assert_eq!(receive(&systemd), "STOPPING=1\nSTATUS=draining");
        notifier.watchdog_ping();
        assert_eq!(receive(&systemd), "WATCHDOG=1");
        notifier.status("one\nSTOPPING=1\r");
        assert_eq!(receive(&systemd), "STATUS=one STOPPING=1 ");
    }

    #[test]
    fn sends_to_an_abstract_socket() {
        use std::os::linux::net::SocketAddrExt as _;
        let name = format!("cachedaddy-notify-test-{}", std::process::id());
        let address = std::os::unix::net::SocketAddr::from_abstract_name(&name).unwrap();
        let systemd = UnixDatagram::bind_addr(&address).unwrap();
        let notifier =
            Notifier::from_vars(Some(OsStr::new(&format!("@{name}"))), None, None).unwrap();
        notifier.ready("serving");
        assert_eq!(receive(&systemd), "READY=1\nSTATUS=serving");
    }

    #[test]
    fn refuses_what_is_not_a_unix_socket() {
        let error = Notifier::from_vars(Some(OsStr::new("vsock:2:1234")), None, None).unwrap_err();
        assert!(
            error.to_string().contains("NOTIFY_SOCKET=vsock:2:1234"),
            "{error}"
        );
    }

    #[test]
    fn watchdog_at_half_the_interval_for_this_process_only() {
        let socket = Some(OsStr::new("/run/systemd/notify"));
        let usec = Some(OsStr::new("10000000"));
        let ours = std::process::id().to_string();
        let interval = |pid: Option<&str>| {
            Notifier::from_vars(socket, usec, pid.map(OsStr::new))
                .unwrap()
                .watchdog()
        };
        assert_eq!(interval(None), Some(Duration::from_secs(5)));
        assert_eq!(interval(Some(&ours)), Some(Duration::from_secs(5)));
        assert_eq!(interval(Some("1")), None);
        assert_eq!(interval(Some("x")), None);
        let zero = Notifier::from_vars(socket, Some(OsStr::new("0")), None).unwrap();
        assert_eq!(zero.watchdog(), None);
    }
}
