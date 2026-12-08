//! Connection workers: one thread per CPU the process may use, each running a single-threaded
//! runtime with its own I/O driver. A connection is accepted on the shared runtime and moves to
//! a worker once the core's own HTTP/1 path serves it without rustls (`plain`); it stays on the
//! worker it was given until hyper takes it over, so its sends always start on that worker's thread, rather
//! than on whichever thread of a shared runtime last polled the I/O driver, which with cheap
//! sends (kernel TLS) gathers every connection's sends on one CPU and so on one transmit queue
//! (the docs, *Connection workers*). Each connection goes to the worker with the fewest open
//! connections.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

#[cfg(test)]
use tokio::net::TcpStream;

use super::IdleIo;
use crate::linger::{Detached, Linger};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tracing::subscriber::NoSubscriber;
use tracing::{Dispatch, warn};

struct Worker {
    handle: Handle,
    /// Its open connections.
    load: Arc<AtomicUsize>,
}

/// The connection workers of a server.
pub(crate) struct Workers {
    each: Vec<Worker>,
    /// The runtime the workers were started on, shared by every CPU.
    shared: Handle,
    /// Where the next search for the least loaded worker starts, so ties take turns.
    next: AtomicUsize,
    /// Each worker's thread and what tells it to stop, until [`Workers::stop`].
    threads: Mutex<Vec<(oneshot::Sender<()>, JoinHandle<()>)>>,
}

impl std::fmt::Debug for Workers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workers")
            .field("workers", &self.each.len())
            .finish_non_exhaustive()
    }
}

impl Workers {
    /// Starts one worker per CPU the process may use (`available_parallelism`: its CPU
    /// affinity and its cgroup's CPU quota).
    pub(crate) fn start() -> std::io::Result<Arc<Self>> {
        Self::start_n(std::thread::available_parallelism().map_or(1, usize::from))
    }

    /// Starts `n` workers.
    pub(crate) fn start_n(n: usize) -> std::io::Result<Arc<Self>> {
        let mut workers = Vec::with_capacity(n);
        let mut threads = Vec::with_capacity(n);
        // The subscriber where the workers start (the process's, or a test's own) is theirs.
        let dispatch = tracing::dispatcher::get_default(Dispatch::clone);
        let dispatch = (!dispatch.is::<NoSubscriber>()).then_some(dispatch);
        for i in 0..n.max(1) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let handle = runtime.handle().clone();
            let (stop, stopped) = oneshot::channel::<()>();
            let dispatch = dispatch.clone();
            let thread = std::thread::Builder::new()
                .name(format!("conn-{i}"))
                .spawn(move || {
                    let _dispatch = dispatch.as_ref().map(tracing::dispatcher::set_default);
                    // Until told to stop, or the workers are dropped; dropping the runtime then
                    // drops the tasks still on it.
                    let _ = runtime.block_on(stopped);
                })?;
            workers.push(Worker {
                handle,
                load: Arc::default(),
            });
            threads.push((stop, thread));
        }
        Ok(Arc::new(Self {
            shared: Handle::current(),
            each: workers,
            next: AtomicUsize::new(0),
            threads: Mutex::new(threads),
        }))
    }

    /// How many workers there are.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.each.len()
    }

    /// Runs `run` on the connection's stream on the least loaded worker.
    #[cfg(test)]
    pub(super) fn spawn<F>(
        &self,
        stream: TcpStream,
        run: impl FnOnce(TcpStream) -> F + Send + 'static,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        // Registered with this runtime's driver; the worker registers it with its own.
        let stream = match stream.into_std() {
            Ok(stream) => stream,
            Err(error) => {
                warn!(%error, "cannot hand a connection to a worker");
                return;
            }
        };
        self.spawn_task(move || async move {
            match TcpStream::from_std(stream) {
                Ok(stream) => run(stream).await,
                Err(error) => warn!(%error, "cannot register a connection with its worker"),
            }
        });
    }

    /// Moves the connection to the least loaded worker, where `serve` goes on with it.
    pub(super) fn to_worker<F>(
        &self,
        stream: IdleIo<Linger>,
        serve: impl FnOnce(IdleIo<Linger>) -> F + Send + 'static,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        if let Some((detached, timeout)) = detach(stream) {
            self.spawn_task(move || attached(detached, timeout, serve));
        }
    }

    /// Moves the connection from its worker to the shared runtime, where `serve` goes on with
    /// it.
    pub(super) fn to_shared<F>(
        &self,
        stream: IdleIo<Linger>,
        serve: impl FnOnce(IdleIo<Linger>) -> F + Send + 'static,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        if let Some((detached, timeout)) = detach(stream) {
            drop(self.shared.spawn(attached(detached, timeout, serve)));
        }
    }

    /// Runs the future `task` makes, on the least loaded worker, counted as one connection.
    fn spawn_task<F>(&self, task: impl FnOnce() -> F + Send + 'static)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let worker = &self.each[self.least_loaded()];
        let load = Load::new(&worker.load);
        worker.handle.spawn(async move {
            let _load = load;
            task().await;
        });
    }

    /// The worker with the fewest open connections, searching from a point that moves on each
    /// time.
    fn least_loaded(&self) -> usize {
        let n = self.each.len();
        let start = self.next.fetch_add(1, Ordering::Relaxed) % n;
        let mut best = start;
        let mut least = usize::MAX;
        for k in 0..n {
            let i = (start + k) % n;
            let load = self.each[i].load.load(Ordering::Relaxed);
            if load < least {
                least = load;
                best = i;
            }
        }
        best
    }

    /// Each worker's open connections.
    #[cfg(test)]
    pub(crate) fn loads(&self) -> Vec<usize> {
        self.each
            .iter()
            .map(|worker| worker.load.load(Ordering::Relaxed))
            .collect()
    }

    /// Stops every worker and waits for its thread: what still runs on them (work no
    /// connection waits for any more) is dropped. Blocks; once stopped, again does nothing.
    pub(crate) fn stop(&self) {
        let threads = std::mem::take(
            &mut *self
                .threads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let mut joining = Vec::with_capacity(threads.len());
        for (stop, thread) in threads {
            let _ = stop.send(());
            joining.push(thread);
        }
        for thread in joining {
            let _ = thread.join();
        }
    }
}

/// Takes the connection off this runtime's I/O driver, with its idle timeout.
fn detach(stream: IdleIo<Linger>) -> Option<(Detached, std::time::Duration)> {
    let timeout = stream.timeout;
    match stream.inner.detach() {
        Ok(detached) => Some((detached, timeout)),
        Err(error) => {
            warn!(%error, "cannot move a connection between runtimes");
            None
        }
    }
}

/// Serves the connection with `serve` on the runtime this runs on.
async fn attached<F>(
    detached: Detached,
    timeout: std::time::Duration,
    serve: impl FnOnce(IdleIo<Linger>) -> F,
) where
    F: Future<Output = ()>,
{
    match detached.attach() {
        Ok(linger) => serve(IdleIo::new(linger, timeout)).await,
        Err(error) => warn!(%error, "cannot register a moved connection"),
    }
}

/// Counts one open connection on a worker while it lives.
struct Load(Arc<AtomicUsize>);

impl Load {
    fn new(load: &Arc<AtomicUsize>) -> Self {
        load.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(load))
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests;
