//! GitHub's releases: a tagged asset verified against the digest its release's JSON names, and
//! the `Link` fields of the REST API's listings pointed at the cache.
//!
//! A tagged asset, `/<owner>/<repo>/releases/download/<tag>/<asset>`, is planned from its
//! release's JSON (`Class::Dependent`), which the cache fetches from the REST API
//! (`GET /repos/<owner>/<repo>/releases/tags/<tag>`) and keeps under
//! `/-/api/repos/<owner>/<repo>/releases/tags/<tag>`: each asset there has a `digest`
//! (`sha256:<hex>`, `null` on assets uploaded before GitHub computed them), which becomes the
//! plan's expected digest. A stored copy of another digest (an asset deleted and uploaded again
//! under its name) is fetched again; an asset with none is stored unverified, as without the
//! JSON. No owner or repository name starts with `-`, so the JSON's path is no asset's.

use cachedaddy_api::Digest;
use serde::Deserialize;

use crate::path;

/// Where the cache keeps a release's JSON, below its prefix.
pub(crate) const JSON_PREFIX: &str = "/-/api/repos/";

/// A tagged release asset's path, in normal form, taken apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Asset<'a> {
    pub(crate) owner: &'a str,
    pub(crate) repo: &'a str,
    /// As it is in the path: one segment, its escapes kept.
    pub(crate) tag: &'a str,
    /// Decoded: the name the release's JSON gives it.
    pub(crate) name: String,
}

impl Asset<'_> {
    /// The path of its release's JSON below the cache's prefix.
    pub(crate) fn json_path(&self) -> String {
        format!(
            "{JSON_PREFIX}{}/{}/releases/tags/{}",
            self.owner, self.repo, self.tag
        )
    }
}

/// `/<owner>/<repo>/releases/download/<tag>/<asset>`, a tag of one segment. A tag holding a `/`
/// spans several segments and is not verified: its JSON's path would need the `%2F` that the
/// normal form refuses.
pub(crate) fn asset(normal: &str) -> Option<Asset<'_>> {
    match path::segments(normal).as_slice() {
        [owner, repo, "releases", "download", tag, name]
            if [owner, repo, tag, name].iter().all(|s| !s.is_empty()) =>
        {
            Some(Asset {
                owner,
                repo,
                tag,
                name: decode(name),
            })
        }
        _ => None,
    }
}

/// A release JSON's path below the cache's prefix: `(owner, repo, tag)`.
pub(crate) fn json(normal: &str) -> Option<(&str, &str, &str)> {
    let rest = normal.strip_prefix(JSON_PREFIX)?;
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        [owner, repo, "releases", "tags", tag]
            if [owner, repo, tag].iter().all(|s| !s.is_empty()) =>
        {
            Some((owner, repo, tag))
        }
        _ => None,
    }
}

/// A segment's escapes decoded (the normal form keeps only valid ones), as UTF-8.
fn decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = segment
                .get(i + 1..i + 3)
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

#[derive(Deserialize)]
struct Release {
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    #[serde(default)]
    digest: Option<String>,
}

/// The SHA-256 a release's JSON names for the asset `name`: none when the JSON lists no such
/// asset, gives it no digest (`null` before GitHub computed them) or one in another algorithm,
/// or cannot be read.
pub(crate) fn digest(json: &[u8], name: &str) -> Option<Digest> {
    let release: Release = serde_json::from_slice(json).ok()?;
    let asset = release
        .assets
        .into_iter()
        .find(|asset| asset.name == name)?;
    asset.digest?.strip_prefix("sha256:")?.parse().ok()
}

