//! A single `PutObject` signed with the digest the core already verified.
//!
//! `SigV4` signs a body by its SHA-256 (`x-amz-content-sha256`), and S3 refuses a body that does
//! not hash to it (`XAmzContentSHA256Mismatch`). A blob's SHA-256 is its content address, known
//! before the put, so the request carries it: nothing here hashes the body, and the store checks
//! the bytes it received against the blob's address for free, over plain HTTP too. `object_store`
//! hashes every payload it signs and takes no digest, so this one request is built and signed
//! here, with its signer, and retried as `object_store` retries its own.

use std::time::{Duration, Instant};

use cachedaddy_api::{Digest, Error, Result};
use object_store::PutPayload;
use object_store::aws::{AmazonS3, AwsAuthorizer};
use object_store::client::{HttpClient, HttpErrorKind, HttpRequestBody};

/// Retries, as `object_store`'s defaults: up to 10 within 3 minutes, from 100 ms doubling to 15 s.
const MAX_RETRIES: u32 = 10;
const RETRY_TIMEOUT: Duration = Duration::from_mins(3);
const FIRST_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(15);

/// How to send a signed `PutObject`.
#[derive(Debug)]
pub(crate) struct Direct {
    pub(crate) client: HttpClient,
    /// The bucket's URL: `https://host/bucket` (path style) or `https://bucket.host`.
    pub(crate) bucket_url: String,
    pub(crate) region: String,
}

impl Direct {
    /// Puts `payload` at `key` (made of `[A-Za-z0-9._/-]` only, so it needs no encoding), signed
    /// as hashing to `digest`.
    pub(crate) async fn put(
        &self,
        s3: &AmazonS3,
        key: &str,
        digest: Digest,
        payload: PutPayload,
    ) -> Result<()> {
        let url = format!("{}/{key}", self.bucket_url);
        let length = payload.content_length();
        let started = Instant::now();
        let mut retries = 0;
        let mut backoff = FIRST_BACKOFF;
        loop {
            let credential = s3
                .credentials()
                .get_credential()
                .await
                .map_err(super::backend)?;
            let mut request = http::Request::put(&url)
                .header(http::header::CONTENT_LENGTH, length)
                .body(HttpRequestBody::from(payload.clone()))
                .map_err(|e| Error::Other(Box::new(e)))?;
            AwsAuthorizer::new(&credential, "s3", &self.region)
                .try_authorize(&mut request, Some(digest.as_bytes()))
                .map_err(super::backend)?;
            let failure = match self.client.execute(request).await {
                Ok(response) if response.status().is_success() => return Ok(()),
                Ok(response) => {
                    let status = response.status();
                    let body = response.into_body().bytes().await.unwrap_or_default();
                    let text = String::from_utf8_lossy(&body[..body.len().min(512)]).into_owned();
                    if text.contains("XAmzContentSHA256Mismatch") || text.contains("BadDigest") {
                        return Err(Error::Invalid(format!(
                            "the store refused the body of {digest:?}: it does not hash to its digest ({status}: {text})"
                        )));
                    }
                    let retry = status.is_server_error()
                        || status == http::StatusCode::TOO_MANY_REQUESTS
                        || status == http::StatusCode::REQUEST_TIMEOUT;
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
