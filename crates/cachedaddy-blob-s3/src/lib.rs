//! The content-addressed blob store on any S3-compatible service: `type = "s3"`.
//!
//! A thin adapter from the [`BlobStore`] trait to the `object_store` crate's S3 client, which
//! does the S3 work: request signing, the credential chain, path-style or virtual-hosted
//! requests, TLS with extra CA certificates, retries with backoff, multipart uploads and their
//! abort, ranged reads (resumed on a failed body, checked against the first answer's `ETag`) and
//! listing pagination. What this crate adds is what the trait's contract needs:
//!
//! - **The key layout.** Objects are at `<prefix>sha256/<2 hex>/<2 hex>/<64 hex>`
//!   ([`Digest::object_key`]).
//! - **Idempotent puts.** A single `PutObject` is conditional (`If-None-Match: *`): S3 creates
//!   the object only if the key is free, and a put that finds it taken checks its size. A
//!   multipart put, or any put on a service that does not take the condition, asks `HeadObject`
//!   first. An object already there with the same size is a no-op.
//! - **Verification, once.** The core hashed the body before the put, so the store hashes
//!   nothing: it counts every body as it is read. A body up to `part_size` goes up in one
//!   `PutObject` signed with the digest itself as its payload hash (`direct`), so S3 checks the
//!   bytes it receives against the blob's address; a larger one goes up as a multipart upload in
//!   parts of `part_size`, completed only once the whole body has the right size, and aborted
//!   otherwise. Over TLS its parts are sent as `UNSIGNED-PAYLOAD` (TLS protects them); over
//!   plain HTTP each part is signed by its hash, so nothing on the way can change it. S3 shows
//!   an object only once its `PutObject` or `CompleteMultipartUpload` succeeds, so no partial
//!   object is ever visible; a put dropped part way (cancelled) aborts its upload from a task of
//!   its own.
//! - **Bounded memory.** The buffers of every put together come out of `upload_memory`, which
//!   [`BlobStore::memory`] reports for the core's memory cap: a single put holds its object, a
//!   multipart put two parts (one filling, one sending), and up to `upload_parts` sending when
//!   the memory has room for them as the put starts.
//! - **The trait's range edges** (empty ranges, a start at or past the end), which S3 answers
//!   with 416, and a ranged body that ends short, which `object_store` passes as complete.

mod config;
mod conn;
mod direct;
mod hedge;
mod sign;
mod uploads;

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use cachedaddy_api::{
    self as api, BlobStore, BoxFuture, BoxStream, ByteRange, ByteStream, Bytes, Digest, Error,
    Result, Stream,
};
use object_store::aws::{AmazonS3, AmazonS3Builder, AmazonS3ConfigKey};
use object_store::client::{HttpClient, HttpConnector as _, ReqwestConnector};
use object_store::path::Path;
use object_store::{
    Certificate, ClientOptions, GetOptions, GetRange, ObjectStore, ObjectStoreExt as _, PutPayload,
    WriteMultipart,
};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

pub use config::{
    Config, DEFAULT_ABORT_UPLOADS_AFTER, DEFAULT_PART_SIZE, DEFAULT_UPLOAD_MEMORY, MAX_PART_SIZE,
    MAX_PARTS, MIN_ABORT_UPLOADS_AFTER, MIN_PART_SIZE, UrlStyle,
};

/// Upload memory is counted in units of this many bytes, so a put's share fits a `u32`.
const MEMORY_UNIT: u64 = 1024;

/// The factory of `type = "s3"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl api::Factory for Factory {
    type Plugin = dyn BlobStore;
    type Config = Config;
    const TYPE: &'static str = "s3";

    fn build(&self, config: Config) -> BoxFuture<'static, Result<Arc<dyn BlobStore>>> {
        Box::pin(async move { Ok(Arc::new(S3BlobStore::open(&config)?) as Arc<_>) })
    }
}

