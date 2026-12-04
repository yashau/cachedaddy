//! `SigV4` for every request the store sends with its own signer: the signing key derived once
//! a day, not once a request.
//!
//! `object_store` signs each request from scratch: it derives the signing key (four HMACs of the
//! date, region, service and `aws4_request` under the secret key), formats the date and scope
//! with `chrono`, parses the URL again and builds the canonical request in several strings. On a
//! small warm hit that was an eighth of the process's CPU. The key depends only on the secret,
//! the day, the region and the service, so it is derived once a day (and again when the
//! credentials change); a request costs the canonical request's hash and one HMAC.
//!
//! The store's clients for reads, single puts and the upload listing send their requests
//! unsigned (`object_store`'s `skip_signature`) through [`Signer`], which signs those for the
//! bucket's host as `object_store` would: every header but `authorization`, `content-length` and
//! `user-agent` signed, `host` among them, the path as sent, the query canonicalized. Any other
//! request through the same connector (a credential provider's) goes out untouched. A body's
//! hash is the [`PayloadHash`] the request carries (a blob's digest), the empty body's, the hash
//! of a small body held in memory, or `UNSIGNED-PAYLOAD` over TLS; a streamed body over plain
//! HTTP is refused, since only a signed hash protects it there (multipart parts go through
//! `object_store`'s own signing).

use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::{digest, hmac};

use crate::conn::Pool;
use http::HeaderValue;
use http::header::{AUTHORIZATION, HOST};
use object_store::ClientOptions;
use object_store::aws::{AwsCredential, AwsCredentialProvider};
use object_store::client::{
    HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpService,
    ReqwestConnector,
};

/// The SHA-256 of a request's body, known before it is sent: a request extension.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PayloadHash(pub(crate) [u8; 32]);

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

/// What signing needs, shared by every client of one store.
#[derive(Debug)]
pub(crate) struct Keys {
    /// The bucket's host as the request's `Host` header has it: `host[:port]`, the scheme's
    /// default port left out.
    host: String,
    https: bool,
    region: String,
    /// Set once the store's credential provider is built.
    credentials: OnceLock<AwsCredentialProvider>,
    derived: RwLock<Option<Derived>>,
    /// How many signing keys were derived: one a day per credential.
    derivations: AtomicU64,
}

/// A signing key and what it was derived from.
struct Derived {
    day: u64,
    credential: Arc<AwsCredential>,
    key: hmac::Key,
}

impl std::fmt::Debug for Derived {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Derived")
            .field("day", &self.day)
            .finish_non_exhaustive()
    }
}

impl Keys {
    /// Keys for the bucket at `bucket_url` (`https://host[:port][/bucket]`), signing for
    /// `region`.
    pub(crate) fn new(bucket_url: &str, region: &str) -> Self {
        let (scheme, rest) = bucket_url
            .split_once("://")
            .unwrap_or(("https", bucket_url));
        let authority = rest.split('/').next().unwrap_or(rest);
        let https = scheme == "https";
        let default = if https { ":443" } else { ":80" };
        let host = authority.strip_suffix(default).unwrap_or(authority);
        Self {
            host: host.to_owned(),
            https,
            region: region.to_owned(),
            credentials: OnceLock::new(),
            derived: RwLock::new(None),
            derivations: AtomicU64::new(0),
        }
    }

    /// The bucket's host as requests name it: `host[:port]`, the default port left out.
    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    /// The provider whose credentials sign requests.
    pub(crate) fn set_credentials(&self, provider: AwsCredentialProvider) {
        let _ = self.credentials.set(provider);
    }

    #[cfg(test)]
    pub(crate) fn derivations(&self) -> u64 {
        self.derivations.load(Ordering::Relaxed)
    }

    /// Whether `request` goes to the bucket's host, and so is the store's to sign.
    fn ours(&self, request: &HttpRequest) -> bool {
        request.uri().authority().is_some_and(|authority| {
            let authority = authority.as_str();
            let default = if self.https { ":443" } else { ":80" };
            authority.strip_suffix(default).unwrap_or(authority) == self.host
        })
    }

