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
//! It waits only while the listener drains, the one time the process may exit next, and after a
//! client's TLS `KeyUpdate` on a connection the kernel encrypts: the client's records under its new
//! keys lie unread, and closing over unread bytes resets the connection, losing what is unsent
//! (the docs, *Kernel TLS*). A connection that closes while serving (a client's
//! `Connection: close`) leaves its last bytes to the kernel as before, with no table to read on
//! every close.

use std::collections::HashMap;
use std::future::Future as _;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep};
use tracing::debug;

use crate::listener::{Phase, Watch};
use cachedaddy_api::clock::Coarse;

/// How often a waiting connection looks at its send queue again.
const POLL: Duration = Duration::from_millis(10);

/// A TCP connection whose shutdown waits until the peer has acknowledged everything sent.
pub(crate) struct Linger {
    stream: TcpStream,
    /// How long the send queue may stay the same size before the wait gives up.
    stall: Duration,
    /// The listener's phase: the wait is only for a drain.
    phase: Watch,
    /// When bytes were last written: a table read before then is too old to say none are left.
    /// By the coarse clock (noted on every write): a table read within the same tick counts as
    /// older, and is read again.
    written: Coarse,
    state: State,
    /// The connection's records, once the kernel encrypts them (the docs, *Kernel TLS*).
    #[cfg(target_os = "linux")]
    kernel: Option<Box<Kernel>>,
}

/// A connection the kernel encrypts: what it sent, and how its end went.
#[cfg(target_os = "linux")]
struct Kernel {
    counts: Arc<cachedaddy_tls::kernel::Counts>,
    /// Bytes sent under the keys, against the limits: from the move, after as many as the
    /// records rustls sent under them could hold.
    sent: u64,
    /// Bytes received so: a client counts what it sends against its own limit.
    received: u64,
    /// Whether its closing by a limit is counted.
    limited: bool,
    /// Whether the client updated its keys: nothing more can be read (the docs, *Kernel TLS*).
    key_updated: bool,
    /// Whether `close_notify` was sent (or could not be).
    notified: bool,
}

/// A [`Linger`] between runtimes: its socket on no runtime's I/O driver.
pub(crate) struct Detached {
    stream: std::net::TcpStream,
    stall: Duration,
    phase: Watch,
    written: Coarse,
    #[cfg(target_os = "linux")]
    kernel: Option<Box<Kernel>>,
}

impl Detached {
    /// The connection again, on the I/O driver of the runtime this is called on.
    pub(crate) fn attach(self) -> io::Result<Linger> {
        Ok(Linger {
            stream: TcpStream::from_std(self.stream)?,
            stall: self.stall,
            phase: self.phase,
            written: self.written,
            state: State::Open,
            #[cfg(target_os = "linux")]
            kernel: self.kernel,
        })
    }
}

enum State {
    Open,
    Waiting {
        socket: Socket,
        /// When the queue was last looked at (first, when the write side was shut down): each
        /// look reads a table newer than that.
        checked: Coarse,
        /// The smallest queue seen, and when it was seen.
        least: u64,
        since: Instant,
        tick: Pin<Box<Sleep>>,
    },
    Closed,
}

impl Linger {
    pub(crate) fn new(stream: TcpStream, stall: Duration, phase: Watch) -> Self {
        Self {
            stream,
            stall,
            phase,
            written: Coarse::now(),
            state: State::Open,
            #[cfg(target_os = "linux")]
            kernel: None,
        }
    }

    /// Takes the connection off this runtime's I/O driver, to go on on another runtime's
    /// ([`Detached::attach`]). Only an open connection moves: a closing one waits on a timer of
    /// the runtime it is on.
    pub(crate) fn detach(self) -> io::Result<Detached> {
        debug_assert!(matches!(self.state, State::Open));
        Ok(Detached {
            stream: self.stream.into_std()?,
            stall: self.stall,
            phase: self.phase,
            written: self.written,
            #[cfg(target_os = "linux")]
            kernel: self.kernel,
        })
    }

    /// Moves `connection`, whose handshake is done and whose output is all written, into the
    /// kernel's TLS on this socket: from now on it reads and writes plaintext, its records the
    /// kernel's (the docs, *Kernel TLS*).
    ///
    /// # Errors
    ///
    /// rustls's or the kernel's: the connection is spent either way.
    #[cfg(target_os = "linux")]
    pub(crate) fn kernel_tls(
        &mut self,
        connection: rustls::ServerConnection,
        counts: Arc<cachedaddy_tls::kernel::Counts>,
    ) -> io::Result<()> {
        let (sent, received) = cachedaddy_tls::kernel::install(&self.stream, connection)?;
        // Records rustls sent or received under these keys count as full ones, as much as
        // they could have carried: never fewer bytes than went (the docs, *Kernel TLS*).
        let full = |records: u64| records.saturating_mul(cachedaddy_tls::kernel::MAX_PLAINTEXT);
        self.kernel = Some(Box::new(Kernel {
            counts,
            sent: full(sent),
            received: full(received),
            limited: false,
            notified: false,
            key_updated: false,
        }));
        Ok(())
    }

