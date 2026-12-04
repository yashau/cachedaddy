//! The configuration of `[blob] type = "s3"`.

use std::path::PathBuf;
use std::time::Duration;

use cachedaddy_api::{ByteSize, HumanDuration, Secret};
use serde::{Deserialize, Serialize};

/// The smallest part S3 accepts in a multipart upload, other than the last.
pub const MIN_PART_SIZE: u64 = 5 << 20;

/// The largest part, and the largest single `PutObject`, S3 accepts.
pub const MAX_PART_SIZE: u64 = 5 << 30;

/// The most parts one multipart upload may have.
pub const MAX_PARTS: u64 = 10_000;

/// The default part size: the design's part size for large objects (16 MiB).
pub const DEFAULT_PART_SIZE: ByteSize = ByteSize(16 << 20);

/// The default bound on the upload buffers of every put together.
pub const DEFAULT_UPLOAD_MEMORY: ByteSize = ByteSize(64 << 20);

/// How many parts of one multipart put are sent at once, at most, by default.
pub const DEFAULT_UPLOAD_PARTS: u32 = 4;

/// The most parts of one multipart put `upload_parts` may send at once.
pub const MAX_UPLOAD_PARTS: u32 = 16;

/// How long an incomplete multipart upload is kept before the store aborts it, by default: a
/// day, as long as the shortest lifecycle rule S3 allows.
pub const DEFAULT_ABORT_UPLOADS_AFTER: HumanDuration = HumanDuration(Duration::from_hours(24));

/// The shortest `abort_uploads_after`, for tests; a deployment keeps it far above its longest put,
/// whose upload it would otherwise abort.
pub const MIN_ABORT_UPLOADS_AFTER: Duration = Duration::from_mins(1);

/// How long a connection may take to open (TCP and TLS), by default.
pub const DEFAULT_CONNECT_TIMEOUT: HumanDuration = HumanDuration(Duration::from_secs(10));

/// How long a request may go without receiving a byte, by default (see [`Config::read_timeout`]).
pub const DEFAULT_READ_TIMEOUT: HumanDuration = HumanDuration(Duration::from_secs(30));

/// The shortest `connect_timeout` and `read_timeout`.
pub const MIN_TIMEOUT: Duration = Duration::from_secs(1);

/// The shortest `hedge_after`.
pub const MIN_HEDGE_AFTER: Duration = Duration::from_millis(1);

/// How requests name the bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UrlStyle {
    /// `https://<endpoint>/<bucket>/<key>`: what self-hosted stores (`RustFS`, Ceph RGW, Garage)
    /// expect.
    #[default]
    Path,
    /// `https://<bucket>.<endpoint host>/<key>`.
    VirtualHosted,
}

