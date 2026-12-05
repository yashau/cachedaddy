//! The one writer: a thread that runs every write transaction, committing the calls that queued
//! up while the previous commit ran together, so they share one fsync.
//!
//! redb allows one write transaction at a time, and each durable commit costs an fsync (about
//! 5 ms on an ordinary disk). One transaction per call would cap the store at a couple of hundred
//! writes a second however many requests miss at once; a group commit pays one fsync for the
//! whole queue. Each call keeps its own result: if any call in a group fails, the group's
//! transaction is abandoned, so none of its calls took effect, and each is run again alone.
//!
//! Before each commit the writer tops up the room kept on the disk (`src/reserve.rs`); when the
//! disk has none, the calls that record something new are refused at once, changing nothing, and
//! the rest commit. A write the file refused all the same fails redb for good; the writer then
//! takes the database out of service and opens the file again before the next call
//! (`src/handle.rs`).

use std::io;
use std::sync::Arc;
use std::thread;

use cachedaddy_api::{Error, Result};
use redb::Database;
use tokio::sync::{mpsc, oneshot};

use crate::handle::{Handle, Recovery, failed};
use crate::reserve::Class;
use crate::tables::{Tables, backend};

/// One call's work in a write transaction. Its result is a flag (whether `forget_orphan`
/// forgot); calls with nothing to say return `false`. `Fn`, not `FnOnce`, so a call can be run
/// again alone after its group failed.
pub(crate) type Op = Box<dyn Fn(&mut Tables<'_>) -> Result<bool> + Send>;

/// The most calls committed together.
const MAX_GROUP: usize = 256;

/// Calls waiting for the writer; past this, callers wait to queue.
const QUEUE: usize = 1024;

struct Job {
    op: Op,
    class: Class,
    reply: oneshot::Sender<Result<bool>>,
}

/// Owns the writer thread; dropping it lets the thread finish what is queued, and waits for it,
/// so the file is closed when the store is.
pub(crate) struct Writer {
    jobs: Option<mpsc::Sender<Job>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Writer {
    pub(crate) fn start(handle: Arc<Handle>) -> io::Result<Self> {
        let (jobs, queue) = mpsc::channel(QUEUE);
        // A call that does nothing: the writer, woken by it, opens the file again if it is out of
        // service. Weak, so that it never keeps the writer running once the store is dropped.
        let weak = jobs.downgrade();
        handle.set_wake(Box::new(move || {
            if let Some(jobs) = weak.upgrade() {
                let (reply, _) = oneshot::channel();
                let op: Op = Box::new(|_| Ok(false));
                // A full queue wakes it anyway.
                let _ = jobs.try_send(Job {
                    op,
                    class: Class::Upkeep,
                    reply,
                });
            }
        }));
        let thread = thread::Builder::new()
            .name("redb-writer".to_owned())
            .spawn(move || run(&handle, queue))?;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
        })
    }

    /// Runs `op`, a commit of `class`, in a write transaction and returns its result once
    /// committed.
    pub(crate) async fn write(&self, class: Class, op: Op) -> Result<bool> {
        let stopped = || Error::Unavailable("the metadata writer has stopped".to_owned());
        let (reply, result) = oneshot::channel();
        let jobs = self.jobs.as_ref().ok_or_else(stopped)?;
        jobs.send(Job { op, class, reply })
            .await
            .map_err(|_| stopped())?;
        result.await.map_err(|_| stopped())?
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            // A panic there has already failed its callers; nothing more to report.
            let _ = thread.join();
        }
    }
}

