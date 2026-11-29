//! What crashed puts leave: incomplete multipart uploads (`BlobStore::clean`).
//!
//! A put that is dropped aborts its upload; a process that dies cannot, and S3 keeps the upload
//! and its parts (billed as storage on AWS) until it is completed or aborted. The store lists the
//! uploads under its own key prefix (`ListMultipartUploads`, which `object_store` lacks, so the
//! request is signed here with its signer) and aborts each one started longer ago than
//! `abort_uploads_after`, far longer than any running put takes.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cachedaddy_api::{Error, Result};
use object_store::aws::{AmazonS3, AwsAuthorizer};
use object_store::client::{HttpClient, HttpRequestBody};
use object_store::multipart::MultipartStore as _;
use object_store::path::Path;
use serde::Deserialize;

/// How to list and abort the store's own uploads.
#[derive(Debug)]
pub(crate) struct Uploads {
    pub(crate) client: HttpClient,
    /// The bucket's URL: `https://host/bucket` (path style) or `https://bucket.host`.
    pub(crate) bucket_url: String,
    pub(crate) region: String,
    /// The key prefix of every object: the store's prefix and `sha256/`.
    pub(crate) prefix: String,
    pub(crate) older_than: Duration,
}

/// One page of `ListMultipartUploads`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Page {
    #[serde(default)]
    is_truncated: bool,
    next_key_marker: Option<String>,
    next_upload_id_marker: Option<String>,
    #[serde(default, rename = "Upload")]
    uploads: Vec<Incomplete>,
}

/// One upload of a page.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Incomplete {
    key: String,
    upload_id: String,
    initiated: String,
}

impl Uploads {
    /// Aborts every upload under the prefix started before `older_than` ago; how many.
    pub(crate) async fn clean(&self, s3: &AmazonS3) -> Result<u64> {
        let before = SystemTime::now()
            .checked_sub(self.older_than)
            .unwrap_or(UNIX_EPOCH);
        let mut stale = Vec::new();
        let mut markers: Option<(String, String)> = None;
        loop {
            let page = self.page(s3, markers.as_ref()).await?;
            for upload in page.uploads {
                let initiated = parse_time(&upload.initiated).ok_or_else(|| {
                    Error::Other(
                        format!(
                            "an upload's Initiated is not a time: {:?}",
                            upload.initiated
                        )
                        .into(),
                    )
                })?;
                if initiated < before && upload.key.starts_with(&self.prefix) {
                    stale.push((upload.key, upload.upload_id));
                }
            }
            match (
                page.is_truncated,
                page.next_key_marker,
                page.next_upload_id_marker,
            ) {
                (true, Some(key), Some(id)) => markers = Some((key, id)),
                _ => break,
            }
        }
        let mut aborted = 0;
        for (key, id) in stale {
            let path = Path::parse(&key)
                .map_err(|e| Error::Other(format!("upload key {key:?}: {e}").into()))?;
            match s3.abort_multipart(&path, &id).await {
                Ok(()) | Err(object_store::Error::NotFound { .. }) => aborted += 1,
                Err(error) => return Err(super::backend(error)),
            }
            tracing::info!(%key, upload_id = %id, "aborted an interrupted multipart upload");
        }
        Ok(aborted)
    }

    async fn page(&self, s3: &AmazonS3, markers: Option<&(String, String)>) -> Result<Page> {
        let mut url = format!(
            "{}/?prefix={}&uploads=",
            self.bucket_url,
            encode(&self.prefix)
        );
        if let Some((key, id)) = markers {
            let _ = write!(
                url,
                "&key-marker={}&upload-id-marker={}",
                encode(key),
                encode(id)
            );
        }
        let credential = s3
            .credentials()
            .get_credential()
            .await
            .map_err(super::backend)?;
        let mut request = http::Request::get(url)
            .body(HttpRequestBody::empty())
            .map_err(|e| Error::Other(Box::new(e)))?;
        AwsAuthorizer::new(&credential, "s3", &self.region)
            .try_authorize(&mut request, None)
            .map_err(super::backend)?;
        let response = self
            .client
            .execute(request)
            .await
            .map_err(|e| Error::Unavailable(format!("listing multipart uploads: {e}")))?;
        let status = response.status();
        let body = response
            .into_body()
            .bytes()
            .await
            .map_err(|e| Error::Unavailable(format!("listing multipart uploads: {e}")))?;
        if !status.is_success() {
            return Err(Error::Unavailable(format!(
                "listing multipart uploads answered {status}: {}",
                String::from_utf8_lossy(&body[..body.len().min(512)])
            )));
        }
        quick_xml::de::from_reader(&body[..]).map_err(|e| {
            Error::Other(format!("listing multipart uploads: unreadable answer: {e}").into())
        })
    }
}

/// Percent-encodes all but S3's unreserved characters, as a query value.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// An ISO 8601 time in UTC as S3 writes it (`2026-11-29T16:58:08.123Z`), to the second.
fn parse_time(text: &str) -> Option<SystemTime> {
    let text = text.strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let mut date = date.splitn(3, '-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let time = time.split('.').next()?;
    let mut time = time.splitn(3, ':').map(str::parse::<i64>);
    let (hour, minute, second) = (time.next()?.ok()?, time.next()?.ok()?, time.next()?.ok()?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second;
    Some(UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_times_parse() {
        assert_eq!(parse_time("1970-01-01T00:00:00.000Z"), Some(UNIX_EPOCH));
        assert_eq!(
            parse_time("2026-11-29T16:58:08.123Z"),
            Some(UNIX_EPOCH + Duration::from_secs(1_795_971_488))
        );
        assert_eq!(
            parse_time("2024-02-29T23:59:59Z"),
            Some(UNIX_EPOCH + Duration::from_secs(1_709_251_199))
        );
        for bad in ["2026-11-29 16:58:08Z", "2026-13-01T00:00:00Z", "soon", ""] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn query_values_are_encoded() {
        assert_eq!(encode("cache/sha256/"), "cache%2Fsha256%2F");
        assert_eq!(encode("a b~_.-"), "a%20b~_.-");
    }

    #[test]
    fn a_page_reads() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListMultipartUploadsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Bucket>b</Bucket><KeyMarker></KeyMarker><UploadIdMarker></UploadIdMarker>
  <NextKeyMarker>p/sha256/ab</NextKeyMarker><NextUploadIdMarker>2</NextUploadIdMarker>
  <MaxUploads>1000</MaxUploads><IsTruncated>true</IsTruncated>
  <Upload><Key>p/sha256/aa</Key><UploadId>1</UploadId><Initiated>2026-11-29T16:58:08.000Z</Initiated></Upload>
  <Upload><Key>p/sha256/ab</Key><UploadId>2</UploadId><Initiated>2026-11-29T16:58:09.000Z</Initiated><StorageClass>STANDARD</StorageClass></Upload>
</ListMultipartUploadsResult>"#;
        let page: Page = quick_xml::de::from_str(xml).unwrap();
        assert!(page.is_truncated);
        assert_eq!(page.uploads.len(), 2);
        assert_eq!(page.uploads[1].upload_id, "2");
        assert_eq!(page.next_key_marker.as_deref(), Some("p/sha256/ab"));
        let empty: Page = quick_xml::de::from_str(
            "<ListMultipartUploadsResult><IsTruncated>false</IsTruncated></ListMultipartUploadsResult>",
        )
        .unwrap();
        assert!(empty.uploads.is_empty());
    }
}
