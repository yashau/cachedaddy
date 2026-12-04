//! A page of a repository's file listing (`/api/<kind>s/<repo>/tree/<rev>`), as the cache
//! serves it: every entry's `xetHash` dropped, and the `Link` to the next page pointed at the
//! cache.
//!
//! `huggingface_hub` downloads a file whose listing entry names a Xet hash straight from the Xet
//! storage service, with a token it asks the endpoint for, and never through the endpoint
//! (`snapshot_download` keeps the listing and skips the file's `HEAD`): without the hash, every
//! file is fetched with a plain `GET` of its `resolve` URL, which the cache serves. Nothing else
//! of an entry changes; its `lfs.oid` (the SHA-256 the cache verifies a file by) stays.

use serde_json::Value;

/// The listing's entries without their `xetHash`, as JSON; an error for a document that is not
/// a JSON array.
pub(crate) fn without_xet(body: &[u8]) -> Result<Vec<u8>, String> {
    let mut entries: Vec<Value> =
        serde_json::from_slice(body).map_err(|e| format!("not a JSON array: {e}"))?;
    for entry in &mut entries {
        if let Value::Object(fields) = entry {
            fields.remove("xetHash");
        }
    }
    serde_json::to_vec(&entries).map_err(|e| e.to_string())
}

/// A `Link` field with every target on `upstream` (the Hub's URL, no trailing `/`) moved to
/// `base`, the cache's URL as the client reached it: the next page's `<...>; rel="next"`. A
/// target anywhere else is left alone.
pub(crate) fn link(value: &str, upstream: &str, base: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..=open]);
        rest = &rest[open + 1..];
        let target_end = rest.find('>').unwrap_or(rest.len());
        let target = &rest[..target_end];
        match target.strip_prefix(upstream) {
            Some(path) if path.is_empty() || path.starts_with(['/', '?']) => {
                out.push_str(base);
                out.push_str(path);
            }
            _ => out.push_str(target),
        }
        rest = &rest[target_end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::{link, without_xet};

    #[test]
    fn xet_hashes_are_dropped_and_everything_else_kept() {
        let page = br#"[{"type":"directory","oid":"ffe7","size":0,"path":"onnx"},{"type":"file","oid":"d49e","size":90868376,"lfs":{"oid":"53aa","size":90868376,"pointerSize":133},"xetHash":"789f","path":"model.safetensors"},{"type":"file","oid":"72b9","size":612,"path":"config.json"}]"#;
        let served: serde_json::Value =
            serde_json::from_slice(&without_xet(page).unwrap()).unwrap();
        let mut expected: serde_json::Value = serde_json::from_slice(page).unwrap();
        expected[1].as_object_mut().unwrap().remove("xetHash");
        assert_eq!(served, expected);
        assert_eq!(served[1]["lfs"]["oid"], "53aa");
        assert_eq!(without_xet(b"[]").unwrap(), b"[]");
        for bad in [&b"{}"[..], b"not json", b""] {
            assert!(without_xet(bad).is_err());
        }
    }

    #[test]
    fn the_next_page_names_the_cache() {
        let hub = "https://huggingface.co";
        let base = "https://cache.example.org/hf";
        assert_eq!(
            link(
                "<https://huggingface.co/api/datasets/o/n/tree/main?recursive=true&cursor=ZX%3D>; rel=\"next\"",
                hub,
                base
            ),
            "<https://cache.example.org/hf/api/datasets/o/n/tree/main?recursive=true&cursor=ZX%3D>; rel=\"next\""
        );
        // Another host, or a host that only starts like the Hub's, is left alone.
        for value in [
            "<https://elsewhere.example.org/x>; rel=\"next\"",
            "<https://huggingface.co.example.org/x>; rel=\"next\"",
            "no target",
            "<unclosed",
        ] {
            assert_eq!(link(value, hub, base), value);
        }
        assert_eq!(
            link(
                "<https://huggingface.co/a>; rel=\"prev\", <https://huggingface.co/b>; rel=\"next\"",
                hub,
                base
            ),
            "<https://cache.example.org/hf/a>; rel=\"prev\", <https://cache.example.org/hf/b>; rel=\"next\""
        );
    }
}
