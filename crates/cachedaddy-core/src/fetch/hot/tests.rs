//! The head a hot entry's hits share: what each kind of hit sends, and that no hit changes it.

use std::sync::Arc;
use std::time::SystemTime;

use cachedaddy_api::{
    CacheKey, Class, Digest, Entry, Freshness, Headers, Plan, Protocol, Request, Result, Validators,
};
use http::HeaderMap;

use super::{Hot, hit_headers};

const STALE: &str = "110 - \"Response is Stale\"";

fn entry() -> Entry {
    let mut headers = Headers::new();
    headers.append("content-type", "text/plain");
    headers.append("cache-control", "public, max-age=300");
    headers.append("x-kept", "a");
    Entry {
        digest: Digest::from_bytes([7; 32]),
        size: 11,
        headers,
        validators: Validators {
            etag: Some("\"e\"".to_owned()),
            last_modified: Some("Tue, 01 Dec 2026 00:00:00 GMT".to_owned()),
        },
        fetched_at: SystemTime::now(),
        last_used: SystemTime::now(),
        group: None,
    }
}

fn plan() -> Plan {
    Plan {
        key: CacheKey::new("/x"),
        class: Class::Immutable,
        upstreams: Vec::new(),
        expected_digest: None,
        rewrite: false,
        group: None,
        fresh_after: Vec::new(),
        stats_type: None,
    }
}

fn fields(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
        .collect()
}

fn listed(fields: &[(&str, &str)]) -> Vec<(String, String)> {
    fields
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

#[test]
fn every_hit_sends_the_fields_it_always_did_whatever_the_hits_before_it() {
    let route = crate::tests::route("c", &[], "/");
    let hot = Hot::new(entry());
    let plain = |warning| {
        fields(&hit_headers(
            &route,
            &plan(),
            &hot,
            hot.head(false),
            warning,
        ))
    };
    let full = listed(&[
        ("content-type", "text/plain"),
        ("x-kept", "a"),
        ("cache-control", "public, max-age=31536000, immutable"),
        ("etag", "\"e\""),
        ("last-modified", "Tue, 01 Dec 2026 00:00:00 GMT"),
        ("accept-ranges", "bytes"),
        ("content-length", "11"),
        ("cache-status", "cachedaddy; hit"),
    ]);
    assert_eq!(plain(None), full);
    // A stale hit's warning goes before the length, once (the router sets its `Cache-Status`).
    let mut stale = full.clone();
    let length = stale.remove(6);
    stale.push(("warning".to_owned(), STALE.to_owned()));
    stale.push(length);
    assert_eq!(plain(Some(STALE)), stale);
    // Neither changed the head the next hit is made from.
    assert_eq!(plain(None), full);

    // A plan that rewrites the entry serves the digest's ETag, from a head of its own.
    let mut rewritten = plan();
    rewritten.rewrite = true;
    let made = fields(&hit_headers(&route, &rewritten, &hot, hot.head(true), None));
    let etag = &made.iter().find(|(name, _)| name == "etag").unwrap().1;
    assert!(etag.starts_with("\"sha256-0707"), "{made:?}");
    assert_eq!(plain(None), full);
}

/// Serves no `Cache-Control` at all.
#[derive(Debug)]
struct Uncached;

impl Protocol for Uncached {
    fn classify(&self, _: &Request) -> Result<Plan> {
        Ok(plan())
    }

    fn cache_control(&self, _: &Plan, _: Freshness, _: Option<&str>) -> Option<String> {
        None
    }
}

#[test]
fn a_protocol_that_serves_no_cache_control_gets_none_on_a_hit() {
    let mut route = crate::tests::route("c", &[], "/");
    route.protocol = Arc::new(Uncached);
    let hot = Hot::new(entry());
    for warning in [None, Some(STALE)] {
        let made = fields(&hit_headers(
            &route,
            &plan(),
            &hot,
            hot.head(false),
            warning,
        ));
        assert!(
            made.iter().all(|(name, _)| name != "cache-control"),
            "{made:?}"
        );
        assert!(made.contains(&("content-length".to_owned(), "11".to_owned())));
        assert!(made.contains(&("etag".to_owned(), "\"e\"".to_owned())));
    }
}
