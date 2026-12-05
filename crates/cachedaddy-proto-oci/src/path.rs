//! Reading a distribution API path: which registry, which repository, which object. Names,
//! tags and digests are checked against the OCI Distribution Specification's grammar.

use cachedaddy_api::{Digest, Error, Result};

/// What a request below `/v2/<name>/` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Object {
    /// `manifests/<tag>`.
    Tag(String),
    /// `manifests/sha256:<hex>`.
    Manifest(Digest),
    /// `blobs/sha256:<hex>`.
    Blob(Digest),
    /// `tags/list`.
    Tags,
    /// `referrers/sha256:<hex>`.
    Referrers(Digest),
    /// `blobs/uploads/...`: a push.
    Upload,
}

/// A request path, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// `/v2/` or `/v2`: the API version check.
    Ping,
    /// `/v2/<name>/<object>`, the name still as the client spelled it (registry prefix and all).
    Object {
        /// The path segments of the name.
        name: Vec<String>,
        /// What it asks for.
        object: Object,
    },
}

/// Decodes a path segment's percent-escapes; `None` for a broken one or anything not text.
fn decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Whether `component` is one path component of a repository name:
/// `[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*`.
pub(crate) fn name_component(component: &str) -> bool {
    let bytes = component.as_bytes();
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if bytes.is_empty() || !alnum(bytes[0]) || !alnum(bytes[bytes.len() - 1]) {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        if alnum(bytes[i]) {
            i += 1;
            continue;
        }
        // A separator run: `.`, `_`, `__` or one or more `-`, then an alphanumeric.
        let start = i;
        while i < bytes.len() && !alnum(bytes[i]) {
            i += 1;
        }
        let run = &component[start..i];
        let valid = matches!(run, "." | "_" | "__") || run.bytes().all(|b| b == b'-');
        if !valid {
            return false;
        }
    }
    true
}

/// Whether `tag` is a tag: `[a-zA-Z0-9_][a-zA-Z0-9._-]{0,127}`.
pub(crate) fn is_tag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    !bytes.is_empty()
        && bytes.len() <= 128
        && word(bytes[0])
        && bytes[1..]
            .iter()
            .all(|&b| word(b) || b == b'.' || b == b'-')
}

/// The algorithm and encoded part of a digest in the grammar,
/// `[a-z0-9]+([+._-][a-z0-9]+)*:[a-zA-Z0-9=_-]+`.
fn digest_parts(text: &str) -> Option<(&str, &str)> {
    let (algorithm, encoded) = text.split_once(':')?;
    let algorithm_ok = !algorithm.is_empty()
        && algorithm.split(['+', '.', '_', '-']).all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        });
    let encoded_ok = !encoded.is_empty()
        && encoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'=' | b'_' | b'-'));
    (algorithm_ok && encoded_ok).then_some((algorithm, encoded))
}

/// Whether `text` is a well-formed digest of a descriptor: the grammar's, and for the two
/// algorithms the image specification registers, `sha256` and `sha512`, 64 or 128 lowercase hex
/// digits.
pub(crate) fn is_digest(text: &str) -> bool {
    let lower_hex = |encoded: &str, len: usize| {
        encoded.len() == len
            && encoded
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    match digest_parts(text) {
        Some(("sha256", encoded)) => lower_hex(encoded, 64),
        Some(("sha512", encoded)) => lower_hex(encoded, 128),
        Some(_) => true,
        None => false,
    }
}

/// Reads a digest: `sha256:` and 64 lowercase hex digits. A digest of another algorithm the
/// grammar allows (`sha512:...`) is refused as unsupported, since only SHA-256 is verified;
/// anything else is not a digest.
pub(crate) fn digest(text: &str) -> Result<Digest> {
    let Some((algorithm, encoded)) = digest_parts(text) else {
        return Err(Error::Invalid(format!("not a digest: {text:?}")));
    };
    if algorithm != "sha256" {
        return Err(Error::Invalid(format!(
            "unsupported digest algorithm {algorithm:?}: this cache verifies sha256 only"
        )));
    }
    if encoded.len() != 64
        || !encoded
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(Error::Invalid(format!(
            "not a sha256 digest (64 lowercase hex digits): {text:?}"
        )));
    }
    encoded.parse()
}

