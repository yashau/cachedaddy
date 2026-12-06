//! What requests planned from another document ([`super::dependent`]) were resolved to,
//! remembered while that document is the same (the docs, *Client writes and uploads*,
//! *Dependent*): a warm request then costs a lookup of the document's entry and of this map,
//! and never reads the document or asks the protocol again. Without it each request read the
//! document whole and the protocol scanned it: a `PyPI` file at an old proxy's URL read its
//! project's page, several MB for a project with many releases, on every hit.
//!
//! A resolution is the protocol's answer to one request (its method, path, query and base URL)
//! given the document's bytes and stored fields; it is kept with the digest of the bytes it was
//! made from (hashed as they were read; kept only when the document's entry, looked up then, has
//! that digest) and the entry's stored fields and validators, and used only while the entry
//! served for the document still has all three. A request with nothing kept reads the document
//! as before, without looking its entry up first. A document stored in a
//! coding is served decoded, so its entry's digest is not that of the bytes read: its
//! resolutions are never kept. At most [`MAX_RESOLVED`] are kept; one is dropped to make room.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use cachedaddy_api::{Digest, Entry, EntryKey, Headers, Method, Request, Validators};

use super::dependent::Resolution;

/// How many resolutions are kept: one per request URL (an old proxy's file URL, a dist mirror's
/// archive), each a plan of a few hundred bytes.
pub(super) const MAX_RESOLVED: usize = 4096;

/// One request planned from one document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ResolvedKey {
    /// The document's entry.
    dependency: EntryKey,
    method: Method,
    path: String,
    query: Option<String>,
    base_url: String,
}

impl ResolvedKey {
    pub(super) fn new(dependency: &EntryKey, request: &Request) -> Self {
        Self {
            dependency: dependency.clone(),
            method: request.method,
            path: request.path.clone(),
            query: request.query.clone(),
            base_url: request.base_url.clone(),
        }
    }
}

/// A resolution and what it was made from.
#[derive(Debug)]
struct Kept {
    digest: Digest,
    headers: Headers,
    validators: Validators,
    resolution: Resolution,
}

impl Kept {
    /// Whether `entry` is the document this was made from.
    fn made_from(&self, entry: &Entry) -> bool {
        entry.digest == self.digest
            && entry.headers == self.headers
            && entry.validators == self.validators
    }
}

/// The resolutions kept.
#[derive(Debug, Default)]
pub(super) struct Resolved {
    kept: Mutex<HashMap<ResolvedKey, Kept>>,
}

impl Resolved {
    /// What `key` was resolved to from `entry`, if it was.
    pub(super) fn get(&self, key: &ResolvedKey, entry: &Entry) -> Option<Resolution> {
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.get(key)
            .filter(|kept| kept.made_from(entry))
            .map(|kept| kept.resolution.clone())
    }

    /// Whether anything is kept for `key`: if not, the document is read without looking its
    /// entry up first.
    pub(super) fn has(&self, key: &ResolvedKey) -> bool {
        self.kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(key)
    }

    /// Keeps `resolution` of `key`, made from bytes of digest `read`, when `entry` (the
    /// document's entry, looked up once they were read) is the entry of those bytes as served:
    /// not stored in a coding.
    pub(super) fn keep(
        &self,
        key: ResolvedKey,
        read: Digest,
        entry: Option<&Entry>,
        resolution: &Resolution,
    ) {
        let Some(entry) = entry else {
            return;
        };
        if entry.digest != read || entry.headers.get("content-encoding").is_some() {
            return;
        }
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        if kept.len() >= MAX_RESOLVED
            && !kept.contains_key(&key)
            && let Some(any) = kept.keys().next().cloned()
        {
            kept.remove(&any);
        }
        kept.insert(
            key,
            Kept {
                digest: read,
                headers: entry.headers.clone(),
                validators: entry.validators.clone(),
                resolution: resolution.clone(),
            },
        );
    }

    /// How many are kept.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use cachedaddy_api::{
        CacheKey, CacheName, Digest, Entry, EntryKey, Headers, Method, Request, Validators,
    };

    use super::{MAX_RESOLVED, Resolved, ResolvedKey};
    use crate::fetch::dependent::Resolution;

    fn entry(digest: u8, field: &str) -> Entry {
        let mut headers = Headers::new();
        headers.append("x-field", field);
        Entry {
            digest: Digest::from_bytes([digest; 32]),
            size: 1,
            headers,
            validators: Validators::default(),
            fetched_at: SystemTime::UNIX_EPOCH,
            last_used: SystemTime::UNIX_EPOCH,
            group: None,
        }
    }

    fn key(path: &str) -> ResolvedKey {
        let request = Request {
            method: Method::Get,
            path: path.to_owned(),
            query: None,
            headers: Headers::new(),
            base_url: "http://cache.example.org".to_owned(),
            body: bytes::Bytes::new(),
        };
        let dependency = EntryKey {
            cache: CacheName::new("c").unwrap(),
            key: CacheKey::new("/page/"),
        };
        ResolvedKey::new(&dependency, &request)
    }

    #[test]
    fn a_resolution_holds_while_its_document_is_the_same() {
        let resolved = Resolved::default();
        let (a, b) = (entry(1, "a"), entry(2, "a"));
        let path = Resolution::Path("/x".to_owned());
        resolved.keep(key("/f"), a.digest, Some(&a), &path);
        assert!(resolved.has(&key("/f")));
        assert!(matches!(resolved.get(&key("/f"), &a), Some(Resolution::Path(p)) if p == "/x"));
        // Other bytes, other stored fields, another request: none.
        assert!(resolved.get(&key("/f"), &b).is_none());
        assert!(resolved.get(&key("/f"), &entry(1, "b")).is_none());
        assert!(resolved.get(&key("/g"), &a).is_none());
    }

    #[test]
    fn a_resolution_is_kept_only_from_the_entry_read() {
        let resolved = Resolved::default();
        let (a, b) = (entry(1, "a"), entry(2, "a"));
        let path = Resolution::Path("/x".to_owned());
        // The bytes read are not the entry's (it changed meanwhile), it is unknown, or coded.
        resolved.keep(key("/f"), b.digest, Some(&a), &path);
        resolved.keep(key("/f"), a.digest, None, &path);
        let mut coded = a.clone();
        coded.headers.append("content-encoding", "gzip");
        resolved.keep(key("/f"), a.digest, Some(&coded), &path);
        assert_eq!(resolved.len(), 0);
        assert!(!resolved.has(&key("/f")));
    }

    #[test]
    fn at_most_so_many_are_kept() {
        let resolved = Resolved::default();
        let a = entry(1, "a");
        let path = Resolution::Path("/x".to_owned());
        for i in 0..=MAX_RESOLVED {
            resolved.keep(key(&format!("/f{i}")), a.digest, Some(&a), &path);
        }
        assert_eq!(resolved.len(), MAX_RESOLVED);
    }
}
