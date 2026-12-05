//! Listings: the document one is read from, served without its held and denied versions from
//! a filtered entry that is fresh or derived now, and judged without filtering in report
//! mode.

use std::sync::{Arc, PoisonError};
use std::time::{Duration, SystemTime};

use cachedaddy_api::{CacheKey, Class, Entry, EntryKey, Error, Listing, Plan, Request, Result};
use http::{StatusCode, header};
use tracing::{info, warn};

use super::{
    FILTERED_AT, FILTERED_OF, FILTERED_UNTIL, Judged, MAX_REPORTED, Read, Reported, bad_times,
    base_left, cacheable, entry_key, from_ms, own_request, package_of, source_request, unix_ms,
    with_note,
};
use crate::deny::DenyList;
use crate::fetch::memory::Cached;
use crate::fetch::{Hot, Inner, Lookup, plain, with_outcome};
use crate::handler::Response;
use crate::hashing::HashedKey;
use crate::min_age::{self, Mode, Policy};
use crate::route::Route;

impl Inner {
    /// The document a listing is read from, and its plan.
    fn listing_base(
        route: &Route,
        request: &Request,
        plan: &Plan,
        listing: &Listing,
    ) -> Result<(Request, Plan)> {
        let Some(source) = &listing.source else {
            return Ok((own_request(request), plan.clone()));
        };
        let base = source_request(request, source);
        let base_plan = route.protocol.classify(&base)?;
        cacheable(&base, &base_plan)?;
        Ok((base, base_plan))
    }

