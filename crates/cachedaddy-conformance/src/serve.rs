//! The port and tasks of a fake service that a test runs in process, and its going away.
//!
//! A fake that only aborts its tasks to go away is not gone when that returns: an aborted task
//! stops when the runtime next reaches it, so its listener may still take a connection, and once
//! the listener closes its port is free, and a concurrent test's fake may be handed it and answer
//! in its place. A [`FakePort`] keeps the port for as long as it lives, and
//! [`FakePort::go_away`] returns only once every task has stopped: from then on the port refuses
//! connections, and nothing else can take it.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::net::{TcpListener, TcpSocket};
use tokio::task::JoinHandle;

/// The tasks of a fake: its accept loops and the connections they serve.
#[derive(Debug, Clone, Default)]
pub struct Tasks(Arc<Mutex<Vec<JoinHandle<()>>>>);

impl Tasks {
    /// Spawns `task` as one of them.
    pub fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let handle = tokio::spawn(task);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(handle);
    }

    fn take(&self) -> Vec<JoinHandle<()>> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// A port on 127.0.0.1 held for a fake service, and its tasks.
///
/// The port is bound twice, with `SO_REUSEPORT` and without `SO_REUSEADDR`: once by the
/// listener the fake accepts on, and once by a socket that never listens and lives as long as
/// this does. When the listener closes, that socket keeps the port: connecting is refused, and
/// no other socket can bind it.
#[derive(Debug)]
pub struct FakePort {
    _held: TcpSocket,
    address: SocketAddr,
    tasks: Tasks,
}

impl FakePort {
    /// A fresh port, and the listener on it.
    ///
    /// # Panics
    ///
    /// If it cannot bind.
    #[must_use]
    pub fn bind() -> (Self, TcpListener) {
        let held = TcpSocket::new_v4().unwrap();
        held.set_reuseport(true).unwrap();
        held.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .unwrap();
        let address = held.local_addr().unwrap();
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_reuseport(true).unwrap();
        socket.bind(address).unwrap();
        let listener = socket.listen(1024).unwrap();
        let port = Self {
            _held: held,
            address,
            tasks: Tasks::default(),
        };
        (port, listener)
    }

    /// Its address.
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Its tasks, to spawn the fake's on.
    #[must_use]
    pub fn tasks(&self) -> Tasks {
        self.tasks.clone()
    }

    /// Stops every task and waits until each has: the listener is closed and no connection is
    /// served. The port stays held, refusing connections.
    pub async fn go_away(&self) {
        // An accept loop stopping may have spawned one more connection: take until none is left.
        loop {
            let tasks = self.tasks.take();
            if tasks.is_empty() {
                return;
            }
            for task in &tasks {
                task.abort();
            }
            for task in tasks {
                let _ = task.await;
            }
        }
    }
}

impl Drop for FakePort {
    fn drop(&mut self) {
        for task in self.tasks.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;

    use super::FakePort;

    /// An echo service on a fresh port.
    fn echo() -> FakePort {
        let (port, listener) = FakePort::bind();
        let tasks = port.tasks();
        port.tasks().spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    continue;
                };
                tasks.spawn(async move {
                    let mut buffer = [0; 64];
                    while let Ok(read @ 1..) = stream.read(&mut buffer).await {
                        if stream.write_all(&buffer[..read]).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fake_that_went_away_refuses_and_keeps_its_port() {
        // Nothing connects first: a connection the fake closed would hold the port itself (in
        // TIME_WAIT), hiding whether the fake does.
        let port = echo();
        port.go_away().await;
        let refused = TcpStream::connect(port.address()).await.unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
        // No other server can take the port (another test's fake, answering in its place).
        let taken = std::net::TcpListener::bind(port.address()).unwrap_err();
        assert_eq!(taken.kind(), ErrorKind::AddrInUse);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fake_that_went_away_serves_no_connection() {
        let port = echo();
        let mut stream = TcpStream::connect(port.address()).await.unwrap();
        stream.write_all(b"hello").await.unwrap();
        let mut buffer = [0; 5];
        stream.read_exact(&mut buffer).await.unwrap();
        port.go_away().await;
        let mut rest = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut rest))
            .await
            .expect("the served connection is closed");
        assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");
    }
}