/// A blob store in an S3 bucket.
pub struct S3BlobStore {
    /// Multipart uploads, signed by `object_store`.
    s3: AmazonS3,
    /// Everything else (reads, heads, deletes, listings), sent unsigned through the store's own
    /// signer ([`sign`]), which derives its key once a day.
    reads: AmazonS3,
    /// Where requests go, for messages: the endpoint and bucket.
    location: String,
    /// The key prefix: empty, or ending in `/`.
    prefix: String,
    part_size: u64,
    upload_memory: u64,
    /// The most parts of one multipart put sent at once.
    upload_parts: u32,
    /// Units of [`MEMORY_UNIT`] bytes of `upload_memory` not held by a put.
    memory: Arc<Semaphore>,
    /// Sends single puts signed with their digest.
    direct: direct::Direct,
    /// Lists and aborts what crashed puts left.
    uploads: uploads::Uploads,
}

impl fmt::Debug for S3BlobStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3BlobStore")
            .field("location", &self.location)
            .field("prefix", &self.prefix)
            .field("part_size", &self.part_size)
            .field("upload_memory", &self.upload_memory)
            .finish_non_exhaustive()
    }
}

impl S3BlobStore {
    /// A store on the bucket `config` names. Nothing is sent yet: a wrong endpoint or key shows
    /// in the first request, and in the probe.
    ///
    /// # Errors
    ///
    /// If the CA file cannot be read, or the client cannot be built from the configuration.
    pub fn open(config: &Config) -> Result<Self> {
        // object_store's HTTP client (reqwest, built without a provider) takes the process's
        // default crypto provider, its one TLS hook: `ClientOptions` has none, and a connector of
        // our own would have to rebuild all it sets up. So the store installs it, offering the key
        // exchange `[outbound]` says and counting each handshake as its endpoint's. Nothing else
        // in the binary builds a client on the process default; one installed already stays.
        let host = config
            .endpoint
            .as_deref()
            .and_then(|endpoint| config::endpoint_host(endpoint).ok())
            .map_or_else(
                || "s3.amazonaws.com".to_owned(),
                |(_, host)| host.to_owned(),
            );
        let provider = cachedaddy_tls::observed_provider(cachedaddy_tls::outbound(), "s3", &host);
        let _ = provider.install_default();
        let extra = match &config.ca_file {
            Some(path) => ca_certificates(path)?,
            None => Vec::new(),
        };
        let mut options = client_options(config, &extra)?;
        let mut builder = AmazonS3Builder::from_env()
            .with_bucket_name(&config.bucket)
            .with_virtual_hosted_style_request(config.url_style == UrlStyle::VirtualHosted)
            // One object at a time: plain `DeleteObject`, which every S3-compatible store has,
            // rather than the bulk `DeleteObjects` some lack.
            .with_disable_bulk_delete(true);
        if let Some(region) = &config.region {
            builder = builder.with_region(region);
        }
        if let Some(endpoint) = &config.endpoint {
            let (scheme, host) = config::endpoint_host(endpoint).map_err(Error::Invalid)?;
            // object_store takes a virtual-hosted endpoint with the bucket already in it.
            let endpoint = match config.url_style {
                UrlStyle::Path => format!("{scheme}://{host}"),
                UrlStyle::VirtualHosted => format!("{scheme}://{}.{host}", config.bucket),
            };
            options = options.with_allow_http(scheme == "http");
            builder = builder.with_endpoint(endpoint);
        }
        if let (Some(key), Some(secret)) = (&config.access_key_id, &config.secret_access_key) {
            builder = builder
                .with_access_key_id(key.expose())
                .with_secret_access_key(secret.expose());
            if let Some(token) = &config.session_token {
                builder = builder.with_token(token.expose());
            }
        }
        let client = ReqwestConnector::default()
            .connect(&options)
            .map_err(backend)?;
        let bucket_url = bucket_url(&builder, config);
        let region = builder
            .get_config_value(&AmazonS3ConfigKey::Region)
            .unwrap_or_else(|| "us-east-1".to_owned());
        let keys = Arc::new(sign::Keys::new(&bucket_url, &region));
        let pool = own_connections(config, &bucket_url, keys.host(), &host, extra);
        let hedge = config.hedge_after.map(|after| after.0);
        let signer = HttpClient::new(sign::Signer::new(
            client,
            Arc::clone(&keys),
            pool.clone(),
            hedge,
        ));
        let uploads = uploads::Uploads {
            client: signer.clone(),
            bucket_url: bucket_url.clone(),
            prefix: format!("{}sha256/", config.prefix),
            older_than: config.abort_uploads_after.0,
        };
        // Only a multipart upload's parts carry a body object_store signs (a single put goes
        // through `direct`): over TLS, `UNSIGNED-PAYLOAD`, rather than hash every part a second
        // time; over plain HTTP the signed hash is what keeps the bytes from being changed on the
        // way, so it stays.
        let s3 = builder
            .clone()
            .with_unsigned_payload(unsigned_payload(&bucket_url))
            .with_client_options(options.clone())
            .build()
            .map_err(backend)?;
        keys.set_credentials(Arc::clone(s3.credentials()));
        let reads = builder
            .with_skip_signature(true)
            .with_credentials(Arc::clone(s3.credentials()))
            .with_http_connector(sign::Connector(Arc::clone(&keys), pool, hedge))
            .with_client_options(options)
            .build()
            .map_err(backend)?;
        let direct = direct::Direct {
            client: signer,
            bucket_url,
            conditional: std::sync::atomic::AtomicBool::new(true),
        };
        let units = usize::try_from(config.upload_memory.0 / MEMORY_UNIT)
            .unwrap_or(usize::MAX)
            .min(Semaphore::MAX_PERMITS);
        Ok(Self {
            s3,
            reads,
            location: format!(
                "{} bucket {}",
                config.endpoint.as_deref().unwrap_or("AWS S3"),
                config.bucket
            ),
            prefix: config.prefix.clone(),
            part_size: config.part_size.0,
            upload_memory: config.upload_memory.0,
            upload_parts: config.upload_parts,
            memory: Arc::new(Semaphore::new(units)),
            direct,
            uploads,
        })
    }