fn run(handle: &Handle, mut queue: mpsc::Receiver<Job>) {
    let mut recovery = Recovery::default();
    while let Some(first) = queue.blocking_recv() {
        let mut group = vec![first];
        while group.len() < MAX_GROUP {
            match queue.try_recv() {
                Ok(job) => group.push(job),
                Err(_) => break,
            }
        }
        let live = match recovery.database(handle) {
            Ok(live) => live,
            Err(error) => {
                let message = error.to_string();
                for job in group {
                    let _ = job.reply.send(Err(Error::Unavailable(message.clone())));
                }
                continue;
            }
        };
        let adds = group.iter().any(|job| job.class == Class::Adds);
        if !adds {
            // Tops the room up; upkeep runs whatever is left.
            live.reserve.room(Class::Upkeep);
        } else if live.reserve.room(Class::Adds) {
            recovery.room_again(handle);
        } else {
            // No room to record anything new: those calls fail now, changing nothing, and
            // redb never sees them; the upkeep in the group commits.
            let (refused, upkeep): (Vec<Job>, Vec<Job>) =
                group.into_iter().partition(|job| job.class == Class::Adds);
            recovery.refused(handle, u64::try_from(refused.len()).unwrap_or(u64::MAX));
            for job in refused {
                let _ = job.reply.send(Err(handle.no_space()));
            }
            group = upkeep;
            if group.is_empty() {
                continue;
            }
        }
        let db = live.db;
        drop(live.reserve);
        match commit(&db, &group) {
            Ok(results) => {
                for (job, result) in group.into_iter().zip(results) {
                    // A caller that stopped waiting does not need its answer.
                    let _ = job.reply.send(Ok(result));
                }
            }
            // The file refused the write: none of the group took effect, and nothing will
            // until the file is opened again.
            Err(error) if failed(&db) => {
                recovery.failed(handle, db, &error);
                for job in group {
                    let _ = job.reply.send(Err(Error::Unavailable(format!(
                        "the metadata store failed a write: {error}"
                    ))));
                }
            }
            Err(error) if group.len() == 1 => {
                let _ = group.pop().expect("one job").reply.send(Err(error));
            }
            Err(_) => {
                let mut jobs = group.into_iter();
                for job in jobs.by_ref() {
                    let result = commit(&db, std::slice::from_ref(&job)).map(|results| results[0]);
                    let broke = match &result {
                        Err(error) if failed(&db) => {
                            recovery.failed(handle, Arc::clone(&db), error);
                            true
                        }
                        _ => false,
                    };
                    let _ = job.reply.send(result);
                    if broke {
                        break;
                    }
                }
                for job in jobs {
                    let _ = job.reply.send(Err(Error::Unavailable(
                        "the metadata store failed a write".to_owned(),
                    )));
                }
            }
        }
    }
}

/// Runs the jobs, in order, in one transaction, and commits it; nothing is committed if any
/// fails.
fn commit(db: &Database, jobs: &[Job]) -> Result<Vec<bool>> {
    let txn = db.begin_write().map_err(backend)?;
    let results = {
        let mut tables = Tables::open(&txn)?;
        jobs.iter()
            .map(|job| (job.op)(&mut tables))
            .collect::<Result<Vec<bool>>>()?
    };
    txn.commit().map_err(backend)?;
    Ok(results)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use cachedaddy_api::{Error, Result};
    use redb::{Database, ReadableDatabase, ReadableTable};

    use super::{Op, Writer};
    use crate::handle::Handle;
    use crate::reserve::Class;
    use crate::tables::{META, Tables};

    fn set(name: &'static str) -> Op {
        Box::new(move |tables: &mut Tables<'_>| -> Result<bool> {
            tables.set_meta(name, 1)?;
            Ok(true)
        })
    }

    /// Calls queued behind a slow commit form one group; one of them failing leaves the others
    /// committed, and none of the failing call's own writes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failing_call_does_not_take_its_group_down() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.redb");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        let handle = Arc::new(Handle::new(
            crate::on_file(&Database::builder(), file).unwrap(),
            path,
            Box::new(|| unreachable!("the store never fails here")),
        ));
        let writer = Arc::new(Writer::start(Arc::clone(&handle)).unwrap());
        let call = |op: Op| {
            let writer = Arc::clone(&writer);
            tokio::spawn(async move { writer.write(Class::Adds, op).await })
        };

        let slow = call(Box::new(|tables: &mut Tables<'_>| -> Result<bool> {
            std::thread::sleep(Duration::from_millis(100));
            tables.set_meta("slow", 1)?;
            Ok(true)
        }));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let before = call(set("before"));
        let failing = call(Box::new(|tables: &mut Tables<'_>| -> Result<bool> {
            tables.set_meta("failing", 1)?;
            Err(Error::Invalid("this call fails".to_owned()))
        }));
        let after = call(set("after"));

        assert!(slow.await.unwrap().unwrap());
        assert!(before.await.unwrap().unwrap());
        assert!(matches!(failing.await.unwrap(), Err(Error::Invalid(_))));
        assert!(after.await.unwrap().unwrap());

        let txn = handle.get().unwrap().begin_read().unwrap();
        let meta = txn.open_table(META).unwrap();
        let expected = [
            ("slow", true),
            ("before", true),
            ("failing", false),
            ("after", true),
        ];
        for (name, committed) in expected {
            assert_eq!(meta.get(name).unwrap().is_some(), committed, "{name}");
        }
    }
}
