//! The GitHub Actions cache protocol of cachedaddy (`type = "actions"`, R11): the cache service
//! v2 that `actions/cache`, the `setup-*` actions, every tool built on `@actions/cache` and
//! `BuildKit`'s `type=gha` cache talk to at `ACTIONS_RESULTS_URL`. Unlike every other cache, its
//! clients write, and its data cannot be refetched (R46).
//!
//! - **The cache service** (`POST /twirp/github.actions.results.api.v1.CacheService/<call>`,
//!   JSON): `CreateCacheEntry` reserves a key and version and answers an upload URL;
//!   `FinalizeCacheEntryUpload` commits the upload; `GetCacheEntryDownloadURL` matches the key
//!   and restore keys and answers a download URL. Each carries the job's runtime token, which
//!   the cache's validator verifies (`[cache.job_token]`); scopes come from it alone. A second
//!   reservation of a record answers twirp `already_exists` (409), as GitHub's does, which
//!   `BuildKit` needs; a miss answers `ok: false`.
//! - **Uploads** go to the signed upload URL (`PUT /upload/<payload>?sig=`) in the subset of
//!   Azure Blob Storage's API the clients' Azure SDK speaks: `Put Blob`, `Put Block`
//!   (`comp=block&blockid=`), `Put Block List` (`comp=blocklist`). Bodies are streamed.
//! - **Downloads** come from the signed download URL (`GET /download/<payload>?sig=`), ranges
//!   honoured, Azure's `x-ms-range` before `Range` (`BuildKit` resumes with it alone).
//! - **Every other twirp call** (the artifact service) is forwarded to GitHub's results service
//!   with the job's runtime token: the one place a client's credential goes upstream (R22).
//!
//! The cache must answer at the root of its own host: the toolkit drops any path in
//! `ACTIONS_RESULTS_URL`.

mod azure;
mod config;
mod describe;
mod sign;
mod twirp;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cachedaddy_api::{
    BoxFuture, Bytes, CacheKey, Class, Document, Error, Headers, JobToken, Method, Plan, Request,
    Result, Retention, UpstreamRequest, WriteAnswer, WriteCall, WriteOutcome,
};

pub use config::{ActionsConfig, GITHUB_RESULTS};

use sign::{Claim, Kind, Refused};
use twirp::Code;

/// The factory, registered as `type = "actions"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = ActionsConfig;
    const TYPE: &'static str = "actions";

    fn build(&self, config: ActionsConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move {
            config.check()?;
            Ok(Arc::new(Actions::new(config)) as Arc<Self::Plugin>)
        })
    }
}

/// One `actions` cache.
#[derive(Debug)]
pub struct Actions {
    config: ActionsConfig,
}

/// What a request is, by its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route<'a> {
    /// A cache service call.
    Cache(&'a str),
    /// Another twirp service's call, forwarded.
    Forward,
    /// A signed upload URL's payload.
    Upload(&'a str),
    /// A signed download URL's payload.
    Download(&'a str),
    Unknown,
}

fn route(path: &str) -> Route<'_> {
    if let Some(method) = path.strip_prefix(twirp::SERVICE) {
        return Route::Cache(method);
    }
    if path.starts_with("/twirp/") {
        return Route::Forward;
    }
    if let Some(payload) = path.strip_prefix("/upload/") {
        return Route::Upload(payload);
    }
    if let Some(payload) = path.strip_prefix("/download/") {
        return Route::Download(payload);
    }
    Route::Unknown
}

/// A query's value for `name`, percent-decoded.
fn query(request: &Request, name: &str) -> Option<String> {
    request
        .query
        .as_deref()?
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(field, _)| *field == name)
        .map(|(_, value)| percent_decode(value))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| char::from(b).to_digit(16);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(u8::try_from(high * 16 + low).unwrap_or(b'?'));
            i += 3;
            continue;
        }
        // A `+` stays a `+`: the clients encode base64 block ids' `+` as `%2B`, and a raw one
        // is the id's own.
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn plan(class: Class) -> Plan {
    Plan {
        key: CacheKey::new(""),
        class,
        upstreams: Vec::new(),
        expected_digest: None,
        rewrite: false,
        group: None,
        fresh_after: Vec::new(),
        stats_type: None,
    }
}

fn json(status: u16, body: String) -> WriteAnswer {
    let mut headers = Headers::new();
    headers.append("content-type", "application/json");
    WriteAnswer {
        status,
        document: Document {
            headers,
            body: Bytes::from(body),
        },
    }
}

fn twirp_error(code: Code, message: &str) -> WriteAnswer {
    json(code.status(), twirp::error(code, message))
}

impl Actions {
    /// A cache with these settings.
    #[must_use]
    pub const fn new(config: ActionsConfig) -> Self {
        Self { config }
    }

    fn key(&self) -> &[u8] {
        self.config.signing_key.expose().as_bytes()
    }

