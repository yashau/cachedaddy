//! Artefacts: judged by their release time (from the request, their entry or their listing)
//! and refused while held; the refusal, and the counts of what is held.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{Artefact, Class, Error, Plan, Released, Request, Result};
use http::StatusCode;
use opentelemetry::KeyValue;
use tracing::info;

use super::{Judged, RELEASED, Read, cacheable, entry_key, from_ms, source_request, with_note};
use crate::fetch::memory::Cached;
use crate::fetch::{Inner, Lookup, attributes, plain, with_outcome};
use crate::handler::Response;
use crate::hashing::HashedKey;
use crate::min_age::{self, Mode, Policy};
use crate::route::Route;

impl Inner {
    /// Judges an artefact: refused while its version is held (logged only, in report mode).
    pub(super) async fn artefact(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        plan: &Plan,
        policy: &Policy,
        artefact: &Artefact,
        age: Duration,
    ) -> Result<Judged> {
        let now = SystemTime::now();
        let released = match artefact.released {
            Some(at) => Some(Released::At(at)),
            None if plan.class == Class::Dependent => None,
            None => match self
                .lookup(&HashedKey::new(entry_key(route, plan, &request.base_url)))
                .await?
            {
                Some(Cached::Entry(entry)) => entry
                    .headers
                    .get(RELEASED)
                    .and_then(from_ms)
                    .map(Released::At),
                _ => None,
            },
        };
        let released = match released {
            Some(released) => released,
            None => match self
                .artefact_time(route, request, artefact, age, now)
                .await?
            {
                Ok(released) => released,
                Err(answer) => return Ok(Judged::Answer(Box::new(answer))),
            },
        };
        if !min_age::held(released, age, now) {
            return Ok(Judged::Serve(match released {
                Released::At(at) => Some(at),
                Released::Unknown => None,
            }));
        }
        let when = match released {
            Released::At(at) => format!(
                "was released {} hours ago, less than {}",
                min_age::hours_ago(at, now),
                min_age::HumanAge(age)
            ),
            Released::Unknown => "has no release time the cache can read".to_owned(),
        };
        if policy.mode() == Mode::Report {
            self.count_withheld(route, "artefact", Mode::Report, 1);
            info!(cache = %route.name, package = %artefact.package, version = %artefact.version, path = %request.path, "min_age report: an artefact enforcing would refuse");
            return Ok(Judged::Serve(None));
        }
        self.count_withheld(route, "artefact", Mode::Enforce, 1);
        info!(cache = %route.name, package = %artefact.package, version = %artefact.version, path = %request.path, "min_age: artefact refused");
        Ok(Judged::Answer(Box::new(self.refusal(
            route,
            request,
            &format!(
                "withheld by min_age: {} {} {when}",
                artefact.package, artefact.version
            ),
            1,
        ))))
    }

    /// An artefact's release time from its listing; a version the listing does not name is of
    /// unknown time.
    async fn artefact_time(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
        artefact: &Artefact,
        age: Duration,
        now: SystemTime,
    ) -> Result<std::result::Result<Released, Response>> {
        let base = source_request(request, &artefact.listing);
        let plan = route.protocol.classify(&base)?;
        // A listing whose own path is in another document (a conda package's shard, by the hash
        // its subdir's shard index gives): planned from that one first.
        let plan = if plan.class == Class::Dependent {
            match self.resolve(route, &base).await {
                Ok(Ok(plan)) => plan,
                Ok(Err(answer)) => return Ok(Err(answer)),
                // No listing: no such package, so no such artefact either.
                Err(Error::NotFound) => return Ok(Ok(route.protocol.undated())),
                Err(error) => return Err(error),
            }
        } else {
            plan
        };
        cacheable(&base, &plan)?;
        let response = Arc::clone(self)
            .cached(
                Arc::clone(route),
                base.clone(),
                plan,
                Lookup::For("release_time"),
            )
            .await?;
        let read = match self.read(&base.path, response).await {
            Ok(Ok((document, held))) => Read { document, held },
            Ok(Err(answer)) => return Ok(Err(answer)),
            // No listing: no such package, so no such artefact either.
            Err(Error::NotFound) => return Ok(Ok(route.protocol.undated())),
            Err(error) => return Err(error),
        };
        let cutoff = now.checked_sub(age).unwrap_or(SystemTime::UNIX_EPOCH);
        let releases = match self
            .release_times(route, &base, read.document, cutoff)
            .await?
        {
            Ok((releases, _)) => releases,
            Err(answer) => return Ok(Err(answer)),
        };
        drop(read.held);
        Ok(Ok(releases
            .into_iter()
            .find(|(version, _)| *version == artefact.version)
            .map_or_else(
                || route.protocol.undated(),
                |(_, released)| released,
            )))
    }

    /// The refusal of something held, with the protocol's status.
    pub(super) fn refusal(
        &self,
        route: &Route,
        request: &Request,
        message: &str,
        held: usize,
    ) -> Response {
        let status = StatusCode::from_u16(route.protocol.withheld_status(request))
            .ok()
            .filter(StatusCode::is_client_error)
            .unwrap_or(StatusCode::NOT_FOUND);
        let _ = self;
        with_note(
            with_outcome(plain(status, message), "withheld", None),
            "withheld",
            held,
        )
    }

    /// Counts held versions or refused artefacts.
    pub(super) fn count_withheld(&self, route: &Route, what: &'static str, mode: Mode, count: u64) {
        let [cache, ecosystem] = attributes(route);
        self.metrics.policy.withheld.add(
            count,
            &[
                cache,
                ecosystem,
                KeyValue::new("what", what),
                KeyValue::new("mode", mode.as_str()),
            ],
        );
    }
}