    fn key(&self, digest: Digest) -> String {
        format!("{}{}", self.prefix, digest.object_key())
    }

    fn path(&self, digest: Digest) -> Path {
        Path::from(self.key(digest))
    }

    /// Holds `bytes` of the upload memory until the permit drops.
    async fn reserve(&self, bytes: u64) -> Result<OwnedSemaphorePermit> {
        let units = u32::try_from(bytes.div_ceil(MEMORY_UNIT).max(1))
            .map_err(|_| Error::Invalid(format!("{bytes} bytes of upload buffers")))?;
        Ok(Arc::clone(&self.memory)
            .acquire_many_owned(units)
            .await
            .expect("the semaphore is never closed"))
    }

    /// Holds the memory of a multipart put in parts of `part_size`: two, waited for (one filling,
    /// one sending), and one more for each further part sent at once, up to `upload_parts`, as
    /// far as the memory has them free now. Returns how many parts may be sending at once.
    async fn reserve_parts(&self, part_size: u64) -> Result<(OwnedSemaphorePermit, usize)> {
        let mut held = self.reserve(2 * part_size).await?;
        let units = u32::try_from(part_size.div_ceil(MEMORY_UNIT))
            .map_err(|_| Error::Invalid(format!("parts of {part_size} bytes")))?;
        let mut sending = 1;
        while sending < self.upload_parts {
            match Arc::clone(&self.memory).try_acquire_many_owned(units) {
                Ok(more) => {
                    held.merge(more);
                    sending += 1;
                }
                Err(_) => break,
            }
        }
        Ok((held, usize::try_from(sending).expect("at most 16")))
    }

    async fn size_of(&self, path: &Path) -> Result<Option<u64>> {
        match self.reads.head(path).await {
            Ok(meta) => Ok(Some(meta.size)),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(error) => Err(backend(error)),
        }
    }

