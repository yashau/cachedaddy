//! The referrers API's answer (the docs, *OCI registries*, *Referrers*): an image index listing
//! the manifests whose `subject` is the digest asked about. Every answer is checked before it is
//! stored (an index, each descriptor's media type, digest and size well-formed), and an
//! `artifactType` filter the registry did not apply is applied here, so a client always gets the
//! list it asked for, marked with `OCI-Filters-Applied` as the specification says.

use cachedaddy_api::{Bytes, Document, Error, Headers, Request, Result};
use serde_json::{Map, Value};

use crate::{INDEX, path, query_param};

/// The field a registry names the filters it applied in.
pub(crate) const FILTERS_FIELD: &str = "oci-filters-applied";

/// The filter's name, in that field.
const ARTIFACT_TYPE: &str = "artifactType";

/// The `artifactType` filter a referrers request names, checked as a media type.
///
/// # Errors
///
/// [`Error::Invalid`] for a value that is not a media type.
pub(crate) fn filter(query: Option<&str>) -> Result<Option<String>> {
    match query_param(query, ARTIFACT_TYPE) {
        Some(kind) if is_media_type(&kind) => Ok(Some(kind)),
        Some(kind) => Err(Error::Invalid(format!(
            "not a media type: artifactType={kind:?}"
        ))),
        None => Ok(None),
    }
}

/// Whether `text` is a media type without parameters, `type/subtype`, each an RFC 6838
/// restricted name: a letter or digit, then up to 126 of letters, digits and `!#$&-^_.+`.
pub(crate) fn is_media_type(text: &str) -> bool {
    let name = |part: &str| {
        let bytes = part.as_bytes();
        !bytes.is_empty()
            && bytes.len() <= 127
            && bytes[0].is_ascii_alphanumeric()
            && bytes.iter().all(|&b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#' | b'$' | b'&' | b'-' | b'^' | b'_' | b'.' | b'+'
                    )
            })
    };
    text.split_once('/')
        .is_some_and(|(kind, subtype)| name(kind) && name(subtype))
}

/// Why an answer is not a referrers list.
fn invalid(why: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("the referrers answer is not an image index: {why}"))
}

/// Checks one descriptor of the list: its media type, digest and size, and the optional
/// `artifactType` and `annotations`.
fn check_descriptor(at: usize, descriptor: &Value) -> Result<()> {
    let descriptor = descriptor
        .as_object()
        .ok_or_else(|| invalid(format!("manifests[{at}] is not an object")))?;
    let text = |field: &str| descriptor.get(field).and_then(Value::as_str);
    if !text("mediaType").is_some_and(is_media_type) {
        return Err(invalid(format!("manifests[{at}] has no valid mediaType")));
    }
    if !text("digest").is_some_and(path::is_digest) {
        return Err(invalid(format!("manifests[{at}] has no valid digest")));
    }
    // A size is a non-negative 64-bit integer that fits a signed one, as the image
    // specification's descriptor says.
    if descriptor
        .get("size")
        .and_then(Value::as_i64)
        .is_none_or(i64::is_negative)
    {
        return Err(invalid(format!("manifests[{at}] has no valid size")));
    }
    if let Some(kind) = descriptor.get("artifactType")
        && !kind.as_str().is_some_and(is_media_type)
    {
        return Err(invalid(format!(
            "manifests[{at}] has an invalid artifactType"
        )));
    }
    if let Some(annotations) = descriptor.get("annotations")
        && !annotations
            .as_object()
            .is_some_and(|map| map.values().all(Value::is_string))
    {
        return Err(invalid(format!(
            "manifests[{at}] has annotations that are not strings"
        )));
    }
    Ok(())
}

/// Reads and checks a referrers answer: an image index by its `Content-Type`, schema version 2,
/// its `mediaType` (when present) the index's, and every descriptor well-formed.
fn read(document: &Document) -> Result<Map<String, Value>> {
    let media = document.headers.get("content-type").map(|value| {
        value
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    });
    if media.as_deref() != Some(INDEX) {
        return Err(invalid(format!("its content type is {media:?}")));
    }
    let index: Map<String, Value> = serde_json::from_slice(&document.body).map_err(invalid)?;
    if index.get("schemaVersion").and_then(Value::as_u64) != Some(2) {
        return Err(invalid("schemaVersion is not 2"));
    }
    if let Some(media) = index.get("mediaType")
        && media.as_str() != Some(INDEX)
    {
        return Err(invalid(format!("its mediaType is {media}")));
    }
    let manifests = index
        .get("manifests")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("it has no manifests list"))?;
    for (at, descriptor) in manifests.iter().enumerate() {
        check_descriptor(at, descriptor)?;
    }
    Ok(index)
}

/// Whether the registry says it applied the `artifactType` filter.
fn applied(headers: &Headers) -> bool {
    headers.get(FILTERS_FIELD).is_some_and(|filters| {
        filters
            .split(',')
            .any(|filter| filter.trim().eq_ignore_ascii_case(ARTIFACT_TYPE))
    })
}

/// The answer as it is stored and served: checked, filtered by the request's `artifactType` when
/// the registry did not filter it, typed as an image index. The registry's bytes are kept when
/// nothing is filtered out.
///
/// # Errors
///
/// [`Error::Invalid`] for an answer that is not a well-formed referrers list.
pub(crate) fn rewrite(request: &Request, document: Document) -> Result<Document> {
    let mut index = read(&document)?;
    let wanted = filter(request.query.as_deref())?;
    let body = match &wanted {
        Some(kind) if !applied(&document.headers) => {
            let manifests = index
                .get_mut("manifests")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| invalid("it has no manifests list"))?;
            let before = manifests.len();
            manifests.retain(|descriptor| {
                descriptor.get("artifactType").and_then(Value::as_str) == Some(kind)
            });
            if manifests.len() == before {
                document.body
            } else {
                Bytes::from(
                    serde_json::to_vec(&index).map_err(|error| Error::Other(Box::new(error)))?,
                )
            }
        }
        _ => document.body,
    };
    let mut headers = Headers::new();
    headers.append("content-type", INDEX);
    if wanted.is_some() {
        headers.append(FILTERS_FIELD, ARTIFACT_TYPE);
    }
    for (name, value) in document.headers.iter() {
        if name != "content-type" && name != FILTERS_FIELD {
            headers.append(name, value);
        }
    }
    Ok(Document { headers, body })
}

#[cfg(test)]
mod tests;
