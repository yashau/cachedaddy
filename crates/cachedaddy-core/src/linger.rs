//! Closing a connection only once the peer has what was sent on it.
//!
//! hyper closes a connection (HTTP/1 after its last response, HTTP/2 after GOAWAY) by shutting
//! down its write side as soon as the last bytes are written into the socket, and the connection
//! then ends: a drain could end, and the process exit, with megabytes still in the kernel's send
//! queue. After an ordinary exit the kernel goes on sending them. In a container it cannot:
//! Docker removes the port mapping and the namespace's interface once the process exits, the
//! orphaned socket retransmits into nothing, and the host resets the client. Seen on the test
//! VMs: the socket left in FIN-WAIT-1 with 1,289,001 bytes unacknowledged, the host's reset 38 ms
//! after the exit, and curl short by 903,976 bytes (exit 56). So while the listener drains, a
//! connection's shutdown sends the FIN, then waits until the kernel holds nothing unacknowledged
//! for it: the peer has every byte, or it is gone. The wait is bounded by the drain's grace (a
//! cut connection is dropped, waiting or not) and by the listener's idle timeout while the queue
//! does not shrink. A connection with nothing in flight (an idle keep-alive one) closes at once.
//!
//! Only the kernel knows what is unacknowledged. Reading until the peer closes, the portable way,
//! cannot tell a delivered body from one in flight, so it would wait on every idle keep-alive
//! connection whose client does not close when it sees the FIN (urllib3 and Apache `HttpClient`
//! notice only on reuse). `SIOCOUTQ` would tell, but it is an `ioctl` and the workspace forbids
//! unsafe code; `SO_LINGER` blocks a runtime thread in `close` for a fixed time rather than what
//! is left of the grace, and is skipped for sockets the process's exit closes. The same count is
//! in `/proc/net/tcp` (`tx_queue`, `write_seq - snd_una`), by socket inode, so that is where it
//! is read: one read of the table serves every connection waiting at the time. Elsewhere than
//! Linux nothing is waited for: the loss is a Linux network namespace's.
//!
//! It waits only while the listener drains, the one time the process may exit next. A connection
//! that closes while serving (a client's `Connection: close`) leaves its last bytes to the kernel
//! as before, with no table to read on every close.

use std::collections::HashMap;
use std::future::Future as _;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{Instant, Sleep};
use tracing::debug;

use crate::listener::Phase;

/// How often a waiting connection looks at its send queue again.
const POLL: Duration = Duration::from_millis(10);

/// A TCP connection whose shutdown waits until the peer has acknowledged everything sent.
pub(crate) struct Linger {
    stream: TcpStream,
    /// How long the send queue may stay the same size before the wait gives up.
    stall: Duration,
    /// The listener's phase: the wait is only for a drain.
    phase: watch::Receiver<Phase>,
    /// When bytes were last written: a table read before then is too old to say none are left.
    written: std::time::Instant,
    state: State,
}

enum State {
    Open,
    Waiting {
        socket: Socket,
        /// When the queue was last looked at (first, when the write side was shut down): each
        /// look reads a table newer than that.
        checked: std::time::Instant,
        /// The smallest queue seen, and when it was seen.
        least: u64,
        since: Instant,
        tick: Pin<Box<Sleep>>,
    },
    Closed,
}

impl Linger {
    pub(crate) fn new(stream: TcpStream, stall: Duration, phase: watch::Receiver<Phase>) -> Self {
        Self {
            stream,
            stall,
            phase,
            written: std::time::Instant::now(),
            state: State::Open,
        }
    }

    /// Sends up to `count` bytes of `file` from `*offset` straight from the page cache
    /// (`sendfile`), moving `offset` past them, once the socket can take some.
    #[cfg(target_os = "linux")]
    pub(crate) fn poll_send_file(
        &mut self,
        cx: &mut Context<'_>,
        file: &std::fs::File,
        offset: &mut u64,
        count: usize,
    ) -> Poll<io::Result<usize>> {
        loop {
            ready!(self.stream.poll_write_ready(cx))?;
            let stream = &self.stream;
            let sent = stream.try_io(tokio::io::Interest::WRITABLE, || {
                rustix::fs::sendfile(stream, file, Some(&mut *offset), count)
                    .map_err(io::Error::from)
            });
            match sent {
                // Readiness was stale: `try_io` cleared it, so the next poll waits.
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                sent => return self.wrote(Poll::Ready(sent)),
            }
        }
    }

    fn wrote<T>(&mut self, result: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if let Poll::Ready(Ok(_)) = result {
            self.written = std::time::Instant::now();
        }
        result
    }
}