    async fn sign(&self, request: &mut HttpRequest) -> Result<(), HttpError> {
        let provider = self.credentials.get().ok_or_else(|| {
            HttpError::new(HttpErrorKind::Unknown, Unsigned("no credentials yet"))
        })?;
        let credential = provider
            .get_credential()
            .await
            .map_err(|e| HttpError::new(HttpErrorKind::Unknown, e))?;
        self.sign_at(request, &credential, SystemTime::now())
            .map_err(|e| HttpError::new(HttpErrorKind::Unknown, Unsigned(e)))
    }

    /// Signs `request` with `credential` as of `now`.
    fn sign_at(
        &self,
        request: &mut HttpRequest,
        credential: &Arc<AwsCredential>,
        now: SystemTime,
    ) -> Result<(), &'static str> {
        let seconds = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let day = seconds / 86_400;
        let mut stamp = [0u8; 16];
        let stamp = timestamp(seconds, &mut stamp);
        let mut payload_hex = [0u8; 64];
        let payload = self.payload_hash(request, &mut payload_hex)?;
        let headers = request.headers_mut();
        headers.insert(
            "x-amz-date",
            HeaderValue::from_str(stamp).expect("a valid header value"),
        );
        headers.insert(
            "x-amz-content-sha256",
            HeaderValue::from_str(payload).expect("a valid header value"),
        );
        if let Some(token) = &credential.token {
            headers.insert(
                "x-amz-security-token",
                HeaderValue::from_str(token).map_err(|_| "a session token that is not a header")?,
            );
        }
        let (canonical, signed) = self.canonical_request(request, payload)?;
        let mut canonical_hex = [0u8; 64];
        let canonical_hash = digest::digest(&digest::SHA256, canonical.as_bytes());
        let canonical_hash = hex(canonical_hash.as_ref(), &mut canonical_hex);
        let date = &stamp[..8];
        let mut to_sign = String::with_capacity(160);
        let _ = write!(
            to_sign,
            "AWS4-HMAC-SHA256\n{stamp}\n{date}/{}/s3/aws4_request\n{canonical_hash}",
            self.region
        );
        let mut signature_hex = [0u8; 64];
        let tag = self.with_key(day, date, credential, |key| {
            hmac::sign(key, to_sign.as_bytes())
        });
        let signature = hex(tag.as_ref(), &mut signature_hex);
        let mut authorization = String::with_capacity(256);
        let _ = write!(
            authorization,
            "AWS4-HMAC-SHA256 Credential={}/{date}/{}/s3/aws4_request, SignedHeaders={}, Signature={signature}",
            credential.key_id, self.region, &canonical[signed]
        );
        request.headers_mut().insert(
            AUTHORIZATION,
            HeaderValue::from_str(&authorization)
                .map_err(|_| "an access key that is not a header")?,
        );
        // The client sets `Host` from the URL, as it was signed.
        request.headers_mut().remove(HOST);
        Ok(())
    }

    /// The body's hash as signed: the request's [`PayloadHash`], the empty body's, a small body's
    /// in memory, or `UNSIGNED-PAYLOAD` over TLS.
    fn payload_hash<'a>(
        &self,
        request: &HttpRequest,
        out: &'a mut [u8; 64],
    ) -> Result<&'a str, &'static str> {
        if let Some(PayloadHash(hash)) = request.extensions().get::<PayloadHash>() {
            Ok(hex(hash, out))
        } else if request.body().content_length() == 0 {
            Ok(EMPTY_SHA256)
        } else if let Some(bytes) = request.body().as_bytes() {
            Ok(hex(digest::digest(&digest::SHA256, bytes).as_ref(), out))
        } else if self.https {
            Ok(UNSIGNED_PAYLOAD)
        } else {
            Err("a streamed body over plain HTTP must be signed by its hash")
        }
    }

    /// The canonical request (method, path, query, headers, signed headers, payload hash), and
    /// where the signed headers' list is in it.
    fn canonical_request(
        &self,
        request: &HttpRequest,
        payload: &str,
    ) -> Result<(String, std::ops::Range<usize>), &'static str> {
        let mut canonical = String::with_capacity(512);
        canonical.push_str(request.method().as_str());
        canonical.push('\n');
        canonical.push_str(request.uri().path());
        canonical.push('\n');
        canonical_query(request.uri().query().unwrap_or(""), &mut canonical);
        canonical.push('\n');
        let mut names: Vec<&str> = request
            .headers()
            .keys()
            .map(http::HeaderName::as_str)
            .filter(|name| {
                !matches!(
                    *name,
                    "authorization" | "content-length" | "user-agent" | "host"
                )
            })
            .collect();
        names.push("host");
        names.sort_unstable();
        names.dedup();
        for name in &names {
            canonical.push_str(name);
            canonical.push(':');
            if *name == "host" {
                canonical.push_str(&self.host);
            } else {
                for (i, value) in request.headers().get_all(*name).iter().enumerate() {
                    if i > 0 {
                        canonical.push(',');
                    }
                    let value = value.to_str().map_err(|_| "a header that is not text")?;
                    normalized(value, &mut canonical);
                }
            }
            canonical.push('\n');
        }
        canonical.push('\n');
        let signed_start = canonical.len();
        for (i, name) in names.iter().enumerate() {
            if i > 0 {
                canonical.push(';');
            }
            canonical.push_str(name);
        }
        let signed_end = canonical.len();
        canonical.push('\n');
        canonical.push_str(payload);

        Ok((canonical, signed_start..signed_end))
    }

    /// Runs `f` with the signing key of `day` for `credential`, deriving it only when the day
    /// or the credential changed.
    fn with_key<T>(
        &self,
        day: u64,
        date: &str,
        credential: &Arc<AwsCredential>,
        f: impl FnOnce(&hmac::Key) -> T,
    ) -> T {
        let fresh = |derived: &Derived| {
            derived.day == day
                && (Arc::ptr_eq(&derived.credential, credential)
                    || (derived.credential.key_id == credential.key_id
                        && derived.credential.secret_key == credential.secret_key))
        };
        {
            let derived = self.derived.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(derived) = derived.as_ref().filter(|d| fresh(d)) {
                return f(&derived.key);
            }
        }
        let key = derive(&credential.secret_key, date, &self.region);
        self.derivations.fetch_add(1, Ordering::Relaxed);
        let result = f(&key);
        *self.derived.write().unwrap_or_else(PoisonError::into_inner) = Some(Derived {
            day,
            credential: Arc::clone(credential),
            key,
        });
        result
    }
}

