//! AWS Signature Version 4 for one request, as Route 53 takes it: HMAC-SHA256 by ring (already
//! in the build), checked against AWS's published test suite (aws-c-auth's
//! `aws-signing-test-suite/v4`).

use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::{digest, hmac};

/// AWS credentials: an access key, and a session token for temporary ones.
#[derive(Clone)]
pub struct Credentials {
    /// The access key id (`AKIA...`, `ASIA...` for temporary keys).
    pub access_key_id: String,
    /// The secret access key.
    pub secret_access_key: String,
    /// The session token of temporary credentials.
    pub session_token: Option<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key_id", &self.access_key_id)
            .finish_non_exhaustive()
    }
}

/// What a signature needs of a request.
#[derive(Debug)]
pub struct Unsigned<'a> {
    /// `GET`, `POST`, ...
    pub method: &'a str,
    /// The path, already percent-encoded as sent.
    pub path: &'a str,
    /// The query parameters, decoded.
    pub query: &'a [(String, String)],
    /// The headers sent, names in any case; `host` among them.
    pub headers: &'a [(String, String)],
    /// The body.
    pub body: &'a [u8],
}

/// The headers to add to the request: `x-amz-date`, `x-amz-security-token` (temporary
/// credentials), `x-amz-content-sha256` (when `sign_body`), and `authorization`.
#[must_use]
pub fn sign(
    credentials: &Credentials,
    region: &str,
    service: &str,
    request: &Unsigned<'_>,
    sign_body: bool,
    time: SystemTime,
) -> Vec<(String, String)> {
    let (amz_date, date) = timestamps(time);
    let payload = hex(digest::digest(&digest::SHA256, request.body).as_ref());
    let mut added = vec![("x-amz-date".to_owned(), amz_date.clone())];
    if let Some(token) = &credentials.session_token {
        added.push(("x-amz-security-token".to_owned(), token.clone()));
    }
    if sign_body {
        added.push(("x-amz-content-sha256".to_owned(), payload.clone()));
    }
    let mut headers: Vec<(String, String)> = request
        .headers
        .iter()
        .chain(&added)
        .map(|(name, value)| (name.to_ascii_lowercase(), trim(value)))
        .collect();
    headers.sort();
    let canonical_headers = headers
        .iter()
        .fold(String::new(), |mut text, (name, value)| {
            text.push_str(name);
            text.push(':');
            text.push_str(value);
            text.push('\n');
            text
        });
    let signed_headers = headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let mut query: Vec<(String, String)> = request
        .query
        .iter()
        .map(|(k, v)| (encode(k), encode(v)))
        .collect();
    query.sort();
    let canonical_query = query
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let canonical = format!(
        "{}\n{}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload}",
        request.method, request.path
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex(digest::digest(&digest::SHA256, canonical.as_bytes()).as_ref())
    );
    let key = signing_key(&credentials.secret_access_key, &date, region, service);
    let signature = hex(hmac::sign(&key, to_sign.as_bytes()).as_ref());
    added.push((
        "authorization".to_owned(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            credentials.access_key_id
        ),
    ));
    added
}

/// The key a day's signatures are made with.
fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> hmac::Key {
    let step = |key: &[u8], data: &str| {
        hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
    };
    let k_date = step(format!("AWS4{secret}").as_bytes(), date);
    let k_region = step(k_date.as_ref(), region);
    let k_service = step(k_region.as_ref(), service);
    let k_signing = step(k_service.as_ref(), "aws4_request");
    hmac::Key::new(hmac::HMAC_SHA256, k_signing.as_ref())
}

/// A header value as signed: surrounding spaces trimmed, inner runs of spaces made one.
fn trim(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Percent-encoding as `SigV4` wants: everything but unreserved characters.
#[must_use]
pub fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, b| {
        let _ = write!(text, "{b:02x}");
        text
    })
}

