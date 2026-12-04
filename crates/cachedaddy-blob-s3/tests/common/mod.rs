//! What the S3 tests share: the store they run against, named by the environment, and a key
//! prefix of each test's own, emptied when the test ends.
//!
//! They need a real S3-compatible server, so they run only where `CACHEDADDY_TEST_S3=1` is set
//! (CI, which starts `RustFS`, and the test VMs), and skip with a message elsewhere:
//!
//! | Variable | Meaning |
//! |---|---|
//! | `CACHEDADDY_TEST_S3` | `1` to run them |
//! | `CACHEDADDY_TEST_S3_ENDPOINT` | the server, e.g. `http://127.0.0.1:9000` |
//! | `CACHEDADDY_TEST_S3_BUCKET` | an existing bucket |
//! | `CACHEDADDY_TEST_S3_REGION` | default `us-east-1` |
//! | `CACHEDADDY_TEST_S3_PREFIX` | the key prefix every test's own prefix goes under, default `cachedaddy-test/` |
//! | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | the keys, read by the store's credential chain |

#![allow(dead_code, reason = "each test binary uses part of it")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use cachedaddy_api::ByteSize;
use cachedaddy_blob_s3::{Config, MIN_PART_SIZE};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path;
use object_store::{ClientOptions, ObjectStore, ObjectStoreExt as _};

/// Why the tests are skipped, or `None` if they run here.
pub fn skip() -> Option<String> {
    (std::env::var("CACHEDADDY_TEST_S3").as_deref() != Ok("1")).then(|| {
        "needs an S3-compatible server: set CACHEDADDY_TEST_S3=1, CACHEDADDY_TEST_S3_ENDPOINT, CACHEDADDY_TEST_S3_BUCKET, AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY (CI and the test VMs do; see tests/common/mod.rs)".to_owned()
    })
}

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("CACHEDADDY_TEST_S3=1 needs {name} set too"))
}

fn var_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

/// A prefix of one test's own under the configured one, emptied when dropped.
#[derive(Debug)]
pub struct Scratch {
    /// Ends in `/`.
    pub prefix: String,
    /// A plain client on the same bucket, to look behind the store.
    pub raw: AmazonS3,
}

impl Scratch {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = var_or("CACHEDADDY_TEST_S3_PREFIX", "cachedaddy-test/");
        let base = if base.is_empty() || base.ends_with('/') {
            base
        } else {
            format!("{base}/")
        };
        let prefix = format!(
            "{base}{}-{nanos}-{}/",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        Self { prefix, raw: raw() }
    }

    /// A configuration of the store on this prefix, with the smallest parts S3 allows, so a
    /// test object of a few MiB is a multipart upload and the 64 MiB put of the conformance
    /// suite is bounded well below its allowance.
    pub fn config(&self) -> Config {
        let mut config = Config::new(var("CACHEDADDY_TEST_S3_BUCKET"));
        config.endpoint = Some(var("CACHEDADDY_TEST_S3_ENDPOINT"));
        config.region = Some(var_or("CACHEDADDY_TEST_S3_REGION", "us-east-1"));
        config.prefix.clone_from(&self.prefix);
        config.part_size = ByteSize(MIN_PART_SIZE);
        config.upload_memory = ByteSize(2 * MIN_PART_SIZE);
        config
    }

    /// Every key under the prefix, relative to it, sorted.
    pub async fn keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        let mut listing = self.raw.list(Some(&Path::from(self.prefix.as_str())));
        while let Some(object) = std::future::poll_fn(|cx| listing.as_mut().poll_next(cx)).await {
            let location = object.unwrap().location.to_string();
            keys.push(location.strip_prefix(&self.prefix).unwrap().to_owned());
        }
        keys.sort();
        keys
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let prefix = self.prefix.clone();
        // A runtime of its own on a thread of its own: the test's runtime may be ending.
        let cleaned = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let raw = raw();
                let mut listing = raw.list(Some(&Path::from(prefix.as_str())));
                let mut paths = Vec::new();
                while let Some(object) =
                    std::future::poll_fn(|cx| listing.as_mut().poll_next(cx)).await
                {
                    paths.push(object.unwrap().location);
                }
                for path in paths {
                    raw.delete(&path).await.unwrap();
                }
            });
        })
        .join();
        assert!(
            cleaned.is_ok() || std::thread::panicking(),
            "cannot empty the test prefix {}",
            self.prefix
        );
    }
}

impl Scratch {
    /// How many multipart uploads are in progress under the prefix (`ListMultipartUploads`,
    /// which `object_store` does not offer, signed with its `SigV4` signer).
    pub async fn uploads(&self) -> usize {
        let endpoint = var("CACHEDADDY_TEST_S3_ENDPOINT");
        let bucket = var("CACHEDADDY_TEST_S3_BUCKET");
        let region = var_or("CACHEDADDY_TEST_S3_REGION", "us-east-1");
        let credential = object_store::aws::AwsCredential {
            key_id: var("AWS_ACCESS_KEY_ID"),
            secret_key: var("AWS_SECRET_ACCESS_KEY"),
            token: std::env::var("AWS_SESSION_TOKEN").ok(),
        };
        // The prefix is letters, digits, '-' and '/': only '/' needs encoding in a query.
        let url = format!(
            "{}/{bucket}?prefix={}&uploads=",
            endpoint.trim_end_matches('/'),
            self.prefix.replace('/', "%2F")
        );
        let mut request = http::Request::builder()
            .method("GET")
            .uri(&url)
            .body(object_store::client::HttpRequestBody::empty())
            .unwrap();
        object_store::aws::AwsAuthorizer::new(&credential, "s3", &region)
            .try_authorize(&mut request, None)
            .unwrap();
        let client = object_store::client::HttpClient::new(reqwest::Client::new());
        let response = client.execute(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().bytes().await.unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(status.is_success(), "ListMultipartUploads: {status} {body}");
        body.matches("<Upload>").count()
    }
}

/// A plain `object_store` client on the test bucket.
pub fn raw() -> AmazonS3 {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let endpoint = var("CACHEDADDY_TEST_S3_ENDPOINT");
    AmazonS3Builder::from_env()
        .with_endpoint(&endpoint)
        .with_region(var_or("CACHEDADDY_TEST_S3_REGION", "us-east-1"))
        .with_bucket_name(var("CACHEDADDY_TEST_S3_BUCKET"))
        .with_disable_bulk_delete(true)
        .with_client_options(ClientOptions::new().with_allow_http(endpoint.starts_with("http://")))
        .build()
        .unwrap()
}