/// `YYYYMMDDTHHMMSSZ` for `seconds` since the epoch, in `out`.
fn timestamp(seconds: u64, out: &mut [u8; 16]) -> &str {
    let (year, month, date) = civil(seconds / 86_400);
    let rest = seconds % 86_400;
    write_digits(&mut out[0..4], year);
    write_digits(&mut out[4..6], month);
    write_digits(&mut out[6..8], date);
    out[8] = b'T';
    write_digits(&mut out[9..11], rest / 3600);
    write_digits(&mut out[11..13], rest / 60 % 60);
    write_digits(&mut out[13..15], rest % 60);
    out[15] = b'Z';
    std::str::from_utf8(out).expect("ASCII digits")
}

/// The `SigV4` signing key for S3 on `date` (`YYYYMMDD`) in `region`.
fn derive(secret: &str, date: &str, region: &str) -> hmac::Key {
    let mut seed = String::with_capacity(4 + secret.len());
    seed.push_str("AWS4");
    seed.push_str(secret);
    let mut key = hmac::Key::new(hmac::HMAC_SHA256, seed.as_bytes());
    for part in [date, region, "s3", "aws4_request"] {
        let tag = hmac::sign(&key, part.as_bytes());
        key = hmac::Key::new(hmac::HMAC_SHA256, tag.as_ref());
    }
    key
}

/// The canonical query: each parameter decoded (`+` is a space), encoded again with only the
/// unreserved characters left as they are, sorted, joined by `&`; a key with no `=` has an empty
/// value.
fn canonical_query(query: &str, out: &mut String) {
    if query.is_empty() {
        return;
    }
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (strict(&decode(key)), strict(&decode(value)))
        })
        .collect();
    pairs.sort_unstable();
    for (i, (key, value)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(key);
        out.push('=');
        out.push_str(value);
    }
}