    /// Serves a listing without its held and denied versions (or, for the minimum release age in
    /// report mode, as the denylist alone leaves it).
    #[expect(
        clippy::too_many_arguments,
        reason = "the request, its listing and both policies"
    )]
    pub(super) async fn listing(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        plan: &Plan,
        policy: Option<&Policy>,
        listing: &Listing,
        mut age: Option<Duration>,
        deny: Option<&DenyList>,
    ) -> Result<Judged> {
        let (base, base_plan) = Self::listing_base(route, request, plan, listing)?;
        let base_key = entry_key(route, &base_plan, &base.base_url);
        let view = if listing.view.is_empty() {
            String::new()
        } else {
            format!("#view={}", listing.view)
        };
        let held_by = |age: Option<Duration>| {
            let age = age.map_or_else(String::new, |age| format!("#min_age={}ms", age.as_millis()));
            let deny = deny.map_or_else(String::new, |deny| format!("#deny={}", deny.tag()));
            EntryKey {
                cache: route.name.clone(),
                key: CacheKey::new(format!("{}{age}{deny}{view}", base_key.key)),
            }
        };
        if let (Some(policy), Some(reported)) = (policy, age)
            && policy.mode() == Mode::Report
        {
            let key = EntryKey {
                cache: route.name.clone(),
                key: CacheKey::new(format!(
                    "{}#min_age={}ms{view}",
                    base_key.key,
                    reported.as_millis()
                )),
            };
            self.report_listing(route, &base, &base_plan, &base_key, &key, listing, policy)
                .await?;
            // Reported only; the denylist is always enforced.
            if deny.is_none() {
                return Ok(Judged::Serve(None));
            }
            age = None;
        }
        let key = held_by(age);
        let now = SystemTime::now();
        // Warm: the document is fresh and the filtered entry was made from this fetch of it.
        if let Some((entry, base_entry)) = self
            .filtered_fresh(&base_plan, &base_key, &key, now)
            .await?
        {
            let left = base_left(&base_plan, base_entry.fetched_at, now);
            if let Some(response) = self
                .serve_filtered(route, request, &base_plan, &key, &entry, left, None, now)
                .await?
            {
                return Ok(Judged::Answer(Box::new(response)));
            }
        }
        // One derivation per filtered entry at a time; those waiting find its result.
        let lock = {
            let mut deriving = self
                .aged
                .deriving
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Arc::clone(deriving.entry(key.clone()).or_default())
        };
        let guard = lock.lock().await;
        let answer = self
            .derive_listing(
                route,
                request,
                &base,
                &base_plan,
                &key,
                listing,
                (age, deny, policy),
            )
            .await;
        drop(guard);
        {
            let mut deriving = self
                .aged
                .deriving
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if deriving
                .get(&key)
                .is_some_and(|l| Arc::strong_count(l) <= 2)
            {
                deriving.remove(&key);
            }
        }
        answer.map(|answer| Judged::Answer(Box::new(answer)))
    }

    /// The filtered entry and the document's, when the document is fresh, the filtered entry was
    /// made from that very fetch of it, and nothing held has matured since.
    async fn filtered_fresh(
        &self,
        base_plan: &Plan,
        base_key: &EntryKey,
        key: &EntryKey,
        now: SystemTime,
    ) -> Result<Option<(Entry, Entry)>> {
        let Some(Cached::Entry(base_entry)) =
            self.lookup(&HashedKey::new(base_key.clone())).await?
        else {
            return Ok(None);
        };
        let base_entry = Hot::into_entry(base_entry);
        if base_left(base_plan, base_entry.fetched_at, now).is_zero()
            && matches!(base_plan.class, Class::Mutable { .. })
        {
            return Ok(None);
        }
        let Some(Cached::Entry(entry)) = self.lookup(&HashedKey::new(key.clone())).await? else {
            return Ok(None);
        };
        let entry = Hot::into_entry(entry);
        let made_from = entry.headers.get(FILTERED_AT).and_then(from_ms);
        let good = entry
            .headers
            .get(FILTERED_UNTIL)
            .and_then(from_ms)
            .is_none_or(|until| now < until);
        let same = made_from.is_some_and(|at| unix_ms(at) == unix_ms(base_entry.fetched_at));
        Ok((same && good).then_some((entry, base_entry)))
    }

    /// Reads the listing's document afresh (served to the fetcher, so revalidated if stale),
    /// and serves the filtered entry made from it, made now if there is none for this document.
    #[expect(
        clippy::too_many_arguments,
        reason = "the request, the listing and its keys"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "read, reuse, judge, filter, store and serve, each with its failure"
    )]
    async fn derive_listing(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        base: &Request,
        base_plan: &Plan,
        key: &EntryKey,
        listing: &Listing,
        (age, deny, policy): (Option<Duration>, Option<&DenyList>, Option<&Policy>),
    ) -> Result<Response> {
        let base_key = entry_key(route, base_plan, &base.base_url);
        let now = SystemTime::now();
        // Another request may have made it while this one waited.
        if let Some((entry, base_entry)) =
            self.filtered_fresh(base_plan, &base_key, key, now).await?
        {
            let left = base_left(base_plan, base_entry.fetched_at, now);
            if let Some(response) = self
                .serve_filtered(route, request, base_plan, key, &entry, left, None, now)
                .await?
            {
                return Ok(response);
            }
        }
        // The client's request is answered from this listing alone: it counts as the client's.
        let response = Arc::clone(self)
            .cached(
                Arc::clone(route),
                base.clone(),
                base_plan.clone(),
                Lookup::Client,
            )
            .await?;
        let served_at = response.body().note().served.as_ref().map(|s| s.fetched_at);
        let warning = response.headers().get(header::WARNING).cloned();
        let path = base.path.clone();
        let read = match self.read(&path, response).await {
            Ok(Ok((document, held))) => Read { document, held },
            Ok(Err(answer)) => return Ok(answer),
            // Upstream has no such document: the client gets the same.
            Err(Error::NotFound) => {
                return Ok(with_outcome(
                    plain(StatusCode::NOT_FOUND, "not found upstream"),
                    "miss",
                    None,
                ));
            }
            Err(error) => return Err(error),
        };
        let made_from = self.document_digest(&read.document.body).await?;
        let fetched_at = match served_at.flatten() {
            Some(at) => Some(at),
            // A miss: its entry is committed by now, or soon.
            None => match self.lookup(&HashedKey::new(base_key.clone())).await? {
                Some(Cached::Entry(entry)) => Some(entry.fetched_at),
                _ => None,
            },
        };
        let left = fetched_at.map_or_else(
            || match base_plan.class {
                Class::Mutable { ttl } => ttl,
                _ => super::IMMUTABLE_LEFT,
            },
            |at| base_left(base_plan, at, now),
        );
        // The filtered entry of this very document, if it is still good, renewed to this fetch.
        if let Some(Cached::Entry(entry)) = self.lookup(&HashedKey::new(key.clone())).await?
            && entry.headers.get(FILTERED_OF) == Some(made_from.to_string().as_str())
            && entry
                .headers
                .get(FILTERED_UNTIL)
                .and_then(from_ms)
                .is_none_or(|until| now < until)
        {
            let entry = self
                .renew_filtered(route, key, Hot::into_entry(entry), fetched_at)
                .await;
            if let Some(response) = self
                .serve_filtered(
                    route,
                    request,
                    base_plan,
                    key,
                    &entry,
                    left,
                    warning.clone(),
                    now,
                )
                .await?
            {
                return Ok(response);
            }
        }
        let protocol = &route.protocol;
        // Without an age the times matter to no one: a cutoff of now asks for the fewest further
        // documents (Go's `.info`, newest first, stop at the first one older than the cutoff).
        let cutoff = now
            .checked_sub(age.unwrap_or_default())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (releases, sources) = match self
            .release_times(route, base, read.document.clone(), cutoff)
            .await?
        {
            Ok(found) => found,
            Err(answer) => return Ok(answer),
        };
        let mut judgement = age
            .and(policy)
            .map_or_else(min_age::Judgement::default, |policy| {
                policy.judge(&releases, &listing.package, package_of(route), now)
            });
        let aged_out = judgement.held.len();
        let denied = deny.map_or_else(Vec::new, |deny| {
            deny.denied(
                &listing.package,
                releases.iter().map(|(version, _)| version.as_str()),
                |version| protocol.version_name(version),
            )
        });
        for version in &denied {
            if !judgement.held.contains(version) {
                judgement.held.push(version.clone());
            }
        }
        let held = judgement.held.clone();
        let document = read.document;
        let original = request.clone();
        let filter = Arc::clone(protocol);
        let held_names = held.clone();
        let size = document.body.len() as u64;
        let written = self
            .heavy
            .run(size, move || {
                filter.withhold(&original, document, &sources, &held_names)
            })
            .await;
        drop(read.held);
        let document = match written {
            Ok(Ok(document)) => document,
            Ok(Err(Error::NotFound)) if age.is_none() => {
                self.count_denied(route, "listing", 1);
                info!(cache = %route.name, package = %listing.package, path = %request.path, "deny: what the request names is denied");
                return Ok(with_note(
                    with_outcome(
                        plain(
                            StatusCode::FORBIDDEN,
                            &format!(
                                "forbidden: what {} names is on this cache's denylist",
                                request.path
                            ),
                        ),
                        "denied",
                        None,
                    ),
                    "denied",
                    held.len(),
                ));
            }
            Ok(Err(Error::NotFound)) => {
                self.count_withheld(route, "listing", Mode::Enforce, 1);
                info!(cache = %route.name, package = %listing.package, path = %request.path, "min_age: withheld; what the request names is held");
                return Ok(self.refusal(
                    route,
                    request,
                    &format!(
                        "withheld by min_age or the denylist: what {} names was released less \
                         than {} ago, or is denied",
                        request.path,
                        min_age::HumanAge(age.unwrap_or_default())
                    ),
                    held.len(),
                ));
            }
            Ok(Err(error)) => {
                return Ok(bad_times(&path, &error.to_string()));
            }
            Err(error) => {
                return Err(Error::Other(
                    format!("filtering {path} failed: {error}").into(),
                ));
            }
        };
        if aged_out > 0 {
            self.count_withheld(route, "version", Mode::Enforce, aged_out as u64);
            info!(cache = %route.name, package = %listing.package, held = aged_out, versions = %min_age::some_of(&held[..aged_out]), "min_age: versions left out of a listing");
        }
        if !denied.is_empty() {
            self.count_denied(route, "version", denied.len() as u64);
            info!(cache = %route.name, package = %listing.package, denied = denied.len(), versions = %min_age::some_of(&denied), "deny: versions left out of a listing");
        }
        let entry = self
            .store_filtered(
                route, base_plan, key, document, made_from, fetched_at, &judgement,
            )
            .await;
        let Some(entry) = entry else {
            return Ok(with_outcome(
                plain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "service unavailable: the filtered document could not be stored",
                ),
                "error",
                None,
            ));
        };
        match self
            .serve_filtered(route, request, base_plan, key, &entry, left, warning, now)
            .await?
        {
            Some(response) => Ok(response),
            None => Ok(with_outcome(
                plain(
                    StatusCode::BAD_GATEWAY,
                    "bad gateway: the filtered document is gone from storage",
                ),
                "error",
                None,
            )),
        }
    }

    /// Judges a listing in report mode: logged and counted once per change, served as it is.
    #[expect(clippy::too_many_arguments, reason = "the listing and its keys")]
    pub(super) async fn report_listing(
        self: &Arc<Self>,
        route: &Arc<Route>,
        base: &Request,
        base_plan: &Plan,
        base_key: &EntryKey,
        key: &EntryKey,
        listing: &Listing,
        policy: &Policy,
    ) -> Result<()> {
        let now = SystemTime::now();
        let known = self
            .aged
            .reported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .copied()
            .filter(|known| known.until.is_none_or(|until| now < until));
        if let Some(Cached::Entry(entry)) = self.lookup(&HashedKey::new(base_key.clone())).await?
            && known.is_some_and(|known| known.entry == Some(entry.digest))
        {
            return Ok(());
        }
        let response = Arc::clone(self)
            .cached(
                Arc::clone(route),
                base.clone(),
                base_plan.clone(),
                Lookup::For("release_time"),
            )
            .await?;
        let read = match self.read(&base.path, response).await {
            Ok(Ok((document, held))) => Read { document, held },
            // Nothing to judge: the request is served as it would be.
            Ok(Err(_)) | Err(Error::NotFound) => return Ok(()),
            Err(error) => return Err(error),
        };
        let content = self.document_digest(&read.document.body).await?;
        let entry = match self.lookup(&HashedKey::new(base_key.clone())).await? {
            Some(Cached::Entry(entry)) => Some(entry.digest),
            _ => None,
        };
        let remember = |until| {
            let mut reported = self
                .aged
                .reported
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if reported.len() >= MAX_REPORTED {
                reported.clear();
            }
            reported.insert(
                key.clone(),
                Reported {
                    entry,
                    content,
                    until,
                },
            );
        };
        if let Some(known) = known
            && known.content == content
        {
            // The same document, judged already: only its entry is learned.
            remember(known.until);
            return Ok(());
        }
        let age = policy.listing_age(&listing.package).unwrap_or_default();
        let cutoff = now.checked_sub(age).unwrap_or(SystemTime::UNIX_EPOCH);
        let releases = match self
            .release_times(route, base, read.document, cutoff)
            .await?
        {
            Ok((releases, _)) => releases,
            Err(answer) => {
                warn!(cache = %route.name, package = %listing.package, status = answer.status().as_u16(), "min_age report: cannot read the release times; enforcing would answer this");
                return Ok(());
            }
        };
        let judgement = policy.judge(&releases, &listing.package, package_of(route), now);
        if !judgement.held.is_empty() {
            self.count_withheld(route, "version", Mode::Report, judgement.held.len() as u64);
            info!(cache = %route.name, package = %listing.package, held = judgement.held.len(), versions = %min_age::some_of(&judgement.held), "min_age report: versions enforcing would leave out of a listing");
        }
        remember(judgement.until);
        Ok(())
    }
}