/// `20150830T123600Z` and `20150830` for `time`, in UTC.
fn timestamps(time: SystemTime) -> (String, String) {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rest = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let date = format!("{year:04}{month:02}{day:02}");
    let stamp = format!(
        "{date}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    );
    (stamp, date)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::{Credentials, Unsigned, sign, signing_key, timestamps};

    /// 2015-08-30T12:36:00Z, the suite's time.
    fn time() -> std::time::SystemTime {
        UNIX_EPOCH + Duration::from_mins(24_015_636)
    }

    fn credentials(token: Option<&str>) -> Credentials {
        Credentials {
            access_key_id: "AKIDEXAMPLE".to_owned(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_owned(),
            session_token: token.map(str::to_owned),
        }
    }

    fn signature(headers: &[(String, String)]) -> String {
        let authorization = &headers
            .iter()
            .find(|(n, _)| n == "authorization")
            .unwrap()
            .1;
        authorization
            .rsplit("Signature=")
            .next()
            .unwrap()
            .to_owned()
    }

    fn host() -> Vec<(String, String)> {
        vec![("Host".to_owned(), "example.amazonaws.com".to_owned())]
    }

    #[test]
    fn the_suite_s_time_formats() {
        assert_eq!(
            timestamps(time()),
            ("20150830T123600Z".to_owned(), "20150830".to_owned())
        );
        // A leap day, and the turn of a year.
        let leap = UNIX_EPOCH + Duration::from_hours(474_780); // 2024-02-29T12:00:00Z
        assert_eq!(timestamps(leap).1, "20240229");
        let new_year = UNIX_EPOCH + Duration::from_secs(1_735_689_599); // 2024-12-31T23:59:59Z
        assert_eq!(timestamps(new_year).0, "20241231T235959Z");
    }

    /// AWS's example of deriving a signing key (Signature Version 4 docs).
    #[test]
    fn the_signing_key_matches_aws_s_example() {
        let key = signing_key(
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "20120215",
            "us-east-1",
            "iam",
        );
        // The key itself is opaque in ring; its MAC of the empty string pins it.
        let tag = aws_lc_rs::hmac::sign(&key, b"");
        let expected_key = [
            0xf4, 0x78, 0x0e, 0x2d, 0x9f, 0x65, 0xfa, 0x89, 0x5f, 0x9c, 0x67, 0xb3, 0x2c, 0xe1,
            0xba, 0xf0, 0xb0, 0xd8, 0xa4, 0x35, 0x05, 0xa0, 0x00, 0xa1, 0xa9, 0xe0, 0x90, 0xd4,
            0x14, 0xdb, 0x40, 0x4d,
        ];
        let expected = aws_lc_rs::hmac::sign(
            &aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, &expected_key),
            b"",
        );
        assert_eq!(tag.as_ref(), expected.as_ref());
    }

    #[test]
    fn get_vanilla() {
        let headers = host();
        let request = Unsigned {
            method: "GET",
            path: "/",
            query: &[],
            headers: &headers,
            body: b"",
        };
        let added = sign(
            &credentials(None),
            "us-east-1",
            "service",
            &request,
            false,
            time(),
        );
        assert_eq!(
            signature(&added),
            "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        assert!(
            added
                .iter()
                .any(|(n, v)| n == "x-amz-date" && v == "20150830T123600Z")
        );
    }

    #[test]
    fn get_vanilla_query_order_key_case() {
        let headers = host();
        let query = [
            ("Param2".to_owned(), "value2".to_owned()),
            ("Param1".to_owned(), "value1".to_owned()),
        ];
        let request = Unsigned {
            method: "GET",
            path: "/",
            query: &query,
            headers: &headers,
            body: b"",
        };
        let added = sign(
            &credentials(None),
            "us-east-1",
            "service",
            &request,
            false,
            time(),
        );
        assert_eq!(
            signature(&added),
            "b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500"
        );
    }

    #[test]
    fn post_x_www_form_urlencoded_signing_the_body() {
        let mut headers = host();
        headers.push((
            "Content-Type".to_owned(),
            "application/x-www-form-urlencoded".to_owned(),
        ));
        headers.push(("Content-Length".to_owned(), "13".to_owned()));
        let request = Unsigned {
            method: "POST",
            path: "/",
            query: &[],
            headers: &headers,
            body: b"Param1=value1",
        };
        let added = sign(
            &credentials(None),
            "us-east-1",
            "service",
            &request,
            true,
            time(),
        );
        assert_eq!(
            signature(&added),
            "d3875051da38690788ef43de4db0d8f280229d82040bfac253562e56c3f20e0b"
        );
    }

    #[test]
    fn get_vanilla_with_session_token() {
        let headers = host();
        let request = Unsigned {
            method: "GET",
            path: "/",
            query: &[],
            headers: &headers,
            body: b"",
        };
        let token = "6e86291e8372ff2a2260956d9b8aae1d763fbf315fa00fa31553b73ebf194267";
        let added = sign(
            &credentials(Some(token)),
            "us-east-1",
            "service",
            &request,
            false,
            time(),
        );
        assert_eq!(
            signature(&added),
            "07ec1639c89043aa0e3e2de82b96708f198cceab042d4a97044c66dd9f74e7f8"
        );
        assert!(
            added
                .iter()
                .any(|(n, v)| n == "x-amz-security-token" && v == token)
        );
    }
}
