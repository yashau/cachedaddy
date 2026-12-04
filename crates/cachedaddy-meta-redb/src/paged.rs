//! Listings read a page at a time, each page in its own read transaction on the blocking pool,
//! so a caller that stops early reads no further and no async thread blocks on the file.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use cachedaddy_api::{Error, Result, Stream};
use redb::Database;
use tokio::task::JoinHandle;

use crate::handle::Handle;

/// Rows per page.
pub(crate) const PAGE: usize = 256;

/// A page's items, and the cursor to continue from, `None` once the listing is complete.
pub(crate) type Page<T, C> = (Vec<T>, Option<C>);

/// Reads the page after the cursor (from the start when `None`).
pub(crate) type ReadPage<T, C> = dyn Fn(&Database, Option<C>) -> Result<Page<T, C>> + Send + Sync;

/// A listing in pages. Pages are separate snapshots: a write between two pages may show in the
/// later one. Eviction tolerates that, since it re-checks everything it drops.
pub(crate) struct Paged<T, C> {
    handle: Arc<Handle>,
    read: Arc<ReadPage<T, C>>,
    cursor: Option<C>,
    buffer: VecDeque<T>,
    pending: Option<JoinHandle<Result<Page<T, C>>>>,
    done: bool,
}

impl<T, C> Paged<T, C> {
    pub(crate) fn new(handle: Arc<Handle>, read: Arc<ReadPage<T, C>>) -> Self {
        Self {
            handle,
            read,
            cursor: None,
            buffer: VecDeque::new(),
            pending: None,
            done: false,
        }
    }
}

impl<T: Send + Unpin + 'static, C: Clone + Send + Unpin + 'static> Stream for Paged<T, C> {
    type Item = Result<T>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<T>>> {
        let this = &mut *self;
        loop {
            if let Some(item) = this.buffer.pop_front() {
                return Poll::Ready(Some(Ok(item)));
            }
            if this.done {
                return Poll::Ready(None);
            }
            if this.pending.is_none() {
                // Each page on the database in service then: one opened again after a failed
                // write serves the rest.
                let db = match this.handle.get() {
                    Ok(db) => db,
                    Err(error) => {
                        this.done = true;
                        return Poll::Ready(Some(Err(error)));
                    }
                };
                let (read, cursor) = (Arc::clone(&this.read), this.cursor.clone());
                this.pending = Some(tokio::task::spawn_blocking(move || read(&db, cursor)));
            }
            let pending = this.pending.as_mut().expect("a page is being read");
            let page = ready!(Pin::new(pending).poll(cx)).map(|page| this.handle.checked(page));
            this.pending = None;
            match page {
                Ok(Ok((items, next))) => {
                    this.buffer = items.into();
                    this.done = next.is_none();
                    this.cursor = next;
                }
                Ok(Err(error)) => {
                    this.done = true;
                    return Poll::Ready(Some(Err(error)));
                }
                Err(error) => {
                    this.done = true;
                    return Poll::Ready(Some(Err(Error::Other(Box::new(error)))));
                }
            }
        }
    }
}