    async fn put_inner(&self, digest: Digest, size: u64, mut body: ByteStream) -> Result<()> {
        let path = self.path(digest);
        let single = size <= self.part_size;
        // A conditional `PutObject` finds a taken key itself; anything else asks first.
        if !(single && self.direct.conditional())
            && let Some(existing) = self.size_of(&path).await?
        {
            return stored_as(digest, existing, size);
        }
        let mut check = Check::new(digest, size);
        if single {
            let _memory = self.reserve(size).await?;
            let mut chunks = Vec::new();
            while let Some(chunk) = next(&mut body).await {
                chunks.push(check.take(chunk?)?);
            }
            check.finish()?;
            let payload = PutPayload::from_iter(chunks);
            let key = self.key(digest);
            // Twice at most: once more if the key was taken but is free by the time it is asked
            // about (deleted between), or if the service refused the condition.
            for _ in 0..2 {
                match self.direct.put(&key, digest, payload.clone()).await? {
                    direct::Put::Stored => return Ok(()),
                    direct::Put::Exists | direct::Put::Unconditional => {
                        if let Some(existing) = self.size_of(&path).await? {
                            return stored_as(digest, existing, size);
                        }
                    }
                }
            }
            return Err(Error::Unavailable(format!(
                "{digest:?}: the service found its key taken, then had no object there"
            )));
        }

        // Parts of `part_size`, or larger for an object that would need more than S3 allows.
        let part_size = self
            .part_size
            .max(size.div_ceil(MAX_PARTS).next_multiple_of(1 << 20));
        if 2 * part_size > self.upload_memory {
            return Err(Error::Invalid(format!(
                "{digest:?} has {size} bytes, which needs parts of {part_size} bytes, more than half of upload_memory ({} bytes)",
                self.upload_memory
            )));
        }
        let (_memory, sending) = self.reserve_parts(part_size).await?;
        let upload = self.s3.put_multipart(&path).await.map_err(backend)?;
        let mut upload = Upload(Some(WriteMultipart::new_with_chunk_size(
            upload,
            usize::try_from(part_size).expect("a part fits in memory"),
        )));
        let sent = async {
            let writer = upload.0.as_mut().expect("the upload is open");
            // Bytes in the part filling now. Up to `sending` parts send while the next fills: a
            // chunk that completes a part waits until fewer than `sending` are in flight.
            let mut filling = 0;
            while let Some(chunk) = next(&mut body).await {
                let chunk = check.take(chunk?)?;
                let length = u64::try_from(chunk.len()).expect("a chunk's length fits in u64");
                if filling + length >= part_size {
                    writer.wait_for_capacity(sending).await.map_err(backend)?;
                }
                writer.put(chunk);
                filling = (filling + length) % part_size;
            }
            check.finish()
        }
        .await;
        let writer = upload.0.take().expect("the upload is open");
        match sent {
            Ok(()) => writer.finish().await.map(|_| ()).map_err(backend),
            Err(error) => {
                abort(writer).await;
                Err(error)
            }
        }
    }

    async fn get_inner(&self, digest: Digest, range: ByteRange) -> Result<ByteStream> {
        let path = self.path(digest);
        let wanted = match (range.start, range.end) {
            (0, None) => None,
            (start, Some(end)) if end <= start => {
                // Empty, or invalid: S3 has no empty range, so the size decides.
                let size = self.size_of(&path).await?.ok_or(Error::NotFound)?;
                return if end < start || start > size {
                    Err(invalid_range(digest, range, size))
                } else {
                    Ok(empty())
                };
            }
            (start, None) => Some(GetRange::Offset(start)),
            (start, Some(end)) => Some(GetRange::Bounded(start..end)),
        };
        let options = GetOptions {
            range: wanted.clone(),
            ..GetOptions::default()
        };
        match self.reads.get_opts(&path, options).await {
            Ok(result) => {
                let left = result.range.end - result.range.start;
                Ok(ByteStream::new(Body {
                    stream: result.into_stream(),
                    left,
                }))
            }
            Err(object_store::Error::NotFound { .. }) => Err(Error::NotFound),
            // S3 refuses a range that starts at or past the end (416), the empty object's
            // included: the size tells an empty range from an invalid one.
            Err(error) if wanted.is_some() => match self.size_of(&path).await? {
                None => Err(Error::NotFound),
                Some(size) if range.start == size => Ok(empty()),
                Some(size) if range.start > size => Err(invalid_range(digest, range, size)),
                Some(_) => Err(backend(error)),
            },
            Err(error) => Err(backend(error)),
        }
    }