    /// The claim of a signed URL's payload, checked at `now`.
    fn claim(&self, request: &Request, kind: Kind, payload: &str, now: u64) -> Result<Claim> {
        let signature = query(request, "sig").unwrap_or_default();
        sign::verify(self.key(), kind, payload, &signature, now).map_err(|refused| {
            Error::Unauthenticated(match refused {
                Refused::Signature => "this URL was not issued by this cache".to_owned(),
                Refused::Expired => "this URL has expired: ask for a new one".to_owned(),
            })
        })
    }

    fn url(&self, request: &Request, kind: Kind, claim: &Claim) -> String {
        format!(
            "{}{}",
            request.base_url,
            sign::sign(self.key(), kind, claim)
        )
    }

    /// [`Protocol::write_call`] at `now` (seconds since the Unix epoch).
    fn call_at(&self, request: &Request, now: u64) -> Result<WriteCall> {
        match route(&request.path) {
            Route::Cache(method) => {
                let token = JobToken(
                    request
                        .headers
                        .get("authorization")
                        .and_then(|value| value.strip_prefix("Bearer "))
                        .unwrap_or("")
                        .to_owned(),
                );
                let call = twirp::parse(method, &request.body)
                    .map_err(|(_, message)| Error::Invalid(message))?
                    .ok_or(Error::NotFound)?;
                Ok(match call {
                    twirp::Call::Create { key, version } => WriteCall::Reserve {
                        token,
                        key,
                        version,
                    },
                    twirp::Call::Finalize { key, version, size } => WriteCall::Finalize {
                        token,
                        key,
                        version,
                        size,
                    },
                    twirp::Call::Lookup { keys, version } => WriteCall::Lookup {
                        token,
                        keys,
                        version,
                    },
                })
            }
            Route::Upload(payload) => {
                let upload = self.claim(request, Kind::Upload, payload, now)?.as_upload();
                match query(request, "comp").as_deref() {
                    None => Ok(WriteCall::Upload {
                        upload,
                        block: None,
                        limit: self.config.max_entry_size.0,
                    }),
                    Some("block") => {
                        let block = query(request, "blockid")
                            .filter(|id| !id.is_empty())
                            .ok_or_else(|| Error::Invalid("a block needs a blockid".to_owned()))?;
                        Ok(WriteCall::Upload {
                            upload,
                            block: Some(block),
                            limit: self.config.max_entry_size.0,
                        })
                    }
                    Some("blocklist") => Ok(WriteCall::Assemble {
                        upload,
                        blocks: azure::block_list(&request.body).map_err(Error::Invalid)?,
                    }),
                    Some(other) => Err(Error::Unsupported(format!(
                        "comp={other} is not an upload this cache takes"
                    ))),
                }
            }
            Route::Download(payload) => {
                let claim = self.claim(request, Kind::Download, payload, now)?;
                Ok(WriteCall::Download {
                    record: claim.record,
                    range: request
                        .headers
                        .get("x-ms-range")
                        .or_else(|| request.headers.get("range"))
                        .map(str::to_owned),
                })
            }
            Route::Forward | Route::Unknown => Err(Error::NotFound),
        }
    }

    /// [`Protocol::write_answer`] at `now`.
    fn answer_at(
        &self,
        request: &Request,
        call: &WriteCall,
        outcome: WriteOutcome,
        now: u64,
    ) -> WriteAnswer {
        let seed = format!(
            "{}?{}",
            request.path,
            request.query.as_deref().unwrap_or("")
        );
        if matches!(call, WriteCall::Upload { .. } | WriteCall::Assemble { .. }) {
            let (status, document) = match outcome {
                WriteOutcome::Stored => (201, azure::created(&seed, &http_date(now))),
                // Azure's SDK retries no 404, and the toolkit's save warns with the message
                // and goes on without the cache: the job does not fail.
                WriteOutcome::Gone(gone) => {
                    (404, azure::error("BlobNotFound", gone.explain(), &seed))
                }
                WriteOutcome::MissingBlock(block) => (
                    400,
                    azure::error(
                        "InvalidBlockList",
                        &format!("block {block} was never uploaded"),
                        &seed,
                    ),
                ),
                WriteOutcome::TooLarge { limit } => (
                    413,
                    azure::error(
                        "RequestBodyTooLarge",
                        &format!("a cache entry may hold at most {limit} bytes"),
                        &seed,
                    ),
                ),
                other => (
                    500,
                    azure::error("InternalError", &format!("unexpected: {other:?}"), &seed),
                ),
            };
            return WriteAnswer { status, document };
        }
        match outcome {
            WriteOutcome::Reserved(upload) => {
                let expires = now.saturating_add(self.config.upload_url_ttl.0.as_secs());
                let url = self.url(request, Kind::Upload, &Claim::upload(&upload, expires));
                json(200, twirp::created(&url))
            }
            // `ok: false`, never a 429: the toolkit retries a 429, and an upload refused for want
            // of room would only be refused again.
            WriteOutcome::Refused(reason) => json(200, twirp::refused(&reason)),
            WriteOutcome::Committed { id } => json(200, twirp::finalized(id)),
            WriteOutcome::Found { record, .. } => {
                let claim = Claim {
                    record,
                    upload: String::new(),
                    expires: now.saturating_add(self.config.download_url_ttl.0.as_secs()),
                };
                let url = self.url(request, Kind::Download, &claim);
                json(200, twirp::found(Some((&url, &claim.record.key))))
            }
            WriteOutcome::Miss => json(200, twirp::found(None)),
            WriteOutcome::Exists => twirp_error(
                Code::AlreadyExists,
                "cache entry with the same key, version, and scope already exists",
            ),
            // The toolkit retries no 404: its save warns `Failed to save: ...` with the message.
            WriteOutcome::Gone(gone) => twirp_error(Code::NotFound, gone.explain()),
            WriteOutcome::SizeMismatch { claimed, stored } => twirp_error(
                Code::InvalidArgument,
                &format!("size_bytes is {claimed}, but {stored} bytes were uploaded"),
            ),
            WriteOutcome::Denied { write: true } => twirp_error(
                Code::PermissionDenied,
                "cache write denied: the job's token allows no cache writes",
            ),
            WriteOutcome::Denied { write: false } => twirp_error(
                Code::PermissionDenied,
                "cache read denied: the job's token allows no cache reads",
            ),
            WriteOutcome::Unauthenticated(reason) => twirp_error(Code::Unauthenticated, &reason),
            WriteOutcome::Unavailable(reason) => twirp_error(Code::Unavailable, &reason),
            other => twirp_error(Code::Internal, &format!("unexpected: {other:?}")),
        }
    }
}