/// Reads a request path below the cache's prefix. `Ok(None)` for a path outside the API.
///
/// # Errors
///
/// [`Error::Invalid`] for a malformed name, tag or digest; [`Error::Unsupported`] for a push
/// path.
pub(crate) fn parse(path: &str) -> Result<Option<Target>> {
    let Some(rest) = path.strip_prefix("/v2") else {
        return Ok(None);
    };
    if rest.is_empty() || rest == "/" {
        return Ok(Some(Target::Ping));
    }
    let Some(rest) = rest.strip_prefix('/') else {
        return Ok(None);
    };
    let segments: Vec<String> = rest
        .split('/')
        .map(decode)
        .collect::<Option<_>>()
        .ok_or_else(|| Error::Invalid(format!("a malformed path: {path:?}")))?;
    let n = segments.len();
    let seg = |i: usize| segments[i].as_str();
    // The object is in the last two segments (`manifests/<ref>`, `tags/list`); a push names
    // `blobs/uploads/` and more. Everything before is the name.
    let (object, name_len) = if (n >= 3 && seg(n - 3) == "blobs" && seg(n - 2) == "uploads")
        || (n >= 2 && seg(n - 2) == "blobs" && seg(n - 1) == "uploads")
    {
        (Object::Upload, 0)
    } else if n >= 3 {
        match (seg(n - 2), seg(n - 1)) {
            ("manifests", reference) if reference.contains(':') => {
                (Object::Manifest(digest(reference)?), n - 2)
            }
            ("manifests", tag) if is_tag(tag) => (Object::Tag(tag.to_owned()), n - 2),
            ("manifests", tag) => {
                return Err(Error::Invalid(format!("not a tag or digest: {tag:?}")));
            }
            ("blobs", reference) => (Object::Blob(digest(reference)?), n - 2),
            ("tags", "list") => (Object::Tags, n - 2),
            ("referrers", reference) => (Object::Referrers(digest(reference)?), n - 2),
            _ => return Ok(None),
        }
    } else {
        return Ok(None);
    };
    if object == Object::Upload {
        return Err(Error::Unsupported(
            "this registry is a read-only pull-through cache: pushes are refused".to_owned(),
        ));
    }
    Ok(Some(Target::Object {
        name: segments[..name_len].to_vec(),
        object,
    }))
}

#[cfg(test)]
mod tests {
    use super::{Object, Target, digest, is_tag, name_component, parse};

    const HEX: &str = "a3ed95caeb02ffe68cdd9fd84406680ae93d633cb16422d00e8a7c22955b46d4";

    #[test]
    fn name_components_follow_the_grammar() {
        for good in [
            "alpine", "a", "my-app", "my--app", "a.b", "a_b", "a__b", "x9",
        ] {
            assert!(name_component(good), "{good:?}");
        }
        for bad in [
            "", "Alpine", "-a", "a-", "a..b", "a___b", "a.-b", "a b", "_a", "a:b",
        ] {
            assert!(!name_component(bad), "{bad:?}");
        }
    }

    #[test]
    fn tags_follow_the_grammar() {
        assert!(is_tag("3.20"));
        assert!(is_tag("_x"));
        assert!(is_tag(&"a".repeat(128)));
        assert!(!is_tag(&"a".repeat(129)));
        assert!(!is_tag(".x"));
        assert!(!is_tag("-x"));
        assert!(!is_tag("a:b"));
        assert!(!is_tag(""));
    }

