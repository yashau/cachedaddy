//! The filtered entry made from a listing's document: stored, renewed when the document is
//! unchanged, and served no fresher than the document or its first held version allows.

use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Class, Digest, Document, Entry, EntryKey, Headers, Plan, Request, Result, Validators,
};
use http::{HeaderValue, header};
use tracing::warn;

use super::{
    ANSWER_FIELDS, FILTERED_AT, FILTERED_HELD, FILTERED_OF, FILTERED_UNTIL, from_ms, unix_ms,
    with_note,
};
use crate::fetch::memory::Cached;
use crate::fetch::{Hot, Inner, coded, once, with_outcome, with_served};
use crate::handler::Response;
use crate::hashing::HashedKey;
use crate::min_age;
use crate::route::Route;

impl Inner {
    /// Stores a filtered document as the entry `key`, with its codings when its document has
    /// them.
    #[expect(clippy::too_many_arguments, reason = "the entry's parts")]
    pub(super) async fn store_filtered(
        &self,
        route: &Route,
        base_plan: &Plan,
        key: &EntryKey,
        document: Document,
        made_from: Digest,
        fetched_at: Option<SystemTime>,
        judgement: &min_age::Judgement,
    ) -> Option<Entry> {
        let now = SystemTime::now();
        let digest = self.document_digest(&document.body).await.ok()?;
        // The same filtered bytes as before keep their `Last-Modified`, so a client asking with
        // `If-Modified-Since` (Composer) gets 304; new ones are modified now, whatever the
        // document's own date, since a version maturing changes them while it stays the same.
        let previous = match self.lookup(&HashedKey::new(key.clone())).await {
            Ok(Some(Cached::Entry(entry))) => Some(Hot::into_entry(entry)),
            _ => None,
        };
        let last_modified = match previous {
            Some(previous) if previous.digest == digest => previous.validators.last_modified,
            _ => Some(httpdate::fmt_http_date(now)),
        };
        // The document's own fields as it was served to the fetcher, but those that describe that
        // answer rather than the document (its length, coding, validators, staleness): the
        // filtered entry has its own.
        let mut headers = Headers::new();
        for (name, value) in document.headers.iter() {
            let answer_only = ANSWER_FIELDS.contains(&name)
                || name.starts_with("cachedaddy-")
                || (name == "vary" && value.trim().eq_ignore_ascii_case("accept-encoding"));
            if !answer_only {
                headers.append(name, value);
            }
        }
        headers.append(FILTERED_OF, made_from.to_string());
        if let Some(at) = fetched_at {
            headers.append(FILTERED_AT, unix_ms(at).to_string());
        }
        if let Some(until) = judgement.until {
            headers.append(FILTERED_UNTIL, unix_ms(until).to_string());
        }
        headers.append(FILTERED_HELD, judgement.held.len().to_string());
        let entry = Entry {
            digest,
            size: document.body.len() as u64,
            headers,
            validators: Validators {
                // The protocol's, for clients that check the bytes against it; else the core's,
                // made of the digest when served.
                etag: route.protocol.written_etag(base_plan, &document.body),
                last_modified,
            },
            fetched_at: now,
            last_used: now,
            group: base_plan.group.clone(),
        };
        if !self
            .commit(route, key, entry.clone(), once(document.body.clone()), None)
            .await
        {
            return None;
        }
        if Self::coded(route, base_plan) {
            self.derive(route, key, &entry, coded::Source::Bytes(document.body))
                .await;
        }
        Some(entry)
    }

    /// The filtered entry, renewed to the document's latest fetch (a revalidation that found it
    /// unchanged): only its fields change.
    pub(super) async fn renew_filtered(
        &self,
        route: &Route,
        key: &EntryKey,
        entry: Entry,
        fetched_at: Option<SystemTime>,
    ) -> Entry {
        let Some(at) = fetched_at else {
            return entry;
        };
        let stamp = unix_ms(at).to_string();
        if entry.headers.get(FILTERED_AT) == Some(stamp.as_str()) {
            return entry;
        }
        let mut headers = Headers::new();
        for (name, value) in entry.headers.iter() {
            if name != FILTERED_AT {
                headers.append(name, value);
            }
        }
        headers.append(FILTERED_AT, stamp);
        let renewed = Entry { headers, ..entry };
        match self.metadata.put_entry(key.clone(), renewed.clone()).await {
            Ok(()) => {
                self.memory.insert(
                    HashedKey::new(key.clone()),
                    Cached::Entry(Hot::new(renewed.clone())),
                );
                renewed
            }
            Err(error) => {
                warn!(cache = %route.name, key = %key.key, %error, "cannot renew a filtered entry");
                renewed
            }
        }
    }

    /// Serves a filtered entry: fresh no longer than its document, nor past its first held
    /// version's maturity.
    #[expect(clippy::too_many_arguments, reason = "the entry and how fresh it is")]
    pub(super) async fn serve_filtered(
        &self,
        route: &Route,
        request: &Request,
        base_plan: &Plan,
        key: &EntryKey,
        entry: &Entry,
        left: Duration,
        warning: Option<HeaderValue>,
        now: SystemTime,
    ) -> Result<Option<Response>> {
        let (pin, _) = self
            .pins
            .pin(Some(&HashedKey::new(key.clone())), Some(entry.digest))
            .await;
        let Some(mut response) = self
            .serve_entry(
                route,
                request,
                base_plan,
                &HashedKey::new(key.clone()),
                (entry, None),
                None,
                pin,
            )
            .await?
        else {
            self.memory.remove(&HashedKey::new(key.clone()));
            return Ok(None);
        };
        let until = entry
            .headers
            .get(FILTERED_UNTIL)
            .and_then(from_ms)
            .map(|until| until.duration_since(now).unwrap_or_default());
        let left = until.map_or(left, |until| until.min(left));
        if matches!(base_plan.class, Class::Mutable { .. }) {
            let freshness = cachedaddy_api::Freshness::Remaining(left);
            let upstream = entry.headers.get("cache-control");
            match route
                .protocol
                .cache_control(base_plan, freshness, upstream)
                .and_then(|value| HeaderValue::from_str(&value).ok())
            {
                Some(value) => {
                    response.headers_mut().insert(header::CACHE_CONTROL, value);
                }
                None => {
                    response.headers_mut().remove(header::CACHE_CONTROL);
                }
            }
        }
        if let Some(warning) = warning {
            response.headers_mut().insert(header::WARNING, warning);
        }
        let held = entry
            .headers
            .get(FILTERED_HELD)
            .and_then(|held| held.parse().ok())
            .unwrap_or(0);
        let response = with_outcome(response, "filtered", None);
        let response = with_served(response, key, Some(entry.fetched_at), None);
        Ok(Some(with_note(response, "filtered", held)))
    }
}
