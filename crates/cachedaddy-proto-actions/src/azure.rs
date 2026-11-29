//! The part of Azure Blob Storage's REST API the clients upload with, on the cache's signed
//! upload URL: the toolkit's v2 save always uploads through Azure's SDK (`Put Blob` up to
//! 128 MiB, else `Put Block` and `Put Block List`), as `BuildKit`'s go-actions-cache does
//! (`Put Block`, `Put Block List`). Answers are Azure's: `201 Created` with `ETag`,
//! `Last-Modified` and `x-ms-request-id` (go-actions-cache fails now and then without the
//! request id), errors as Azure's XML.

use std::fmt::Write as _;

use cachedaddy_api::{Document, Headers};
use sha2::{Digest as _, Sha256};

/// The service version the answers name.
const VERSION: &str = "2025-01-05";

/// The block ids a `Put Block List` body names, in order, from its `<Latest>`, `<Committed>`
/// and `<Uncommitted>` elements (Azure's three ways to name one; the cache keeps no committed
/// blocks of an earlier upload, so all three mean the block uploaded under that id).
///
/// # Errors
///
/// If the body is not a block list.
pub(crate) fn block_list(body: &[u8]) -> Result<Vec<String>, String> {
    let text = std::str::from_utf8(body).map_err(|_| "the block list is not UTF-8".to_owned())?;
    let start = text
        .find("<BlockList>")
        .ok_or_else(|| "the body is not a block list".to_owned())?;
    let end = text
        .rfind("</BlockList>")
        .ok_or_else(|| "the block list is not closed".to_owned())?;
    let mut rest = &text[start + "<BlockList>".len()..end];
    let mut blocks = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Ok(blocks);
        }
        let tag = ["Latest", "Committed", "Uncommitted"]
            .into_iter()
            .find(|tag| rest.starts_with(&format!("<{tag}>")))
            .ok_or_else(|| "the block list holds something other than block ids".to_owned())?;
        let open = tag.len() + 2;
        let close = format!("</{tag}>");
        let length = rest[open..]
            .find(&close)
            .ok_or_else(|| format!("a <{tag}> is not closed"))?;
        let id = unescape(rest[open..open + length].trim());
        if id.is_empty() {
            return Err("a block id is empty".to_owned());
        }
        blocks.push(id);
        rest = &rest[open + length + close.len()..];
    }
}

/// XML's five predefined entities, the only escapes a base64 block id could carry.
fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// A request id for an answer: unique to what the request named, shaped like Azure's.
fn request_id(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let hex = digest[..16].iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// The `201 Created` of a stored blob, block or block list.
pub(crate) fn created(seed: &str, date: &str) -> Document {
    let mut headers = Headers::new();
    headers.append(
        "etag",
        format!("\"0x{}\"", request_id(seed)[..8].to_uppercase()),
    );
    headers.append("last-modified", date);
    headers.append("date", date);
    headers.append("x-ms-request-id", request_id(seed));
    headers.append("x-ms-version", VERSION);
    headers.append("x-ms-request-server-encrypted", "true");
    Document {
        headers,
        body: cachedaddy_api::Bytes::new(),
    }
}

/// An Azure error answer.
pub(crate) fn error(code: &str, message: &str, seed: &str) -> Document {
    let mut headers = Headers::new();
    headers.append("content-type", "application/xml");
    headers.append("x-ms-error-code", code);
    headers.append("x-ms-request-id", request_id(seed));
    headers.append("x-ms-version", VERSION);
    let message = message
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    Document {
        headers,
        body: format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><Error><Code>{code}</Code><Message>{message}</Message></Error>"
        )
        .into(),
    }
}

/// Azure's error code for a status the core answered with.
pub(crate) const fn code_of(status: u16) -> &'static str {
    match status {
        400 => "InvalidInput",
        401 | 403 => "AuthenticationFailed",
        404 => "BlobNotFound",
        405 => "UnsupportedHttpVerb",
        413 => "RequestBodyTooLarge",
        416 => "InvalidRange",
        503 => "ServerBusy",
        _ => "InternalError",
    }
}

#[cfg(test)]
mod tests {
    use super::{block_list, request_id};

    #[test]
    fn a_block_list_names_its_blocks_in_order() {
        let body = br#"<?xml version="1.0" encoding="utf-8"?>
<BlockList>
  <Latest>AAAAAA==</Latest>
  <Uncommitted>AQAAAA==</Uncommitted>
  <Committed>AZAAAA==</Committed>
  <Latest>AAAAAA==</Latest>
</BlockList>"#;
        assert_eq!(
            block_list(body).unwrap(),
            ["AAAAAA==", "AQAAAA==", "AZAAAA==", "AAAAAA=="]
        );
        // As the Go SDK writes it, on one line and with an escaped `+`-free id.
        assert_eq!(
            block_list(b"<BlockList><Latest>a&amp;b</Latest></BlockList>").unwrap(),
            ["a&b"]
        );
        assert_eq!(
            block_list(b"<BlockList></BlockList>").unwrap(),
            Vec::<String>::new()
        );
        for bad in [
            &b"not xml"[..],
            b"<BlockList><Latest>x</Latest>",
            b"<BlockList><Other>x</Other></BlockList>",
            b"<BlockList><Latest>x</BlockList>",
            b"<BlockList><Latest></Latest></BlockList>",
            b"\xff",
        ] {
            assert!(block_list(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn request_ids_look_like_azures() {
        let id = request_id("x");
        assert_eq!(id.len(), 36);
        assert_eq!(id.matches('-').count(), 4);
        assert_ne!(id, request_id("y"));
    }
}
