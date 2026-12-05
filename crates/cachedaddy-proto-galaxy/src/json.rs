//! The JSON documents of a Galaxy server's API: their links pointed at the cache, the API root's
//! versions cut to `v3`, and a version's artefact digest read.
//!
//! Galaxy writes its paging links (`links.first`, `next`, `previous`, `last`) and each object's
//! `href` as paths on its own host (`/api/v3/plugin/...`), and a version's `download_url` as an
//! absolute URL. A client joins a path to its server's URL (`urljoin`), so a link left as
//! Galaxy wrote it would leave a cache served below a path prefix, and a `download_url` would
//! send the client to Galaxy itself.

use cachedaddy_api::{Algorithm, Checksum, Error, Result};
use serde::Deserialize;
use serde_json::Value;

/// Whether a member named `key` holds a link: `href`, a paging link, or any `*_url`
/// (`download_url`, `versions_url`).
fn is_link(key: &str) -> bool {
    matches!(key, "href" | "first" | "previous" | "next" | "last") || key.ends_with("_url")
}

fn invalid(error: impl std::fmt::Display) -> Error {
    Error::Invalid(format!(
        "the Galaxy server's document cannot be read: {error}"
    ))
}

/// `body` written again with each link `relink` maps replaced by what it returns, every other
/// member kept. For the API root (`root`), `available_versions` keeps `v3` alone: the cache
/// serves no other API, so a client asking for roles (`v1`) is told the server lacks it instead
/// of meeting 404s.
///
/// # Errors
///
/// [`Error::Invalid`] if `body` is not JSON.
pub(crate) fn rewrite(
    body: &[u8],
    root: bool,
    relink: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<u8>> {
    let mut value: Value = serde_json::from_slice(body).map_err(invalid)?;
    walk(&mut value, relink);
    if root && let Some(Value::Object(versions)) = value.get_mut("available_versions") {
        versions.retain(|version, _| version == "v3");
    }
    serde_json::to_vec(&value).map_err(invalid)
}

/// Relinks every link below `value`. Its depth is bounded by the parser's recursion limit.
fn walk(value: &mut Value, relink: &dyn Fn(&str) -> Option<String>) {
    match value {
        Value::Object(members) => {
            for (key, member) in members.iter_mut() {
                match member {
                    Value::String(link) if is_link(key) => {
                        if let Some(new) = relink(link) {
                            *link = new;
                        }
                    }
                    _ => walk(member, relink),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                walk(item, relink);
            }
        }
        _ => {}
    }
}

#[derive(Deserialize)]
struct Detail {
    artifact: Artifact,
}

#[derive(Deserialize)]
struct Artifact {
    filename: String,
    sha256: String,
}

/// The SHA-256 a collection version's document names for its artefact `file`: its
/// `artifact.sha256`, when its `artifact.filename` is that file. `None` for a document of
/// another shape or another file.
pub(crate) fn sha256(body: &[u8], file: &str) -> Option<Checksum> {
    let detail: Detail = serde_json::from_slice(body).ok()?;
    if detail.artifact.filename != file || detail.artifact.sha256.len() != 64 {
        return None;
    }
    Checksum::from_hex(&detail.artifact.sha256)
        .filter(|checksum| checksum.algorithm == Algorithm::Sha256)
}