impl AsyncRead for Linger {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Linger {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.wrote(written)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.wrote(written)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        loop {
            match &mut this.state {
                State::Open => {
                    let draining = *this.phase.borrow() != Phase::Running;
                    let socket = draining.then(|| Socket::of(&this.stream)).flatten();
                    // Nothing in flight (an idle keep-alive connection): close at once, without
                    // waiting for the FIN's own acknowledgement.
                    let queued = socket.as_ref().map(|socket| socket.queued(this.written));
                    ready!(Pin::new(&mut this.stream).poll_shutdown(cx))?;
                    if draining {
                        debug!(
                            peer = ?this.stream.peer_addr().ok(),
                            ?queued,
                            "closing a connection while draining"
                        );
                    }
                    this.state = match (socket, queued) {
                        (Some(socket), Some(Queued::Bytes(least))) if least > 0 => State::Waiting {
                            socket,
                            checked: std::time::Instant::now(),
                            least,
                            since: Instant::now(),
                            tick: Box::pin(tokio::time::sleep(POLL)),
                        },
                        _ => State::Closed,
                    };
                }
                State::Waiting {
                    socket,
                    checked,
                    least,
                    since,
                    tick,
                } => {
                    ready!(tick.as_mut().poll(cx));
                    let now = Instant::now();
                    let queued = socket.queued(*checked);
                    *checked = std::time::Instant::now();
                    match queued {
                        Queued::Bytes(0) | Queued::Gone | Queued::Unknown => {
                            debug!(
                                peer = ?this.stream.peer_addr().ok(),
                                ?queued,
                                "the client has every byte, or is gone"
                            );
                            this.state = State::Closed;
                        }
                        Queued::Bytes(left) => {
                            if left < *least {
                                *least = left;
                                *since = now;
                            }
                            if now.duration_since(*since) >= this.stall {
                                debug!(
                                    peer = ?this.stream.peer_addr().ok(),
                                    unacknowledged = left,
                                    "closing a connection whose peer stopped taking its last bytes"
                                );
                                this.state = State::Closed;
                            } else {
                                tick.as_mut().reset(now + POLL);
                            }
                        }
                    }
                }
                State::Closed => return Poll::Ready(Ok(())),
            }
        }
    }
}

/// What the kernel holds unacknowledged on a socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Queued {
    Bytes(u64),
    /// The socket is not in the table: closed (reset by the peer).
    Gone,
    /// It cannot be told here.
    Unknown,
}

/// A socket as `/proc/net/tcp` names it.
struct Socket {
    inode: u64,
    v6: bool,
}

impl Socket {
    #[cfg(target_os = "linux")]
    fn of(stream: &TcpStream) -> Option<Self> {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::MetadataExt as _;
        let v6 = stream.local_addr().ok()?.is_ipv6();
        let path = format!("/proc/self/fd/{}", stream.as_raw_fd());
        let inode = match std::fs::metadata(&path) {
            Ok(metadata) => metadata.ino(),
            Err(error) => {
                debug!(path, %error, "cannot tell a socket's inode");
                return None;
            }
        };
        Some(Self { inode, v6 })
    }

    #[cfg(not(target_os = "linux"))]
    fn of(_stream: &TcpStream) -> Option<Self> {
        None
    }

    /// The queue, from a table read after `after`.
    fn queued(&self, after: std::time::Instant) -> Queued {
        match snapshot(self.v6, after) {
            Some(table) => table
                .get(&self.inode)
                .map_or(Queued::Gone, |&bytes| Queued::Bytes(bytes)),
            None => Queued::Unknown,
        }
    }
}

type Table = Arc<HashMap<u64, u64>>;

/// The send queues of every TCP socket of one family in this network namespace, by inode, from a
/// table whose read began after `after`. The last table read is shared: connections waiting
/// together (polling every [`POLL`]) mostly reuse one read, and idle connections closing together
/// at the start of a drain, whose last write is older than any of them, reuse the first.
fn snapshot(v6: bool, after: std::time::Instant) -> Option<Table> {
    static CACHE: Mutex<[Option<(std::time::Instant, Table)>; 2]> = Mutex::new([None, None]);
    let slot = usize::from(v6);
    {
        let cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((began, table)) = &cache[slot]
            && *began > after
        {
            return Some(Arc::clone(table));
        }
    }
    let began = std::time::Instant::now();
    let path = if v6 {
        "/proc/self/net/tcp6"
    } else {
        "/proc/self/net/tcp"
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            debug!(path, %error, "cannot read the send queues");
            return None;
        }
    };
    let table = Arc::new(send_queues(&text));
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache[slot]
        .as_ref()
        .is_none_or(|(cached, _)| *cached < began)
    {
        cache[slot] = Some((began, Arc::clone(&table)));
    }
    Some(table)
}

/// Each socket's `tx_queue` in a `/proc/net/tcp` or `tcp6` table, by inode. Lines it cannot read
/// are skipped. Listening sockets (inode shared by nothing we wait on) are left in.
fn send_queues(text: &str) -> HashMap<u64, u64> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (tx, _rx) = fields.get(4)?.split_once(':')?;
            let tx = u64::from_str_radix(tx, 16).ok()?;
            let inode = fields.get(9)?.parse().ok()?;
            Some((inode, tx))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_each_sockets_send_queue_by_inode() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 21437 1 0000000000000000 100 0 0 10 0\n\
   1: 0100007F:1F90 0100007F:D4A2 04 0003A2F1:00000010 01:00000014 00000000  1000        0 21500 2 0000000000000000 20 4 30 10 -1\n\
   2: 0100007F:D4A2 0100007F:1F90 01 00000000:00001000 00:00000000 00000000  1000        0 21501 1 0000000000000000 20 4 30 10 -1\n\
   3: garbage\n";
        let queues = send_queues(table);
        assert_eq!(
            queues,
            HashMap::from([(21437, 0), (21500, 0x3_a2f1), (21501, 0)])
        );
    }

    #[test]
    fn reads_a_tcp6_table() {
        let table = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0000000000000000FFFF00000100007F:1F90 0000000000000000FFFF00000100007F:B1C2 01 00010000:00000000 01:00000014 00000000 65532        0 998877 1 0000000000000000 20 4 1 10 -1\n";
        assert_eq!(send_queues(table), HashMap::from([(998_877, 0x1_0000)]));
    }
}
