//! The cache service's twirp calls as JSON (`github.actions.results.api.v1.CacheService`): the
//! requests the toolkit (`@actions/cache`) and `BuildKit`'s go-actions-cache send, the answers they
//! read, and twirp's error form.
//!
//! Field names are the proto names in `snake_case`, as GitHub's service and the Go client use;
//! `lowerCamelCase` is read too (protobuf JSON's own form), and a `null` list as empty. `int64`
//! values travel as JSON strings, and numbers are read too.

use serde::Deserialize;
use serde_json::{Value, json};

/// The service's path prefix.
pub(crate) const SERVICE: &str = "/twirp/github.actions.results.api.v1.CacheService/";

/// A twirp error: its code and HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Code {
    InvalidArgument,
    Malformed,
    BadRoute,
    NotFound,
    AlreadyExists,
    PermissionDenied,
    Unauthenticated,
    Unavailable,
    Internal,
}

impl Code {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::Malformed => "malformed",
            Self::BadRoute => "bad_route",
            Self::NotFound => "not_found",
            Self::AlreadyExists => "already_exists",
            Self::PermissionDenied => "permission_denied",
            Self::Unauthenticated => "unauthenticated",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }

    /// Twirp's HTTP status for the code.
    pub(crate) const fn status(self) -> u16 {
        match self {
            Self::InvalidArgument | Self::Malformed => 400,
            Self::BadRoute | Self::NotFound => 404,
            Self::AlreadyExists => 409,
            Self::PermissionDenied => 403,
            Self::Unauthenticated => 401,
            Self::Unavailable => 503,
            Self::Internal => 500,
        }
    }

    /// The code for an HTTP status the core answered with.
    pub(crate) const fn of(status: u16) -> Self {
        match status {
            400 => Self::InvalidArgument,
            413 => Self::Malformed,
            401 => Self::Unauthenticated,
            403 => Self::PermissionDenied,
            404 | 405 => Self::BadRoute,
            // As twirp's clients read a status without a twirp body: the upstream or the service
            // is down for now, and the call may be retried.
            502..=504 => Self::Unavailable,
            _ => Self::Internal,
        }
    }
}

/// A twirp error body.
pub(crate) fn error(code: Code, message: &str) -> String {
    json!({"code": code.name(), "msg": message}).to_string()
}

/// A field that may come as a number or a string (`int64`).
#[derive(Deserialize)]
#[serde(untagged)]
enum Int64 {
    Number(u64),
    Text(String),
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Fields {
    key: Option<String>,
    version: Option<String>,
    #[serde(alias = "restoreKeys")]
    restore_keys: Option<Vec<String>>,
    #[serde(alias = "sizeBytes")]
    size_bytes: Option<Int64>,
}

/// A parsed call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Call {
    Create {
        key: String,
        version: String,
    },
    Finalize {
        key: String,
        version: String,
        size: u64,
    },
    Lookup {
        keys: Vec<String>,
        version: String,
    },
}

/// The longest key or version taken (the toolkit's limit for keys).
const MAX_FIELD: usize = 512;

/// The most keys a lookup may name, its primary key included (the toolkit's limit).
const MAX_KEYS: usize = 10;

fn field(value: Option<String>, name: &str) -> Result<String, String> {
    match value {
        Some(value) if !value.is_empty() && value.chars().count() <= MAX_FIELD => Ok(value),
        Some(value) if !value.is_empty() => {
            Err(format!("{name} is longer than {MAX_FIELD} characters"))
        }
        _ => Err(format!("{name} must be a non-empty string")),
    }
}

/// Parses the JSON body of `method`. `Ok(None)` for a method this service does not have.
pub(crate) fn parse(method: &str, body: &[u8]) -> Result<Option<Call>, (Code, String)> {
    let known = matches!(
        method,
        "CreateCacheEntry" | "FinalizeCacheEntryUpload" | "GetCacheEntryDownloadURL"
    );
    if !known {
        return Ok(None);
    }
    let fields: Fields = serde_json::from_slice(body).map_err(|error| {
        (
            Code::Malformed,
            format!("the request is not the call's JSON: {error}"),
        )
    })?;
    let invalid = |message: String| (Code::InvalidArgument, message);
    let key = field(fields.key, "key").map_err(invalid)?;
    let version = field(fields.version, "version").map_err(invalid)?;
    Ok(Some(match method {
        "CreateCacheEntry" => Call::Create { key, version },
        "FinalizeCacheEntryUpload" => {
            let size = match fields.size_bytes {
                Some(Int64::Number(size)) => size,
                Some(Int64::Text(text)) => text
                    .parse()
                    .map_err(|_| invalid("size_bytes must be a non-negative integer".to_owned()))?,
                None => return Err(invalid("size_bytes is missing".to_owned())),
            };
            Call::Finalize { key, version, size }
        }
        _ => {
            let mut keys = vec![key];
            for restore in fields.restore_keys.unwrap_or_default() {
                // The Go client repeats the primary key among the restore keys.
                let restore = field(Some(restore), "restore_keys").map_err(invalid)?;
                if !keys.contains(&restore) {
                    keys.push(restore);
                }
            }
            if keys.len() > MAX_KEYS {
                return Err(invalid(format!("at most {MAX_KEYS} keys may be looked up")));
            }
            Call::Lookup { keys, version }
        }
    }))
}

/// `CreateCacheEntryResponse` with an upload URL.
pub(crate) fn created(url: &str) -> String {
    json!({"ok": true, "signed_upload_url": url, "message": ""}).to_string()
}

/// `CreateCacheEntryResponse` refusing the upload, saying why: the toolkit warns `Cache
/// reservation failed: <message>`, retries nothing, and the job goes on without saving.
pub(crate) fn refused(message: &str) -> String {
    json!({"ok": false, "signed_upload_url": "", "message": message}).to_string()
}

/// `FinalizeCacheEntryUploadResponse` for a committed entry.
pub(crate) fn finalized(id: i64) -> String {
    json!({"ok": true, "entry_id": id.to_string(), "message": ""}).to_string()
}

/// `GetCacheEntryDownloadURLResponse`: found, or not (`ok: false`, which the clients take as a
/// miss).
pub(crate) fn found(hit: Option<(&str, &str)>) -> String {
    let value: Value = match hit {
        Some((url, key)) => json!({"ok": true, "signed_download_url": url, "matched_key": key}),
        None => json!({"ok": false, "signed_download_url": "", "matched_key": ""}),
    };
    value.to_string()
}