    /// As if the kernel encrypted this connection and it had sent `sent` bytes and received
    /// `received`, for the tests of the limits.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn pretend_kernel_tls(
        &mut self,
        counts: Arc<cachedaddy_tls::kernel::Counts>,
        sent: u64,
        received: u64,
    ) {
        self.kernel = Some(Box::new(Kernel {
            counts,
            sent,
            received,
            limited: false,
            // A pretend connection has no keys to send an alert under.
            notified: true,
            key_updated: false,
        }));
    }

    /// Whether the client updated its TLS keys, which the kernel cannot follow: reads end, and
    /// the response under way is the connection's last.
    pub(crate) fn key_updated(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(kernel) = &self.kernel {
            return kernel.key_updated;
        }
        false
    }

    /// Whether this connection's next response should be its last: the client updated its keys,
    /// or it sent or received as much as its keys should carry
    /// ([`cachedaddy_tls::kernel::SOFT_LIMIT`]; counted once, when it first says so).
    pub(crate) fn spent(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(kernel) = &mut self.kernel {
            if kernel.key_updated {
                return true;
            }
            if kernel.sent.max(kernel.received) < cachedaddy_tls::kernel::SOFT_LIMIT {
                return false;
            }
            if !kernel.limited {
                kernel.limited = true;
                kernel.counts.closed(cachedaddy_tls::kernel::Close::Limit);
            }
            return true;
        }
        false
    }

    /// An error once the kernel's keys have carried [`cachedaddy_tls::kernel::HARD_LIMIT`].
    fn writable(&mut self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(kernel) = &mut self.kernel
            && kernel.sent >= cachedaddy_tls::kernel::HARD_LIMIT
        {
            if !kernel.limited {
                kernel.limited = true;
                kernel.counts.closed(cachedaddy_tls::kernel::Close::Limit);
            }
            return Err(io::Error::other(
                "the connection sent as much as its TLS keys may carry",
            ));
        }
        Ok(())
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
        self.writable()?;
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

    fn wrote(&mut self, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        if let Poll::Ready(Ok(n)) = result {
            self.written = Coarse::now();
            #[cfg(target_os = "linux")]
            if let Some(kernel) = &mut self.kernel {
                kernel.sent += n as u64;
            }
            #[cfg(not(target_os = "linux"))]
            let _ = n;
        }
        result
    }

    /// Reads what the kernel decrypted: application data, or the end of the connection.
    #[cfg(target_os = "linux")]
    fn poll_read_kernel(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        use cachedaddy_tls::kernel::{Close, Received, receive};
        if self.key_updated() {
            return Poll::Ready(Ok(()));
        }
        loop {
            ready!(self.stream.poll_read_ready(cx))?;
            let stream = &self.stream;
            let unfilled = buf.initialize_unfilled();
            let received =
                stream.try_io(tokio::io::Interest::READABLE, || receive(stream, unfilled));
            let received = match received {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                received => received?,
            };
            return Poll::Ready(match received {
                Received::Data(n) => {
                    buf.advance(n);
                    if let Some(kernel) = &mut self.kernel {
                        kernel.received += n as u64;
                    }
                    Ok(())
                }
                Received::Closed => Ok(()),
                // The end of what can be read: what follows is under keys the kernel lacks. The
                // response under way still goes out whole; the client reconnects for the next.
                Received::KeyUpdate => {
                    if let Some(kernel) = &mut self.kernel {
                        kernel.key_updated = true;
                        kernel.counts.closed(Close::KeyUpdate);
                    }
                    debug!("the client updated its TLS keys, which kernel TLS cannot follow");
                    Ok(())
                }
                Received::Alert(description) => Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    format!("the client sent the TLS alert {description}"),
                )),
                Received::Unexpected(kind) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("a TLS record of type {kind} after the handshake"),
                )),
            });
        }
    }

    /// Sends `close_notify` once, before the write side is shut down; a failure to is left to
    /// the shutdown that follows.
    #[cfg(target_os = "linux")]
    fn poll_close_notify(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let Some(kernel) = &mut self.kernel else {
            return Poll::Ready(());
        };
        while !kernel.notified {
            if ready!(self.stream.poll_write_ready(cx)).is_err() {
                kernel.notified = true;
                break;
            }
            let stream = &self.stream;
            match stream.try_io(tokio::io::Interest::WRITABLE, || {
                cachedaddy_tls::kernel::send_close_notify(stream)
            }) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Ok(()) | Err(_) => kernel.notified = true,
            }
        }
        Poll::Ready(())
    }
}

impl AsyncRead for Linger {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        #[cfg(target_os = "linux")]
        if self.kernel.is_some() {
            return self.poll_read_kernel(cx, buf);
        }
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Linger {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.writable()?;
        let written = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.wrote(written)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.writable()?;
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
                    // TLS's own end first, for a connection the kernel encrypts.
                    #[cfg(target_os = "linux")]
                    ready!(this.poll_close_notify(cx));
                    let draining = this.phase.now() != Phase::Running;
                    // After a KeyUpdate the client's next records lie unread, and closing over
                    // them resets the connection, losing what is still unsent: wait for it too.
                    let wait = draining || this.key_updated();
                    let socket = wait.then(|| Socket::of(&this.stream)).flatten();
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
                            checked: Coarse::now(),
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
                    *checked = Coarse::now();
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
    fn queued(&self, after: Coarse) -> Queued {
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
fn snapshot(v6: bool, after: Coarse) -> Option<Table> {
    static CACHE: Mutex<[Option<(Coarse, Table)>; 2]> = Mutex::new([None, None]);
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
    let began = Coarse::now();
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