    async fn delete_inner(&self, digest: Digest) -> Result<()> {
        match self.reads.delete(&self.path(digest)).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(error) => Err(backend(error)),
        }
    }

    /// One `ListObjectsV2` page at the prefix: it needs the bucket there and the credentials
    /// accepted (a `HeadObject` would answer 404 for a missing bucket as for a missing key).
    async fn probe_inner(&self) -> Result<()> {
        let prefix = (!self.prefix.is_empty()).then(|| Path::from(self.prefix.as_str()));
        self.reads
            .list_with_delimiter(prefix.as_ref())
            .await
            .map(|_| ())
            .map_err(|error| Error::Unavailable(format!("{}: {}", self.location, chain(&error))))
    }
}

impl BlobStore for S3BlobStore {
    fn put(&self, digest: Digest, size: u64, body: ByteStream) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.put_inner(digest, size, body))
    }

    fn get(&self, digest: Digest, range: ByteRange) -> BoxFuture<'_, Result<ByteStream>> {
        Box::pin(self.get_inner(digest, range))
    }

    fn head(&self, digest: Digest) -> BoxFuture<'_, Result<Option<u64>>> {
        Box::pin(async move { self.size_of(&self.path(digest)).await })
    }

    fn delete(&self, digest: Digest) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.delete_inner(digest))
    }

    fn list(&self, prefix: String) -> BoxStream<'_, Result<Digest>> {
        let (sender, receiver) = mpsc::channel(256);
        let s3 = self.reads.clone();
        let root = self.prefix.clone();
        tokio::spawn(async move {
            if let Err(error) = walk(&s3, &root, &prefix, &sender).await {
                // The receiver may be gone; then nobody is listening.
                let _ = sender.send(Err(error)).await;
            }
        });
        Box::pin(Listing(receiver))
    }

    fn probe(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.probe_inner())
    }

    fn memory(&self) -> u64 {
        self.upload_memory
    }

    fn clean(&self) -> BoxFuture<'_, Result<u64>> {
        Box::pin(self.uploads.clean(&self.s3))
    }
}

/// `object_store`'s client: its timeouts, HTTP/1.1, and trusting `extra` besides the system's
/// roots.
fn client_options(config: &Config, extra: &[CertificateDer<'static>]) -> Result<ClientOptions> {
    let mut options = ClientOptions::new()
        .with_connect_timeout(config.connect_timeout.0)
        // No bound on a whole request: object_store's (30 s by default) cut every body that took
        // longer, a large object's warm read among them, and resumed it with a ranged
        // `GetObject` on a new connection. A stall is caught instead: no byte for this long, from
        // a request's start until its answer begins (a put's upload included), then between
        // reads of its body.
        .with_timeout_disabled()
        .with_read_timeout(config.read_timeout.0)
        // Closed before the store closes it, as the fetcher's upstream pool is.
        .with_pool_idle_timeout(Duration::from_secs(15))
        .with_http1_only();
    for der in extra {
        let certificate = Certificate::from_der(der).map_err(backend)?;
        options = options.with_root_certificate(certificate);
    }
    Ok(options)
}

/// The CA certificates of the PEM file at `path`.
fn ca_certificates(path: &std::path::Path) -> Result<Vec<CertificateDer<'static>>> {
    let unreadable =
        |error: &dyn fmt::Display| Error::Invalid(format!("ca_file {}: {error}", path.display()));
    let pem = std::fs::read(path).map_err(|e| unreadable(&e))?;
    let certificates = CertificateDer::pem_slice_iter(&pem)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| unreadable(&e))?;
    if certificates.is_empty() {
        return Err(unreadable(&"no PEM certificate in it"));
    }
    Ok(certificates)
}

