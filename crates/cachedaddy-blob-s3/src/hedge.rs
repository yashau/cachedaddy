//! Hedged reads (`hedge_after`): a `GetObject` whose answer has not begun within that long is
//! sent once more, on another connection, and the first answer to begin is the one read.
//!
//! A slow first byte from S3 is usually one slow server behind the endpoint (a cold disk, a
//! busy gateway, a connection stuck behind a long request), not a slow store, so a second copy
//! of the same request is answered at the usual pace and caps the tail of hit latency. The cost
//! is a second request for each one past the threshold, which is why it is off by default and
//! should sit above the store's usual time to first byte (its p95 or p99). Only the wait for an
//! answer's head is hedged: once a head arrives the other request is dropped (its connection
//! closed) and the body is read from the one that answered. Nothing is kept or counted per
//! chunk, and with `hedge_after` unset a read costs nothing more.

use std::future::{Future, poll_fn};
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use object_store::client::{HttpError, HttpRequest, HttpResponse};

use crate::conn::copy;

/// Sends `request` with `send`, and a copy of it with `send` too if no answer began within
/// `after`; the first answer wins and the other request is dropped. A failure of one waits for
/// the other; both failing give the first's error. A failure before `after` is returned as it
/// is, for `object_store` to retry.
pub(crate) async fn hedged<F, Fut>(
    request: HttpRequest,
    after: Duration,
    send: F,
) -> Result<HttpResponse, HttpError>
where
    F: Fn(HttpRequest) -> Fut,
    Fut: Future<Output = Result<HttpResponse, HttpError>>,
{
    let again = copy(&request);
    let mut first = pin!(send(request));
    let mut timer = pin!(tokio::time::sleep(after));
    let early = poll_fn(|cx| match first.as_mut().poll(cx) {
        Poll::Ready(answer) => Poll::Ready(Some(answer)),
        Poll::Pending => timer.as_mut().poll(cx).map(|()| None),
    })
    .await;
    if let Some(answer) = early {
        return answer;
    }
    tracing::debug!(
        ?after,
        "no answer from S3 yet: the request is sent once more"
    );
    let mut second = pin!(send(again));
    let mut failed: [Option<HttpError>; 2] = [None, None];
    poll_fn(|cx| {
        for (i, future) in [first.as_mut(), second.as_mut()].into_iter().enumerate() {
            if failed[i].is_some() {
                continue;
            }
            if let Poll::Ready(answer) = future.poll(cx) {
                match answer {
                    Ok(response) => return Poll::Ready(Ok(response)),
                    Err(error) => failed[i] = Some(error),
                }
            }
        }
        match &mut failed {
            [Some(_), Some(_)] => Poll::Ready(Err(failed[0].take().expect("both failed"))),
            _ => Poll::Pending,
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use object_store::client::{HttpError, HttpErrorKind, HttpRequestBody, HttpResponse};

    use super::hedged;

    const AFTER: Duration = Duration::from_millis(100);

    /// What the nth send (from 0) does: wait this long, then answer with its number or fail.
    type Script = [(Duration, bool)];

    async fn run(script: &Script) -> (Result<String, String>, usize) {
        let sent = AtomicUsize::new(0);
        let request = http::Request::get("http://s3.example.org/b/k")
            .body(HttpRequestBody::empty())
            .unwrap();
        let answer = hedged(request, AFTER, |_| {
            let n = sent.fetch_add(1, Ordering::SeqCst);
            let (wait, ok) = script[n];
            async move {
                tokio::time::sleep(wait).await;
                if ok {
                    Ok(HttpResponse::new(format!("answer {n}").into()))
                } else {
                    Err(HttpError::new(
                        HttpErrorKind::Interrupted,
                        std::io::Error::other(format!("failure {n}")),
                    ))
                }
            }
        })
        .await;
        let answer = match answer {
            Ok(response) => Ok(String::from_utf8(
                response.into_body().bytes().await.unwrap().to_vec(),
            )
            .unwrap()),
            Err(error) => Err(std::error::Error::source(&error).unwrap().to_string()),
        };
        (answer, sent.load(Ordering::SeqCst))
    }

    const SOON: Duration = Duration::from_millis(10);
    const LATE: Duration = Duration::from_secs(5);

    #[tokio::test(start_paused = true)]
    async fn an_answer_in_time_is_not_hedged() {
        assert_eq!(run(&[(SOON, true)]).await, (Ok("answer 0".into()), 1));
        assert_eq!(run(&[(SOON, false)]).await, (Err("failure 0".into()), 1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_answer_is_hedged_and_the_first_to_begin_wins() {
        assert_eq!(
            run(&[(LATE, true), (SOON, true)]).await,
            (Ok("answer 1".into()), 2)
        );
        // The first one still answers first.
        assert_eq!(
            run(&[(AFTER + SOON, true), (LATE, true)]).await,
            (Ok("answer 0".into()), 2)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_waits_for_the_other_and_both_give_the_first() {
        assert_eq!(
            run(&[(AFTER + SOON, false), (LATE, true)]).await,
            (Ok("answer 1".into()), 2)
        );
        assert_eq!(
            run(&[(LATE, true), (SOON, false)]).await,
            (Ok("answer 0".into()), 2)
        );
        assert_eq!(
            run(&[(LATE, false), (SOON, false)]).await,
            (Err("failure 0".into()), 2)
        );
    }
}
