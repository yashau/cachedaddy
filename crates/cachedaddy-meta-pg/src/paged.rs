//! Listings read a page at a time (keyset pagination), each page its own query, so a policy that
//! stops early reads no further and no transaction stays open between pages.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use cachedaddy_api::{BoxFuture, Result, Stream};

/// Rows a page reads.
pub(crate) const PAGE: usize = 256;

/// [`PAGE`] as a query's `limit`.
pub(crate) const PAGE_LIMIT: i64 = 256;

/// One page and the cursor after it; `None` once the listing is done.
pub(crate) type Page<T, C> = (Vec<T>, Option<C>);

/// Reads the page after a cursor (the first page for `None`).
pub(crate) type ReadPage<T, C> =
    Arc<dyn Fn(Option<C>) -> BoxFuture<'static, Result<Page<T, C>>> + Send + Sync>;

/// A listing as a stream of its rows.
pub(crate) struct Paged<T, C> {
    read: ReadPage<T, C>,
    buffer: VecDeque<T>,
    cursor: Option<C>,
    pending: Option<BoxFuture<'static, Result<Page<T, C>>>>,
    done: bool,
}

impl<T, C> Paged<T, C> {
    pub(crate) fn new(read: ReadPage<T, C>) -> Self {
        Self {
            read,
            buffer: VecDeque::new(),
            cursor: None,
            pending: None,
            done: false,
        }
    }
}

impl<T: Unpin, C: Unpin> Stream for Paged<T, C> {
    type Item = Result<T>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(item) = this.buffer.pop_front() {
                return Poll::Ready(Some(Ok(item)));
            }
            if this.done {
                return Poll::Ready(None);
            }
            let pending = this
                .pending
                .get_or_insert_with(|| (this.read)(this.cursor.take()));
            match pending.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(result) => {
                    this.pending = None;
                    match result {
                        Ok((items, next)) => {
                            this.done = next.is_none();
                            this.cursor = next;
                            this.buffer.extend(items);
                        }
                        Err(error) => {
                            this.done = true;
                            return Poll::Ready(Some(Err(error)));
                        }
                    }
                }
            }
        }
    }
}