/// The store's own connections to the bucket's host ([`conn`]), with TLS for an `https`
/// endpoint as `object_store`'s client has it (the provider counting handshakes as `endpoint`'s,
/// the system's roots and `extra`); none if a proxy is set, or the TLS configuration cannot be
/// made (then `object_store`'s client carries every request).
fn own_connections(
    config: &Config,
    bucket_url: &str,
    host: &str,
    endpoint: &str,
    extra: Vec<CertificateDer<'static>>,
) -> Option<Arc<conn::Pool>> {
    let tls = if bucket_url.starts_with("https://") {
        match cachedaddy_tls::system_roots_config(cachedaddy_tls::outbound(), "s3", endpoint, extra)
        {
            Ok(tls) => Some(Arc::new(tls)),
            Err(error) => {
                tracing::warn!(%error, "the S3 store's own connections have no TLS configuration: reqwest carries its requests");
                return None;
            }
        }
    } else {
        None
    };
    conn::Pool::new(host, tls, config.connect_timeout.0, config.read_timeout.0).map(Arc::new)
}

/// The bucket's URL, as `object_store` builds it from the same settings: the endpoint (the
/// configuration's, else the environment's) and the bucket in the path, or the endpoint alone for
/// virtual-hosted requests (it already names the bucket); AWS's endpoint for the region if none.
fn bucket_url(builder: &AmazonS3Builder, config: &Config) -> String {
    let virtual_hosted = config.url_style == UrlStyle::VirtualHosted;
    if let Some(endpoint) = builder.get_config_value(&AmazonS3ConfigKey::Endpoint) {
        let endpoint = endpoint.trim_end_matches('/');
        return if virtual_hosted {
            endpoint.to_owned()
        } else {
            format!("{endpoint}/{}", config.bucket)
        };
    }
    let region = builder
        .get_config_value(&AmazonS3ConfigKey::Region)
        .unwrap_or_else(|| "us-east-1".to_owned());
    if virtual_hosted {
        format!("https://{}.s3.{region}.amazonaws.com", config.bucket)
    } else {
        format!("https://s3.{region}.amazonaws.com/{}", config.bucket)
    }
}

/// Counts a body as it is read, refusing it as soon as it is longer than its size. It does not
/// hash it: the core verified the digest before the put (`BlobStore::put`).
struct Check {
    digest: Digest,
    size: u64,
    received: u64,
}

impl Check {
    fn new(digest: Digest, size: u64) -> Self {
        Self {
            digest,
            size,
            received: 0,
        }
    }

    fn take(&mut self, chunk: Bytes) -> Result<Bytes> {
        self.received += u64::try_from(chunk.len()).expect("a chunk's length fits in u64");
        if self.received > self.size {
            return Err(Error::Invalid(format!(
                "the body of {:?} is longer than its size, {} bytes",
                self.digest, self.size
            )));
        }
        Ok(chunk)
    }

    fn finish(&mut self) -> Result<()> {
        if self.received < self.size {
            return Err(Error::Invalid(format!(
                "the body of {:?} ended after {} of {} bytes",
                self.digest, self.received, self.size
            )));
        }
        Ok(())
    }
}

/// A multipart upload in progress. If the put is dropped before it completes or aborts the
/// upload (it was cancelled), a task of its own aborts it.
struct Upload(Option<WriteMultipart>);

impl Drop for Upload {
    fn drop(&mut self) {
        let Some(writer) = self.0.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(abort(writer));
        } else {
            tracing::warn!(
                "a cancelled multipart upload cannot be aborted outside a runtime; a bucket lifecycle rule for incomplete uploads removes its parts"
            );
        }
    }
}

/// Stops the parts in flight, then aborts the upload (both `WriteMultipart::abort`).
async fn abort(writer: WriteMultipart) {
    if let Err(error) = writer.abort().await {
        tracing::warn!(
            error = %chain(&error),
            "cannot abort a multipart upload; its parts stay until a bucket lifecycle rule for incomplete uploads removes them"
        );
    }
}

/// Whether requests to the bucket at `url` go over TLS, which protects a body sent unsigned.
fn unsigned_payload(url: &str) -> bool {
    url.starts_with("https://")
}