/// The configuration of `[blob] type = "s3"`: any S3-compatible store.
///
/// Every key left out is taken from the standard AWS environment (`AWS_ENDPOINT_URL_S3`,
/// `AWS_ENDPOINT`, `AWS_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
/// `AWS_SESSION_TOKEN`), and with no keys at all the credential chain (web identity, the ECS and
/// EKS container endpoints, the instance metadata service) supplies them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Raw")]
pub struct Config {
    /// The store's URL, `https://...` (or `http://...`, sent in the clear), with no path.
    /// AWS's own endpoint for the region when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// The region requests are signed for (`us-east-1` when absent here and in the
    /// environment).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// The bucket. It must exist.
    pub bucket: String,
    /// A key prefix every object is stored under, so a bucket can be shared: `""` (the
    /// default) or path segments, stored with a trailing `/` (`cachedaddy/`).
    pub prefix: String,
    /// The access key; with `secret_access_key`, or neither.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_key_id: Option<Secret>,
    /// The secret key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_access_key: Option<Secret>,
    /// A session token for temporary keys.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_token: Option<Secret>,
    /// Path-style (the default) or virtual-hosted requests.
    pub url_style: UrlStyle,
    /// A PEM file of CA certificates trusted besides the built-in Mozilla roots, for a private
    /// endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// Objects up to this size go up in one `PutObject`; larger ones in parts of this size
    /// (default `16MiB`, 5 MiB to 5 GiB), raised for an object that would need more than 10,000.
    pub part_size: ByteSize,
    /// The memory the upload buffers of every put share (default `64MiB`, at least twice
    /// `part_size`): a single put holds its object, a multipart put two parts (one filling, one
    /// sending) and more while the memory has room (see `upload_parts`), and a put waits for its
    /// share. Counted in `[limits] memory`.
    pub upload_memory: ByteSize,
    /// The most parts of one multipart put sent at once (default `4`, 1 to 16): a put takes one
    /// part's memory for each beyond the first only if `upload_memory` has it free then, so
    /// puts at once share the memory rather than wait for each other.
    pub upload_parts: u32,
    /// Incomplete multipart uploads under the prefix started longer ago than this (default
    /// `1d`, at least `1m`) are aborted, from one replica at a time, hourly: what a crashed put
    /// left. Keep it far above the longest put, whose upload would otherwise be aborted under it.
    pub abort_uploads_after: HumanDuration,
    /// How long opening a connection, TCP and TLS, may take (default `10s`, at least `1s`).
    pub connect_timeout: HumanDuration,
    /// How long a request may go without receiving a byte (default `30s`, at least `1s`): from
    /// its start until its answer begins (for a `PutObject` or a part, the time to send its
    /// body), then between reads of the answer's body. A body that keeps arriving is never cut,
    /// however long it takes; a stalled one is retried, a read resuming where it stopped.
    pub read_timeout: HumanDuration,
    /// Hedged reads (off by default): a `GetObject` whose answer has not begun within this
    /// long (at least `1ms`, below `read_timeout`) is sent once more on another connection, and
    /// whichever answer begins first is read. Set above the store's usual time to first byte
    /// (its p95 or p99), since each hedge is a second request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hedge_after: Option<HumanDuration>,
}

/// What a configuration table says, before it is checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    endpoint: Option<String>,
    region: Option<String>,
    bucket: String,
    #[serde(default)]
    prefix: String,
    access_key_id: Option<Secret>,
    secret_access_key: Option<Secret>,
    session_token: Option<Secret>,
    #[serde(default)]
    url_style: UrlStyle,
    ca_file: Option<PathBuf>,
    part_size: Option<ByteSize>,
    upload_memory: Option<ByteSize>,
    upload_parts: Option<u32>,
    abort_uploads_after: Option<HumanDuration>,
    connect_timeout: Option<HumanDuration>,
    read_timeout: Option<HumanDuration>,
    hedge_after: Option<HumanDuration>,
}

impl TryFrom<Raw> for Config {
    type Error = String;

