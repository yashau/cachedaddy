//! A minimum release age for a Python package index: each file is judged by its own upload time.
//!
//! The simple repository API dates files, not releases: the JSON serialisation (PEP 691) gives
//! each file an `upload-time` (PEP 700); the HTML one gives none. So a JSON page is dated by
//! itself, and an HTML page by the JSON page of the same project, fetched through the cache. A
//! file uploaded less than the age ago is left out of either page, and refused, with its
//! `.metadata` and `.asc`, when asked for directly; the rest of its release stays, so a new wheel
//! added to an old release is held back on its own, as `uv`'s `exclude-newer` judges files.
//! An index that gives no upload times (an HTML-only one) cannot be judged: its pages answer 502.

use std::collections::HashSet;
use std::fmt;

use cachedaddy_api::{Document, Error, Released, Result, rfc3339};
use serde::Deserialize;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;

/// The `Accept` a JSON page is asked for with, to date an HTML one: JSON alone, so an index that
/// has no JSON form answers with HTML (which has no times) rather than another JSON.
pub(crate) const JSON_ACCEPT: &str = "application/vnd.pypi.simple.v1+json";

/// A page's members in order, each value as its JSON text.
struct Members<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for Members<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Ordered<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for Ordered<'a> {
            type Value = Members<'a>;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut members = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    members.push((key, map.next_value::<&'de RawValue>()?));
                }
                Ok(Members(members))
            }
        }
        deserializer.deserialize_map(Ordered(std::marker::PhantomData))
    }
}

/// What a file object says of its upload.
#[derive(Deserialize)]
struct Uploaded {
    filename: String,
    #[serde(default, rename = "upload-time")]
    upload_time: Option<String>,
}

/// A project page: only its files are read.
#[derive(Deserialize)]
struct Page {
    files: Vec<Uploaded>,
}

fn invalid(error: impl fmt::Display) -> Error {
    Error::Invalid(format!("the index's JSON page cannot be read: {error}"))
}

/// Whether a page is JSON: by its `Content-Type`, else by its first byte.
pub(crate) fn is_json(document: &Document) -> bool {
    match document.headers.get("content-type") {
        Some(media) => media.to_ascii_lowercase().contains("json"),
        None => document.body.trim_ascii_start().starts_with(b"{"),
    }
}

/// Each file of a JSON page with its upload time, or unknown.
///
/// # Errors
///
/// [`Error::Invalid`] if the page is not JSON (an index without a JSON form, whose files have no
/// times), or not a project page.
pub(crate) fn upload_times(document: &Document) -> Result<Vec<(String, Released)>> {
    if !is_json(document) {
        return Err(Error::Invalid(
            "the index has no JSON page (PEP 691) to date its files by (PEP 700's `upload-time`)"
                .to_owned(),
        ));
    }
    let page: Page = serde_json::from_slice(&document.body).map_err(invalid)?;
    Ok(page
        .files
        .into_iter()
        .map(|file| {
            let released = file
                .upload_time
                .as_deref()
                .and_then(rfc3339)
                .map_or(Released::Unknown, Released::At);
            (file.filename, released)
        })
        .collect())
}

/// A JSON page without the files in `held`; every other member as written.
pub(crate) fn withhold_json(page: &[u8], held: &[String]) -> Result<Vec<u8>> {
    let held: HashSet<&str> = held.iter().map(String::as_str).collect();
    let text = std::str::from_utf8(page).map_err(invalid)?;
    let top: Members<'_> = serde_json::from_str(text).map_err(invalid)?;
    let mut out = Vec::with_capacity(page.len());
    out.push(b'{');
    for (index, (key, value)) in top.0.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&serde_json::to_vec(key).map_err(invalid)?);
        out.push(b':');
        if key == "files" {
            let files: Vec<&RawValue> = serde_json::from_str(value.get()).map_err(invalid)?;
            out.push(b'[');
            let mut first = true;
            for file in files {
                let uploaded: Uploaded = serde_json::from_str(file.get()).map_err(invalid)?;
                if held.contains(uploaded.filename.as_str()) {
                    continue;
                }
                if !first {
                    out.push(b',');
                }
                first = false;
                out.extend_from_slice(file.get().as_bytes());
            }
            out.push(b']');
        } else {
            out.extend_from_slice(value.get().as_bytes());
        }
    }
    out.push(b'}');
    Ok(out)
}