/// Lists the store's objects whose digest starts with `hex`, under the narrowest whole key
/// segments the hex allows (`object_store` lists by segment, and pages itself). Keys that are not
/// an object's are skipped.
async fn walk(
    s3: &AmazonS3,
    root: &str,
    hex: &str,
    sender: &mpsc::Sender<Result<Digest>>,
) -> Result<()> {
    if hex.len() > 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(Error::Invalid(format!(
            "a listing prefix is up to 64 lowercase hex digits, not {hex:?}"
        )));
    }
    let mut segments = format!("{root}sha256");
    for pair in [hex.get(..2), hex.get(2..4)].into_iter().flatten() {
        segments.push('/');
        segments.push_str(pair);
    }
    let mut listing = s3.list(Some(&Path::from(segments)));
    while let Some(object) = next_item(&mut listing).await {
        let object = object.map_err(backend)?;
        let Some(name) = object.location.as_ref().strip_prefix(root) else {
            continue;
        };
        let Some(digest) = name
            .rsplit('/')
            .next()
            .and_then(|hex| hex.parse::<Digest>().ok())
        else {
            continue;
        };
        if digest.object_key() == name
            && digest.to_string().starts_with(hex)
            && sender.send(Ok(digest)).await.is_err()
        {
            // The listing was dropped.
            return Ok(());
        }
    }
    Ok(())
}

struct Listing(mpsc::Receiver<Result<Digest>>);

impl Stream for Listing {
    type Item = Result<Digest>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

type ObjectStream<T> = Pin<Box<dyn Stream<Item = object_store::Result<T>> + Send>>;

/// A `GetObject` body as a [`ByteStream`]. A body that ends before the range it answered is an
/// error, not a short object.
struct Body {
    stream: ObjectStream<Bytes>,
    left: u64,
}

impl Stream for Body {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let item = std::task::ready!(self.stream.as_mut().poll_next(cx));
        Poll::Ready(match item {
            Some(Ok(chunk)) => {
                let length = u64::try_from(chunk.len()).expect("a chunk's length fits in u64");
                self.left = self.left.saturating_sub(length);
                Some(Ok(chunk))
            }
            Some(Err(error)) => Some(Err(io::Error::other(chain(&error)))),
            None if self.left > 0 => {
                let left = std::mem::take(&mut self.left);
                Some(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("the object's body ended {left} bytes short"),
                )))
            }
            None => None,
        })
    }
}

fn empty() -> ByteStream {
    ByteStream::new(Empty)
}

struct Empty;

impl Stream for Empty {
    type Item = io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(None)
    }
}

fn invalid_range(digest: Digest, range: ByteRange, size: u64) -> Error {
    Error::Invalid(format!(
        "range {range:?} of {digest:?}, which has {size} bytes"
    ))
}

/// An error and its causes, on one line.
/// A put of `size` bytes that found `digest` stored with `existing`: a no-op if they agree.
fn stored_as(digest: Digest, existing: u64, size: u64) -> Result<()> {
    if existing == size {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "{digest:?} is stored with {existing} bytes, not {size}"
        )))
    }
}

fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let message = cause.to_string();
        if !text.contains(&message) {
            text.push_str(": ");
            text.push_str(&message);
        }
        source = cause.source();
    }
    text
}

fn backend(error: object_store::Error) -> Error {
    match error {
        object_store::Error::NotFound { .. } => Error::NotFound,
        error => Error::Unavailable(chain(&error)),
    }
}

async fn next(body: &mut ByteStream) -> Option<io::Result<Bytes>> {
    std::future::poll_fn(|cx| Pin::new(&mut *body).poll_next(cx)).await
}

