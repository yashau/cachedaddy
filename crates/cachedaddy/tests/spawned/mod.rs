//! A `cachedaddy serve` started as a child process by the tests that need the binary itself.
//!
//! Its configuration asks for port 0, and the ports it got are read from its own sockets. A port
//! picked by the test beforehand (bound to port 0, read and let go) could be taken by anything
//! else before the child binds it, or be picked twice; the child then cannot listen and exits, and
//! the test only sees a server that never answers.
//!
//! What it writes goes to files, shown with its exit status whenever it does not get going.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

/// How long a child may take to listen.
const START: Duration = Duration::from_secs(60);

/// A running `cachedaddy serve`, stopped when dropped.
#[derive(Debug)]
pub struct Spawned {
    pub child: Child,
    /// Its standard output: the log.
    pub stdout: PathBuf,
    stderr: PathBuf,
}

impl Spawned {
    /// Starts `command`, its output written to files in `dir`.
    pub fn start(command: &mut Command, dir: &std::path::Path) -> Self {
        let stdout = dir.join("stdout");
        let stderr = dir.join("stderr");
        let child = command
            .stdout(std::fs::File::create(&stdout).unwrap())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        Self {
            child,
            stdout,
            stderr,
        }
    }

    /// The ports it listens on at `ips`, one each, once it listens on all of them. Panics with
    /// [`Self::report`] if it exits first or takes longer than a minute.
    pub fn ports<const N: usize>(&mut self, ips: [Ipv4Addr; N]) -> [u16; N] {
        let deadline = Instant::now() + START;
        loop {
            let listening = self.listening();
            let found = ips.map(|ip| {
                listening
                    .iter()
                    .find(|(address, _)| *address == ip)
                    .map(|(_, port)| *port)
            });
            if found.iter().all(Option::is_some) {
                return found.map(Option::unwrap);
            }
            self.check(deadline, &format!("never listened on all of {ips:?}"));
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Panics with `what` and [`Self::report`] if the child has exited or `deadline` passed.
    pub fn check(&mut self, deadline: Instant, what: &str) {
        let exited = self.child.try_wait().unwrap();
        let going = exited.is_none() && Instant::now() < deadline;
        assert!(going, "{what}:\n{}", self.report(exited));
    }

    /// Its exit status (if it exited) and everything it wrote.
    pub fn report(&self, exited: Option<ExitStatus>) -> String {
        let read = |path: &PathBuf| std::fs::read_to_string(path).unwrap_or_default();
        format!(
            "status: {}\nstdout:\n{}\nstderr:\n{}",
            exited.map_or_else(|| "still running".to_owned(), |status| status.to_string()),
            read(&self.stdout),
            read(&self.stderr),
        )
    }

    /// The IPv4 addresses and ports its own TCP sockets listen on: the sockets among its open
    /// descriptors, looked up by inode in its network namespace's table.
    fn listening(&self) -> Vec<(Ipv4Addr, u16)> {
        let proc = PathBuf::from(format!("/proc/{}", self.child.id()));
        let Ok(fds) = std::fs::read_dir(proc.join("fd")) else {
            return Vec::new();
        };
        let inodes: Vec<String> = fds
            .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
            .filter_map(|target| {
                let target = target.to_str()?;
                Some(
                    target
                        .strip_prefix("socket:[")?
                        .strip_suffix(']')?
                        .to_owned(),
                )
            })
            .collect();
        let table = std::fs::read_to_string(proc.join("net/tcp")).unwrap_or_default();
        table
            .lines()
            .skip(1)
            .filter_map(|line| {
                // sl local_address rem_address st tx:rx tr:when retrnsmt uid timeout inode
                let fields: Vec<&str> = line.split_whitespace().collect();
                let (local, state, inode) = (fields.get(1)?, fields.get(3)?, fields.get(9)?);
                // 0A: TCP_LISTEN.
                if *state != "0A" || !inodes.iter().any(|own| own == inode) {
                    return None;
                }
                let (ip, port) = local.split_once(':')?;
                // The address as the kernel holds it (network order), printed as a native u32.
                let ip = u32::from_str_radix(ip, 16).ok()?.to_ne_bytes();
                Some((Ipv4Addr::from(ip), u16::from_str_radix(port, 16).ok()?))
            })
            .collect()
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