/// Form decoding: `+` is a space, `%XX` a byte.
fn decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let value = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                if let Some(value) = value {
                    out.push(value);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            byte => out.push(byte),
        }
        i += 1;
    }
    out
}

/// Percent-encodes all but the unreserved characters, upper-case hex.
fn strict(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// A header value trimmed, with each run of spaces inside it made one.
fn normalized(value: &str, out: &mut String) {
    let mut space = false;
    for c in value.trim().chars() {
        if c == ' ' {
            space = true;
        } else {
            if space {
                out.push(' ');
                space = false;
            }
            out.push(c);
        }
    }
}

/// `bytes` in lower-case hex, in `out` (twice their length).
fn hex<'a>(bytes: &[u8], out: &'a mut [u8]) -> &'a str {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    for (i, byte) in bytes.iter().enumerate() {
        out[2 * i] = DIGITS[usize::from(byte >> 4)];
        out[2 * i + 1] = DIGITS[usize::from(byte & 0xf)];
    }
    std::str::from_utf8(&out[..2 * bytes.len()]).expect("hex digits")
}

fn write_digits(out: &mut [u8], mut value: u64) {
    for slot in out.iter_mut().rev() {
        *slot = b'0' + u8::try_from(value % 10).expect("a digit");
        value /= 10;
    }
}

/// The year, month and day of `days` since 1970-01-01 (the proleptic Gregorian calendar).
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[derive(Debug)]
struct Unsigned(&'static str);

impl std::fmt::Display for Unsigned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot sign the request: {}", self.0)
    }
}

impl std::error::Error for Unsigned {}

/// An HTTP client that signs the store's requests (see the module's documentation) and sends
/// them on the store's own connections ([`Pool`]), or through `object_store`'s reqwest client
/// when there is no pool (a proxy is set) and for every other host.
#[derive(Debug)]
pub(crate) struct Signer {
    inner: HttpClient,
    keys: Arc<Keys>,
    pool: Option<Arc<Pool>>,
    /// `hedge_after`: a `GET` to the bucket's host is hedged ([`crate::hedge`]).
    hedge: Option<Duration>,
}

impl Signer {
    pub(crate) fn new(
        inner: HttpClient,
        keys: Arc<Keys>,
        pool: Option<Arc<Pool>>,
        hedge: Option<Duration>,
    ) -> Self {
        Self {
            inner,
            keys,
            pool,
            hedge,
        }
    }

    /// Sends a signed request for the bucket's host: on the store's own connections, or through
    /// reqwest when there are none.
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        match &self.pool {
            Some(pool) => pool.send(request).await,
            None => self.inner.execute(request).await,
        }
    }
}

impl HttpService for Signer {
    fn call<'life0, 'async_trait>(
        &'life0 self,
        mut request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, HttpError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if !self.keys.ours(&request) {
                return self.inner.execute(request).await;
            }
            self.keys.sign(&mut request).await?;
            match self.hedge {
                Some(after) if request.method() == http::Method::GET => {
                    crate::hedge::hedged(request, after, |request| self.send(request)).await
                }
                _ => self.send(request).await,
            }
        })
    }
}

/// Builds `object_store`'s clients as [`Signer`]s around its reqwest client.
#[derive(Debug)]
pub(crate) struct Connector(
    pub(crate) Arc<Keys>,
    pub(crate) Option<Arc<Pool>>,
    pub(crate) Option<Duration>,
);