async fn next_item<T>(stream: &mut ObjectStream<T>) -> Option<object_store::Result<T>> {
    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::{BlobStore as _, ByteSize, ByteStream, Bytes, Error, Stream};

    use super::{Body, Config, S3BlobStore, next};

    fn with_ca(path: &std::path::Path) -> Config {
        let mut config = Config::new("cache");
        config.endpoint = Some("https://s3.example.test".to_owned());
        config.ca_file = Some(path.to_owned());
        config
    }

    #[test]
    fn a_ca_file_must_hold_certificates() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.pem");
        let error = S3BlobStore::open(&with_ca(&missing)).unwrap_err();
        assert!(
            matches!(&error, Error::Invalid(message) if message.contains("missing.pem")),
            "{error:?}"
        );
        let empty = dir.path().join("empty.pem");
        std::fs::write(&empty, "not a certificate\n").unwrap();
        let error = S3BlobStore::open(&with_ca(&empty)).unwrap_err();
        assert!(
            matches!(&error, Error::Invalid(message) if message.contains("no PEM certificate")),
            "{error:?}"
        );
        let ca = rcgen::generate_simple_self_signed(vec!["s3.example.test".to_owned()]).unwrap();
        let good = dir.path().join("ca.pem");
        std::fs::write(&good, ca.cert.pem()).unwrap();
        let store = S3BlobStore::open(&with_ca(&good)).unwrap();
        assert_eq!(store.memory(), 64 << 20);
    }

    #[test]
    fn parts_go_unsigned_over_tls_only() {
        assert!(super::unsigned_payload("https://s3.example.org/cache"));
        assert!(super::unsigned_payload(
            "https://cache.s3.us-east-1.amazonaws.com"
        ));
        assert!(!super::unsigned_payload("http://127.0.0.1:9000/cache"));
    }

    #[tokio::test]
    async fn puts_wait_for_their_share_of_the_upload_memory() {
        let store = S3BlobStore::open(&Config::new("cache")).unwrap();
        let first = store.reserve(48 << 20).await.unwrap();
        let second = store.reserve(16 << 20).await.unwrap();
        let waiting =
            tokio::time::timeout(std::time::Duration::from_millis(100), store.reserve(1)).await;
        assert!(
            waiting.is_err(),
            "a reservation past upload_memory went through"
        );
        drop(second);
        let _third =
            tokio::time::timeout(std::time::Duration::from_secs(5), store.reserve(16 << 20))
                .await
                .expect("released memory is reserved again")
                .unwrap();
        drop(first);
    }

    /// A multipart put waits for two parts of memory and takes more, up to `upload_parts` sending,
    /// only while they are free: with the defaults (64 MiB, parts of 16 MiB) a lone put sends
    /// three at once, a put beside another holding half the memory one.
    #[tokio::test]
    async fn multipart_puts_send_more_parts_while_the_memory_has_room() {
        let part = 16 << 20;
        let store = S3BlobStore::open(&Config::new("cache")).unwrap();
        let (alone, sending) = store.reserve_parts(part).await.unwrap();
        assert_eq!(
            sending, 3,
            "four parts of memory: three sending, one filling"
        );
        drop(alone);

        let other = store.reserve(32 << 20).await.unwrap();
        let (beside, sending) = store.reserve_parts(part).await.unwrap();
        assert_eq!(sending, 1, "only two parts were free");
        let waiting = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            store.reserve_parts(part),
        )
        .await;
        assert!(waiting.is_err(), "a put went past upload_memory");
        drop((other, beside));

        let mut config = Config::new("cache");
        config.upload_memory = ByteSize(256 << 20);
        config.upload_parts = 6;
        let store = S3BlobStore::open(&config).unwrap();
        let (_held, sending) = store.reserve_parts(part).await.unwrap();
        assert_eq!(sending, 6, "upload_parts bounds a put with memory to spare");
    }

    #[tokio::test]
    async fn a_body_that_ends_before_its_range_is_an_error() {
        let chunks: Vec<object_store::Result<Bytes>> = vec![Ok(Bytes::from_static(b"12345"))];
        let mut body = ByteStream::new(Body {
            stream: Box::pin(Chunks(chunks.into_iter())),
            left: 8,
        });
        assert_eq!(&next(&mut body).await.unwrap().unwrap()[..], b"12345");
        let error = next(&mut body).await.unwrap().unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof, "{error}");
        assert!(error.to_string().contains("3 bytes short"), "{error}");
        assert!(next(&mut body).await.is_none());

        let mut whole = ByteStream::new(Body {
            stream: Box::pin(Chunks(vec![Ok(Bytes::from_static(b"12345"))].into_iter())),
            left: 5,
        });
        assert!(next(&mut whole).await.unwrap().is_ok());
        assert!(next(&mut whole).await.is_none());
    }

    struct Chunks(std::vec::IntoIter<object_store::Result<Bytes>>);

    impl Stream for Chunks {
        type Item = object_store::Result<Bytes>;

        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Ready(self.0.next())
        }
    }
}