/// An HTTP date (RFC 9110 IMF-fixdate) for `secs` since the Unix epoch.
fn http_date(secs: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = secs / 86_400;
    let rest = secs % 86_400;
    // Civil from days (Howard Hinnant's algorithm), for the proleptic Gregorian calendar.
    let z = i64::try_from(days).unwrap_or(0) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{}, {day:02} {} {year} {:02}:{:02}:{:02} GMT",
        DAYS[usize::try_from(days % 7).unwrap_or(0)],
        MONTHS[usize::try_from(month - 1).unwrap_or(0)],
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

impl cachedaddy_api::Protocol for Actions {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        let refuse = |allowed: &str| {
            Err(Error::Unsupported(format!(
                "{} is answered to {allowed} only",
                request.path
            )))
        };
        match route(&request.path) {
            Route::Cache(_) if request.method == Method::Post => Ok(plan(Class::Write)),
            Route::Upload(_) if request.method == Method::Put => Ok(plan(Class::Write)),
            Route::Download(_) if matches!(request.method, Method::Get | Method::Head) => {
                Ok(plan(Class::Write))
            }
            Route::Forward if request.method == Method::Post => {
                let mut headers = Headers::new();
                for name in ["content-type", "accept"] {
                    if let Some(value) = request.headers.get(name) {
                        headers.append(name, value);
                    }
                }
                let query = request
                    .query
                    .as_deref()
                    .map_or_else(String::new, |q| format!("?{q}"));
                Ok(Plan {
                    upstreams: vec![UpstreamRequest {
                        method: Method::Post,
                        url: format!(
                            "{}{}{query}",
                            self.config.results_upstream.trim_end_matches('/'),
                            request.path
                        ),
                        headers,
                    }],
                    ..plan(Class::PassThrough)
                })
            }
            Route::Cache(_) | Route::Forward => refuse("POST"),
            Route::Upload(_) => refuse("PUT"),
            Route::Download(_) => refuse("GET and HEAD"),
            Route::Unknown => Err(Error::NotFound),
        }
    }

    fn streams_body(&self, request: &Request) -> bool {
        request.method == Method::Put
            && matches!(route(&request.path), Route::Upload(_))
            && query(request, "comp").as_deref() != Some("blocklist")
    }

    fn forwards_authorization(&self, request: &Request, plan: &Plan) -> bool {
        // Only the forwarded twirp calls, and only to GitHub's results host (checked when the
        // cache is built).
        plan.class == Class::PassThrough && route(&request.path) == Route::Forward
    }

    fn write_call(&self, request: &Request) -> Result<WriteCall> {
        self.call_at(request, now())
    }

    fn write_answer(
        &self,
        request: &Request,
        call: &WriteCall,
        outcome: WriteOutcome,
    ) -> Result<WriteAnswer> {
        Ok(self.answer_at(request, call, outcome, now()))
    }

    fn retention(&self) -> Option<Retention> {
        Some(Retention {
            max_idle: Some(self.config.idle.0),
            max_size_per_repository: Some(self.config.max_size_per_repository.0),
            in_global_budget: self.config.in_global_budget,
            uploads_share: Some(self.config.uploads_share),
        })
    }

    fn error_document(&self, path: &str, status: u16, message: &str) -> Option<Document> {
        match route(path) {
            Route::Cache(_) | Route::Forward => {
                let mut headers = Headers::new();
                headers.append("content-type", "application/json");
                Some(Document {
                    headers,
                    body: twirp::error(Code::of(status), message).into(),
                })
            }
            Route::Upload(_) | Route::Download(_) => {
                Some(azure::error(azure::code_of(status), message, path))
            }
            Route::Unknown => None,
        }
    }
}

#[cfg(test)]
mod tests;