/// The filename a link names: the last segment of its path, percent-decoded (PEP 503: an
/// anchor's text is its URL's last path component, the filename).
pub(crate) fn link_filename(href: &str) -> String {
    let path = href.split(['#', '?']).next().unwrap_or_default();
    percent_decode(path.rsplit('/').next().unwrap_or_default())
}

/// `%XX` escapes decoded; anything else as written.
pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = bytes
                .get(i + 1..i + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use cachedaddy_api::{Bytes, Document, Error, Headers, Released};

    use super::{link_filename, upload_times, withhold_json};

    fn json_page(body: &str) -> Document {
        let mut headers = Headers::new();
        headers.append("content-type", "application/vnd.pypi.simple.v1+json");
        Document {
            headers,
            body: Bytes::from(body.to_owned()),
        }
    }

    const PAGE: &str = r#"{"meta":{"api-version":"1.4"},"name":"demo","files":[{"filename":"demo-1.0.tar.gz","url":"u1","hashes":{"sha256":"aa"},"upload-time":"2020-01-01T00:00:00.000000Z"},{"filename":"demo-1.1-py3-none-any.whl","url":"u2","hashes":{},"upload-time":"2026-11-29T12:00:00.123456Z","yanked":false},{"filename":"demo-1.2.tar.gz","url":"u3","hashes":{}}],"versions":["1.0","1.1","1.2"]}"#;

    #[test]
    fn each_file_is_dated_by_its_upload_time_or_unknown() {
        let times = upload_times(&json_page(PAGE)).unwrap();
        assert_eq!(
            times[0],
            (
                "demo-1.0.tar.gz".to_owned(),
                Released::At(SystemTime::UNIX_EPOCH + Duration::from_hours(438_288))
            )
        );
        assert!(matches!(times[1].1, Released::At(_)));
        assert_eq!(times[2], ("demo-1.2.tar.gz".to_owned(), Released::Unknown));
        // An HTML page has no times.
        let mut html = json_page("<html></html>");
        html.headers = Headers::new();
        html.headers.append("content-type", "text/html");
        assert!(matches!(upload_times(&html), Err(Error::Invalid(_))));
    }

    #[test]
    fn a_json_page_loses_held_files_and_keeps_everything_else() {
        let out = withhold_json(
            PAGE.as_bytes(),
            &[
                "demo-1.1-py3-none-any.whl".to_owned(),
                "demo-1.2.tar.gz".to_owned(),
            ],
        )
        .unwrap();
        let page: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(page["files"].as_array().unwrap().len(), 1);
        assert_eq!(page["files"][0]["filename"], "demo-1.0.tar.gz");
        assert_eq!(page["versions"], serde_json::json!(["1.0", "1.1", "1.2"]));
        assert_eq!(page["meta"]["api-version"], "1.4");
        // Nothing held: the same document.
        let same: serde_json::Value =
            serde_json::from_slice(&withhold_json(PAGE.as_bytes(), &[]).unwrap()).unwrap();
        assert_eq!(
            same,
            serde_json::from_str::<serde_json::Value>(PAGE).unwrap()
        );
    }

    #[test]
    fn a_links_filename_is_its_last_segment_decoded() {
        assert_eq!(
            link_filename(
                "https://c.example/pypi/files/https/h/aa/-/p/t-1.0%2Bcpu-py3-none-any.whl#sha256=aa"
            ),
            "t-1.0+cpu-py3-none-any.whl"
        );
        assert_eq!(link_filename("../../demo-1.0.tar.gz"), "demo-1.0.tar.gz");
    }
}
