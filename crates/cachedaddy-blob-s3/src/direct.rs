//! A single `PutObject` signed with the digest the core already verified.
//!
//! `SigV4` signs a body by its SHA-256 (`x-amz-content-sha256`), and S3 refuses a body that does
//! not hash to it (`XAmzContentSHA256Mismatch`). A blob's SHA-256 is its content address, known
//! before the put, so the request carries it: nothing here hashes the body, and the store checks
//! the bytes it received against the blob's address for free, over plain HTTP too. `object_store`
//! hashes every payload it signs and takes no digest, so this one request is built here and
//! signed by the store's signer ([`crate::sign`]) with the digest as its [`PayloadHash`], and
//! retried as `object_store` retries its own.
//!
//! It is conditional, `If-None-Match: *`, so it needs no `HeadObject` before it: S3 creates the
//! object only if the key is free and answers 412 otherwise ([`Put::Exists`]; the caller then
//! checks the size of what is there). S3 answers 409 to a conditional write racing another; that
//! is retried. A service that does not take the condition (501, or `NotImplemented`) turns it
//! off for the rest of the process ([`Put::Unconditional`]), and the caller asks first again.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cachedaddy_api::{Digest, Error, Result};
use object_store::PutPayload;
use object_store::client::{HttpClient, HttpErrorKind, HttpRequestBody};

use crate::sign::PayloadHash;

/// Retries, as `object_store`'s defaults: up to 10 within 3 minutes, from 100 ms doubling to 15 s.
const MAX_RETRIES: u32 = 10;
const RETRY_TIMEOUT: Duration = Duration::from_mins(3);
const FIRST_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(15);

/// How to send a signed `PutObject`.
#[derive(Debug)]
pub(crate) struct Direct {
    /// The store's signing client.
    pub(crate) client: HttpClient,
    /// The bucket's URL: `https://host/bucket` (path style) or `https://bucket.host`.
    pub(crate) bucket_url: String,
    /// Whether puts are sent with `If-None-Match: *`: until the service refuses the condition.
    pub(crate) conditional: AtomicBool,
}

/// What became of a [`Direct::put`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Put {
    /// The object was created.
    Stored,
    /// The key was taken: nothing was written.
    Exists,
    /// The service does not take `If-None-Match`; nothing was written, and puts go without it
    /// from now on.
    Unconditional,
}

impl Direct {
    /// Whether a put is conditional, so needs no `HeadObject` first.
    pub(crate) fn conditional(&self) -> bool {
        self.conditional.load(Ordering::Relaxed)
    }

    /// Puts `payload` at `key` (made of `[A-Za-z0-9._/-]` only, so it needs no encoding), signed
    /// as hashing to `digest`, and only if the key is free while [`Direct::conditional`].
    pub(crate) async fn put(&self, key: &str, digest: Digest, payload: PutPayload) -> Result<Put> {
        let url = format!("{}/{key}", self.bucket_url);
        let length = payload.content_length();
        let started = Instant::now();
        let mut retries = 0;
        let mut backoff = FIRST_BACKOFF;
        loop {
            let conditional = self.conditional();
            let mut request = http::Request::put(&url)
                .header(http::header::CONTENT_LENGTH, length)
                .body(HttpRequestBody::from(payload.clone()))
                .map_err(|e| Error::Other(Box::new(e)))?;
            if conditional {
                request.headers_mut().insert(
                    http::header::IF_NONE_MATCH,
                    http::HeaderValue::from_static("*"),
                );
            }
            request
                .extensions_mut()
                .insert(PayloadHash(*digest.as_bytes()));
            let failure = match self.client.execute(request).await {
                Ok(response) if response.status().is_success() => return Ok(Put::Stored),
                // 412, or 304 as some services answer an unmet `If-None-Match`.
                Ok(response)
                    if conditional
                        && matches!(
                            response.status(),
                            http::StatusCode::PRECONDITION_FAILED | http::StatusCode::NOT_MODIFIED
                        ) =>
                {
                    return Ok(Put::Exists);
                }
                Ok(response) => {
                    let status = response.status();
                    let body = response.into_body().bytes().await.unwrap_or_default();
                    let text = String::from_utf8_lossy(&body[..body.len().min(512)]).into_owned();
                    if text.contains("XAmzContentSHA256Mismatch") || text.contains("BadDigest") {
                        return Err(Error::Invalid(format!(
                            "the store refused the body of {digest:?}: it does not hash to its digest ({status}: {text})"
                        )));
                    }
                    if conditional
                        && (status == http::StatusCode::NOT_IMPLEMENTED
                            || text.contains("<Code>NotImplemented</Code>"))
                    {
                        if self.conditional.swap(false, Ordering::Relaxed) {
                            tracing::warn!(
                                %status,
                                "the S3 service does not take conditional puts (If-None-Match): asking with HeadObject before each put from now on"
                            );
                        }
                        return Ok(Put::Unconditional);
                    }
                    // 409: a conditional write raced another to the same key.
                    let retry = status.is_server_error()
                        || status == http::StatusCode::TOO_MANY_REQUESTS
                        || status == http::StatusCode::REQUEST_TIMEOUT
                        || (conditional && status == http::StatusCode::CONFLICT);
                    (retry, format!("PutObject answered {status}: {text}"))
                }
                Err(error) => {
                    // A PUT of the same bytes is idempotent, so a timeout or a broken connection
                    // is retried as a connection that never opened is.
                    let retry = matches!(
                        error.kind(),
                        HttpErrorKind::Connect
                            | HttpErrorKind::Request
                            | HttpErrorKind::Timeout
                            | HttpErrorKind::Interrupted
                    );
                    (retry, format!("PutObject: {}", super::chain(&error)))
                }
            };
            let (retry, message) = failure;
            if !retry || retries >= MAX_RETRIES || started.elapsed() + backoff > RETRY_TIMEOUT {
                return Err(Error::Unavailable(message));
            }
            retries += 1;
            tracing::info!(
                retry = retries,
                error = %message,
                "retrying a PutObject in {}ms",
                backoff.as_millis()
            );
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }
}