impl HttpConnector for Connector {
    fn connect(&self, options: &ClientOptions) -> object_store::Result<HttpClient> {
        let inner = ReqwestConnector::default().connect(options)?;
        Ok(HttpClient::new(Signer::new(
            inner,
            Arc::clone(&self.0),
            self.1.clone(),
            self.2,
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    use object_store::aws::AwsCredential;
    use object_store::client::{HttpRequest, HttpRequestBody};

    use super::{Keys, civil};

    /// The example credentials of AWS's `SigV4` documentation for S3.
    fn example() -> Arc<AwsCredential> {
        Arc::new(AwsCredential {
            key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned(),
            token: None,
        })
    }

    /// 2013-05-24T00:00:00Z, the documentation's date.
    fn may_24_2013() -> std::time::SystemTime {
        UNIX_EPOCH + Duration::from_hours(380_376)
    }

    fn get(uri: &str) -> HttpRequest {
        http::Request::get(uri)
            .body(HttpRequestBody::empty())
            .unwrap()
    }

    fn authorization(request: &HttpRequest) -> &str {
        request.headers()["authorization"].to_str().unwrap()
    }

    #[test]
    fn the_documentations_examples_sign_alike() {
        let keys = Keys::new("https://examplebucket.s3.amazonaws.com", "us-east-1");
        // GET Object with a range.
        let mut request = get("https://examplebucket.s3.amazonaws.com/test.txt");
        request
            .headers_mut()
            .insert("range", "bytes=0-9".parse().unwrap());
        keys.sign_at(&mut request, &example(), may_24_2013())
            .unwrap();
        assert_eq!(
            authorization(&request),
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        // GET Bucket (list objects), with a query.
        let mut request = get("https://examplebucket.s3.amazonaws.com/?max-keys=2&prefix=J");
        keys.sign_at(&mut request, &example(), may_24_2013())
            .unwrap();
        assert!(
            authorization(&request).ends_with(
                "Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
            ),
            "{}",
            authorization(&request)
        );
        assert_eq!(request.headers()["x-amz-date"], "20130524T000000Z");
        assert!(request.headers().get("host").is_none());
    }

    #[test]
    fn the_signing_key_is_derived_once_a_day_per_credential() {
        let keys = Keys::new("http://127.0.0.1:9000/cache", "us-east-1");
        let credential = example();
        for _ in 0..100 {
            let mut request = get("http://127.0.0.1:9000/cache/key");
            keys.sign_at(&mut request, &credential, may_24_2013())
                .unwrap();
        }
        assert_eq!(keys.derivations(), 1);
        let next_day = may_24_2013() + Duration::from_hours(24);
        let mut request = get("http://127.0.0.1:9000/cache/key");
        keys.sign_at(&mut request, &credential, next_day).unwrap();
        assert_eq!(keys.derivations(), 2);
        let rotated = Arc::new(AwsCredential {
            key_id: "AKIDROTATED".to_owned(),
            secret_key: "another".to_owned(),
            token: Some("session".to_owned()),
        });
        let mut request = get("http://127.0.0.1:9000/cache/key");
        keys.sign_at(&mut request, &rotated, next_day).unwrap();
        assert_eq!(keys.derivations(), 3);
        assert_eq!(request.headers()["x-amz-security-token"], "session");
        assert!(
            authorization(&request).contains(
                "SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token,"
            ),
            "{}",
            authorization(&request)
        );
    }

    #[test]
    fn only_the_buckets_host_is_signed_and_default_ports_drop() {
        let keys = Keys::new("https://s3.example.org:443/cache", "us-east-1");
        assert!(keys.ours(&get("https://s3.example.org/cache/k")));
        assert!(keys.ours(&get("https://s3.example.org:443/cache/k")));
        assert!(!keys.ours(&get("http://169.254.169.254/latest/api/token")));
        let plain = Keys::new("http://127.0.0.1:9000/cache", "us-east-1");
        assert!(plain.ours(&get("http://127.0.0.1:9000/cache/k")));
        assert!(!plain.ours(&get("http://127.0.0.1:9001/cache/k")));
    }

    #[test]
    fn a_streamed_body_over_plain_http_is_refused() {
        let keys = Keys::new("http://127.0.0.1:9000/cache", "us-east-1");
        let payload = object_store::PutPayload::from_iter([
            cachedaddy_api::Bytes::from_static(b"a"),
            cachedaddy_api::Bytes::from_static(b"b"),
        ]);
        let mut request = http::Request::put("http://127.0.0.1:9000/cache/k")
            .body(HttpRequestBody::from(payload))
            .unwrap();
        assert!(
            keys.sign_at(&mut request, &example(), may_24_2013())
                .is_err()
        );
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(15_849), (2013, 5, 24));
        assert_eq!(civil(11_016), (2000, 2, 29));
        assert_eq!(civil(20_791), (2026, 12, 4));
    }
}