    fn try_from(raw: Raw) -> Result<Self, String> {
        if let Some(endpoint) = &raw.endpoint {
            let (_, host) = endpoint_host(endpoint)?;
            // A bucket name cannot go in front of an IP address: `c.[2001:db8::1]` names no host.
            let name = host
                .rsplit_once(':')
                .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
                .map_or(host, |(name, _)| name);
            let literal = name.starts_with('[') || name.parse::<std::net::Ipv4Addr>().is_ok();
            if literal && raw.url_style == UrlStyle::VirtualHosted {
                return Err(format!(
                    "endpoint {endpoint:?} is an IP address, which url_style = \"virtual-hosted\" \
                     cannot put the bucket in front of: use the default, \"path\""
                ));
            }
        }
        if raw.bucket.is_empty()
            || !raw
                .bucket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
        {
            return Err(format!(
                "bucket {:?} is not a bucket name: letters, digits, '-', '.' and '_'",
                raw.bucket
            ));
        }
        let prefix = prefix(&raw.prefix)?;
        match (&raw.access_key_id, &raw.secret_access_key) {
            (Some(_), None) | (None, Some(_)) => {
                return Err(
                    "access_key_id and secret_access_key go together: set both, or neither to use the AWS environment and credential chain"
                        .to_owned(),
                );
            }
            (None, None) if raw.session_token.is_some() => {
                return Err("session_token needs access_key_id and secret_access_key".to_owned());
            }
            _ => {}
        }
        let part_size = raw.part_size.unwrap_or(DEFAULT_PART_SIZE);
        if !(MIN_PART_SIZE..=MAX_PART_SIZE).contains(&part_size.0) {
            return Err(format!(
                "part_size {part_size} is outside S3's limits, {} to {}",
                ByteSize(MIN_PART_SIZE),
                ByteSize(MAX_PART_SIZE)
            ));
        }
        let two_parts = ByteSize(2 * part_size.0);
        let upload_memory = raw
            .upload_memory
            .unwrap_or(DEFAULT_UPLOAD_MEMORY.max(two_parts));
        if upload_memory < two_parts {
            return Err(format!(
                "upload_memory {upload_memory} is below twice part_size {part_size}: a multipart put holds two parts, one filling and one sending"
            ));
        }
        let upload_parts = raw.upload_parts.unwrap_or(DEFAULT_UPLOAD_PARTS);
        if !(1..=MAX_UPLOAD_PARTS).contains(&upload_parts) {
            return Err(format!(
                "upload_parts {upload_parts} is outside 1 to {MAX_UPLOAD_PARTS}"
            ));
        }
        let abort_uploads_after = raw
            .abort_uploads_after
            .unwrap_or(DEFAULT_ABORT_UPLOADS_AFTER);
        if abort_uploads_after.0 < MIN_ABORT_UPLOADS_AFTER {
            return Err(format!(
                "abort_uploads_after {abort_uploads_after} is below 1m: a running put's upload could be aborted"
            ));
        }
        let (connect_timeout, read_timeout, hedge_after) = timeouts(&raw)?;
        Ok(Self {
            endpoint: raw.endpoint,
            region: raw.region,
            bucket: raw.bucket,
            prefix,
            access_key_id: raw.access_key_id,
            secret_access_key: raw.secret_access_key,
            session_token: raw.session_token,
            url_style: raw.url_style,
            ca_file: raw.ca_file,
            part_size,
            upload_memory,
            upload_parts,
            abort_uploads_after,
            connect_timeout,
            read_timeout,
            hedge_after,
        })
    }
}

/// `connect_timeout`, `read_timeout` and `hedge_after`, defaulted and checked.
fn timeouts(raw: &Raw) -> Result<(HumanDuration, HumanDuration, Option<HumanDuration>), String> {
    let connect_timeout = raw.connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT);
    let read_timeout = raw.read_timeout.unwrap_or(DEFAULT_READ_TIMEOUT);
    for (key, value) in [
        ("connect_timeout", connect_timeout),
        ("read_timeout", read_timeout),
    ] {
        if value.0 < MIN_TIMEOUT {
            return Err(format!("{key} {value} is below 1s"));
        }
    }
    if let Some(hedge_after) = raw.hedge_after
        && !(MIN_HEDGE_AFTER..read_timeout.0).contains(&hedge_after.0)
    {
        return Err(format!(
            "hedge_after {hedge_after} is outside 1ms to read_timeout ({read_timeout})"
        ));
    }
    Ok((connect_timeout, read_timeout, raw.hedge_after))
}

impl Config {
    /// A configuration for `bucket` with every other key at its default.
    #[must_use]
    pub fn new(bucket: impl Into<String>) -> Self {
        Self {
            endpoint: None,
            region: None,
            bucket: bucket.into(),
            prefix: String::new(),
            access_key_id: None,
            secret_access_key: None,
            session_token: None,
            url_style: UrlStyle::Path,
            ca_file: None,
            part_size: DEFAULT_PART_SIZE,
            upload_memory: DEFAULT_UPLOAD_MEMORY,
            upload_parts: DEFAULT_UPLOAD_PARTS,
            abort_uploads_after: DEFAULT_ABORT_UPLOADS_AFTER,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            read_timeout: DEFAULT_READ_TIMEOUT,
            hedge_after: None,
        }
    }
}

/// The scheme and host of an endpoint, which must be `http://` or `https://` with no path.
pub(crate) fn endpoint_host(endpoint: &str) -> Result<(&str, &str), String> {
    let invalid = || {
        format!(
            "endpoint {endpoint:?} is not a URL such as \"https://s3.example.org\" with no path"
        )
    };
    let (scheme, rest) = endpoint.split_once("://").ok_or_else(invalid)?;
    if !matches!(scheme, "http" | "https") {
        return Err(invalid());
    }
    let host = rest.strip_suffix('/').unwrap_or(rest);
    if host.is_empty() || host.contains(['/', '?', '#', '@']) {
        return Err(invalid());
    }
    Ok((scheme, host))
}