/// A `Link` field with each URL that starts with one of `bases` (followed by `/`, `?` or the
/// closing `>`) moved to `cache`: a paginated listing's next and last pages, so a client walks
/// them through the cache.
pub(crate) fn links(value: &str, bases: &[&str], cache: &str) -> String {
    let cache = cache.trim_end_matches('/');
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..=open]);
        rest = &rest[open + 1..];
        let moved = bases.iter().find_map(|base| {
            rest.strip_prefix(base)
                .filter(|tail| tail.starts_with(['/', '?', '>']))
        });
        if let Some(tail) = moved {
            out.push_str(cache);
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::{Asset, asset, decode, digest, json, links};

    #[test]
    fn tagged_assets_are_taken_apart() {
        assert_eq!(
            asset("/cli/cli/releases/download/v2.60.0/gh_2.60.0_linux_amd64.tar.gz"),
            Some(Asset {
                owner: "cli",
                repo: "cli",
                tag: "v2.60.0",
                name: "gh_2.60.0_linux_amd64.tar.gz".to_owned(),
            })
        );
        let spaced = asset("/o/r/releases/download/v%2B1/a%20b%2Bc.zip").unwrap();
        assert_eq!((spaced.tag, spaced.name.as_str()), ("v%2B1", "a b+c.zip"));
        assert_eq!(spaced.json_path(), "/-/api/repos/o/r/releases/tags/v%2B1");
        for other in [
            "/o/r/releases/latest/download/a.zip",
            "/o/r/releases/download/release/v1/a.zip",
            "/o/r/releases/download/v1/",
            "/o/r/releases/download/v1",
            "/o/r/archive/v1.tar.gz",
        ] {
            assert_eq!(asset(other), None, "{other}");
        }
    }

    #[test]
    fn release_json_paths_are_taken_apart() {
        assert_eq!(
            json("/-/api/repos/cli/cli/releases/tags/v2.60.0"),
            Some(("cli", "cli", "v2.60.0"))
        );
        for other in [
            "/-/api/repos/cli/cli/releases/latest",
            "/-/api/repos/cli/cli/releases/tags/",
            "/-/api/repos/cli/releases/tags/v1",
            "/-/api/repos/cli/cli/releases/tags/a/b",
            "/cli/cli/releases/tags/v1",
        ] {
            assert_eq!(json(other), None, "{other}");
        }
    }

    #[test]
    fn escapes_decode() {
        assert_eq!(decode("a%20b%2B%C3%A9"), "a b+\u{e9}");
        assert_eq!(decode("plain.tar.gz"), "plain.tar.gz");
    }

    #[test]
    fn the_digest_of_the_named_asset_is_read() {
        let hex = "31c0befe386fbd8d02e51c19870e04548008a2024d67fd99a4af5680c8d4ad18";
        let json = format!(
            r#"{{"tag_name":"v1","assets":[
                {{"name":"old.tar.gz","digest":null,"size":3}},
                {{"name":"a.tar.gz","digest":"sha256:{hex}","download_count":7}},
                {{"name":"b.tar.gz","digest":"sha512:00"}},
                {{"name":"c.tar.gz"}}
            ]}}"#
        );
        assert_eq!(
            digest(json.as_bytes(), "a.tar.gz").map(|d| d.to_string()),
            Some(hex.to_owned())
        );
        for name in ["old.tar.gz", "b.tar.gz", "c.tar.gz", "missing.tar.gz"] {
            assert_eq!(digest(json.as_bytes(), name), None, "{name}");
        }
        assert_eq!(digest(b"not json", "a.tar.gz"), None);
        assert_eq!(digest(b"{}", "a.tar.gz"), None);
    }

    #[test]
    fn link_urls_on_the_upstream_move_to_the_cache() {
        let value = "<https://api.github.com/repositories/212613049/releases?per_page=2&page=2>; rel=\"next\", <https://api.github.com/repositories/212613049/releases?per_page=2&page=107>; rel=\"last\"";
        assert_eq!(
            links(
                value,
                &["https://api.github.com"],
                "https://cache.example.org/gh-api/"
            ),
            "<https://cache.example.org/gh-api/repositories/212613049/releases?per_page=2&page=2>; rel=\"next\", <https://cache.example.org/gh-api/repositories/212613049/releases?per_page=2&page=107>; rel=\"last\""
        );
        // Another host, or a host that only starts like the upstream's, stays.
        let other = "<https://api.github.com.evil.example/x>; rel=\"next\", <https://example.org/y>; rel=\"last\"";
        assert_eq!(
            links(
                other,
                &["https://api.github.com"],
                "https://cache.example.org"
            ),
            other
        );
    }
}