    #[test]
    fn digests_are_sha256_in_lowercase() {
        assert_eq!(digest(&format!("sha256:{HEX}")).unwrap().to_string(), HEX);
        let message = |text: &str| digest(text).unwrap_err().to_string();
        assert!(message(&format!("sha512:{HEX}{HEX}")).contains("unsupported"));
        assert!(message(&format!("sha256:{}", HEX.to_uppercase())).contains("lowercase"));
        assert!(message("sha256:abc").contains("lowercase"));
        assert!(message("sha256").contains("not a digest"));
        assert!(message(":abc").contains("not a digest"));
        assert!(message("SHA256:abc").contains("not a digest"));
    }

    #[test]
    fn descriptor_digests_follow_the_grammar() {
        let sha512 = format!("sha512:{HEX}{HEX}");
        for good in [
            format!("sha256:{HEX}"),
            sha512,
            "multihash+base58:QmRZxt2b1FVZPNqd8hsiykDL3TdBDeTSPX9Kv46HmX4Gx8".to_owned(),
            "sha256+b64u:LCa0a2j_xo_5m0U8HTBBNBNCLXBkg7-g-YpeiGJm564".to_owned(),
        ] {
            assert!(super::is_digest(&good), "{good}");
        }
        for bad in [
            "sha256:abc".to_owned(),
            format!("sha256:{}", HEX.to_uppercase()),
            format!("sha512:{HEX}"),
            "sha256".to_owned(),
            ":abc".to_owned(),
            "SHA256:abc".to_owned(),
            "sha256:a b".to_owned(),
            String::new(),
        ] {
            assert!(!super::is_digest(&bad), "{bad}");
        }
    }

    #[test]
    fn paths_name_an_object() {
        let object = |path: &str| match parse(path).unwrap() {
            Some(Target::Object { name, object }) => (name.join("/"), object),
            other => panic!("{path}: {other:?}"),
        };
        assert_eq!(parse("/v2/").unwrap(), Some(Target::Ping));
        assert_eq!(parse("/v2").unwrap(), Some(Target::Ping));
        assert_eq!(
            object("/v2/library/alpine/manifests/3.20"),
            ("library/alpine".to_owned(), Object::Tag("3.20".to_owned()))
        );
        assert_eq!(
            object(&format!(
                "/v2/docker.io/library/alpine/manifests/sha256:{HEX}"
            )),
            (
                "docker.io/library/alpine".to_owned(),
                Object::Manifest(HEX.parse().unwrap())
            )
        );
        assert_eq!(
            object(&format!("/v2/a/blobs/sha256%3A{HEX}")),
            ("a".to_owned(), Object::Blob(HEX.parse().unwrap()))
        );
        assert_eq!(
            object("/v2/a/b/tags/list"),
            ("a/b".to_owned(), Object::Tags)
        );
        assert_eq!(
            object(&format!("/v2/a/referrers/sha256:{HEX}")),
            ("a".to_owned(), Object::Referrers(HEX.parse().unwrap()))
        );
        // A repository may itself have a component called `manifests`.
        assert_eq!(
            object("/v2/x/manifests/y/manifests/latest"),
            ("x/manifests/y".to_owned(), Object::Tag("latest".to_owned()))
        );
        for outside in [
            "/",
            "/v1/x",
            "/v2x",
            "/v2/_catalog",
            "/v2/a/manifests",
            "/v2/a/other/x",
        ] {
            assert_eq!(parse(outside).unwrap(), None, "{outside}");
        }
        for bad in [
            "/v2/a/manifests/.x",
            "/v2/a/blobs/latest",
            "/v2/a/manifests/sha256:abc",
            "/v2/a/blobs/%zz",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        for push in [
            "/v2/a/blobs/uploads/",
            "/v2/a/blobs/uploads/0f3c-1",
            "/v2/a/b/blobs/uploads",
        ] {
            assert!(
                matches!(parse(push), Err(cachedaddy_api::Error::Unsupported(_))),
                "{push}"
            );
        }
    }
}