/// A key prefix as stored: empty, or segments joined by `/` with one trailing `/`.
fn prefix(raw: &str) -> Result<String, String> {
    let trimmed = raw.strip_suffix('/').unwrap_or(raw);
    if trimmed.is_empty() {
        return if raw.is_empty() {
            Ok(String::new())
        } else {
            Err(format!("prefix {raw:?} is not path segments"))
        };
    }
    let valid = trimmed.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    });
    if valid {
        Ok(format!("{trimmed}/"))
    } else {
        Err(format!(
            "prefix {raw:?} is not path segments of letters, digits, '-', '.' and '_' (such as \"cachedaddy/\")"
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::{ByteSize, Secret};

    use super::{Config, UrlStyle};

    fn parse(text: &str) -> Result<Config, String> {
        toml::from_str::<Config>(text).map_err(|error| error.message().to_owned())
    }

    #[test]
    fn a_full_table_parses() {
        let config = parse(
            r#"
            endpoint = "https://s3.example.org"
            region = "eu-west-1"
            bucket = "cache"
            prefix = "team/cachedaddy"
            access_key_id = "AKIA"
            secret_access_key = "shh"
            session_token = "tok"
            url_style = "virtual-hosted"
            ca_file = "/etc/cachedaddy/s3-ca.pem"
            part_size = "32MiB"
            upload_memory = "256MiB"
            upload_parts = 8
            connect_timeout = "5s"
            read_timeout = "2m"
            hedge_after = "150ms"
            "#,
        )
        .unwrap();
        assert_eq!(config.endpoint.as_deref(), Some("https://s3.example.org"));
        assert_eq!(config.region.as_deref(), Some("eu-west-1"));
        assert_eq!(config.prefix, "team/cachedaddy/");
        assert_eq!(config.access_key_id, Some(Secret::new("AKIA")));
        assert_eq!(config.secret_access_key, Some(Secret::new("shh")));
        assert_eq!(config.url_style, UrlStyle::VirtualHosted);
        assert_eq!(config.part_size, ByteSize(32 << 20));
        assert_eq!(config.upload_memory, ByteSize(256 << 20));
        assert_eq!(config.upload_parts, 8);
        assert_eq!(config.connect_timeout.0, Duration::from_secs(5));
        assert_eq!(config.read_timeout.0, Duration::from_mins(2));
        assert_eq!(
            config.hedge_after,
            Some(cachedaddy_api::HumanDuration(Duration::from_millis(150)))
        );
    }

    #[test]
    fn defaults() {
        let config = parse(r#"bucket = "cache""#).unwrap();
        assert_eq!(config, Config::new("cache"));
        assert_eq!(config.part_size, ByteSize(16 << 20));
        assert_eq!(config.upload_memory, ByteSize(64 << 20));
        assert_eq!(config.upload_parts, 4);
        assert_eq!(config.url_style, UrlStyle::Path);
        assert_eq!(config.prefix, "");
        assert_eq!(config.connect_timeout.0, Duration::from_secs(10));
        assert_eq!(config.read_timeout.0, Duration::from_secs(30));
        assert_eq!(config.hedge_after, None, "reads are not hedged by default");
        // A part size above half the default memory raises the memory to two parts.
        let big = parse("bucket = \"cache\"\npart_size = \"128MiB\"").unwrap();
        assert_eq!(big.upload_memory, ByteSize(256 << 20));
    }

    #[test]
    fn secrets_print_redacted() {
        let config = parse(
            "bucket = \"cache\"\naccess_key_id = \"AKIA\"\nsecret_access_key = \"shh\"\nsession_token = \"tok\"",
        )
        .unwrap();
        let printed = toml::to_string(&config).unwrap();
        for secret in ["AKIA", "shh", "tok"] {
            assert!(
                !printed.contains(&format!("\"{secret}\"")),
                "{secret} printed: {printed}"
            );
        }
        assert_eq!(printed.matches("<redacted>").count(), 3, "{printed}");
        assert!(!format!("{config:?}").contains("shh"));
    }

    #[test]
    fn mistakes_are_refused_by_name() {
        for (table, expected) in [
            ("bucket = \"cache\"\nnope = 1", "unknown field `nope`"),
            ("", "missing field `bucket`"),
            ("bucket = \"a/b\"", "not a bucket name"),
            ("bucket = \"\"", "not a bucket name"),
            ("bucket = \"c\"\nendpoint = \"s3.example.org\"", "not a URL"),
            (
                "bucket = \"c\"\nendpoint = \"ftp://s3.example.org\"",
                "not a URL",
            ),
            (
                "bucket = \"c\"\nendpoint = \"https://s3.example.org/x\"",
                "not a URL",
            ),
            ("bucket = \"c\"\nendpoint = \"https://\"", "not a URL"),
            ("bucket = \"c\"\nprefix = \"/\"", "not path segments"),
            ("bucket = \"c\"\nprefix = \"a//b\"", "not path segments"),
            ("bucket = \"c\"\nprefix = \"a/../b\"", "not path segments"),
            ("bucket = \"c\"\nprefix = \"a b\"", "not path segments"),
            ("bucket = \"c\"\naccess_key_id = \"k\"", "go together"),
            ("bucket = \"c\"\nsecret_access_key = \"s\"", "go together"),
            (
                "bucket = \"c\"\nsession_token = \"t\"",
                "needs access_key_id",
            ),
            (
                "bucket = \"c\"\npart_size = \"4MiB\"",
                "outside S3's limits",
            ),
            (
                "bucket = \"c\"\npart_size = \"6GiB\"",
                "outside S3's limits",
            ),
            (
                "bucket = \"c\"\npart_size = \"32MiB\"\nupload_memory = \"48MiB\"",
                "below twice part_size",
            ),
            (
                "bucket = \"c\"\nupload_parts = 0",
                "upload_parts 0 is outside 1 to 16",
            ),
            (
                "bucket = \"c\"\nupload_parts = 17",
                "upload_parts 17 is outside 1 to 16",
            ),
            (
                "bucket = \"c\"\nread_timeout = \"500ms\"",
                "read_timeout 500ms is below 1s",
            ),
            (
                "bucket = \"c\"\nconnect_timeout = \"0s\"",
                "connect_timeout 0ms is below 1s",
            ),
            (
                "bucket = \"c\"\nhedge_after = \"0s\"",
                "hedge_after 0ms is outside 1ms to read_timeout (30s)",
            ),
            (
                "bucket = \"c\"\nhedge_after = \"30s\"",
                "hedge_after 30s is outside 1ms to read_timeout (30s)",
            ),
            (
                "bucket = \"c\"\nurl_style = \"dns\"",
                "unknown variant `dns`",
            ),
            (
                "bucket = \"c\"\nendpoint = \"http://[2001:db8::9]:9000\"\nurl_style = \"virtual-hosted\"",
                "is an IP address",
            ),
            (
                "bucket = \"c\"\nendpoint = \"https://192.0.2.9\"\nurl_style = \"virtual-hosted\"",
                "is an IP address",
            ),
        ] {
            let error = parse(table).unwrap_err();
            assert!(error.contains(expected), "{table:?}: {error}");
        }
    }

    #[test]
    fn an_ipv6_endpoint_is_taken_path_style() {
        for endpoint in [
            "http://[2001:db8::9]:9000",
            "https://[2001:db8::9]",
            "http://[2001:db8::9]:9000/",
        ] {
            let config = parse(&format!("bucket = \"c\"\nendpoint = {endpoint:?}")).unwrap();
            assert_eq!(config.endpoint.as_deref(), Some(endpoint));
            assert_eq!(config.url_style, UrlStyle::Path);
        }
    }

    #[test]
    fn prefixes_are_stored_with_one_trailing_slash() {
        for (written, stored) in [
            ("", ""),
            ("a", "a/"),
            ("a/", "a/"),
            ("a/b.c-d_e", "a/b.c-d_e/"),
        ] {
            let config = parse(&format!("bucket = \"c\"\nprefix = {written:?}")).unwrap();
            assert_eq!(config.prefix, stored, "{written:?}");
        }
    }
}
