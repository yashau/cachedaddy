//! What the client does for an upstream's limits: holds (an upstream that asked the cache to
//! slow down, or whose rate-limit fields say nothing is left), request budgets, and the
//! `User-Agent` a registry may ask heavy users to put a contact in.

use std::time::SystemTime;

use http::{HeaderValue, header};
use opentelemetry::KeyValue;
use tokio::sync::OwnedSemaphorePermit;

use super::{Answer, Call, Client, Failure};
use crate::fetch::hold;
use crate::fetch::hygiene::USER_AGENT;
use crate::fetch::ratelimit::{self, Cause};
use crate::route::Route;

/// `cachedaddy/<version>`, then the cache's `fetch.user_agent_suffix` after a space.
pub(super) fn user_agent(route: &Route) -> HeaderValue {
    let suffix = &route.fetch.user_agent_suffix;
    if suffix.is_empty() {
        return HeaderValue::from_static(USER_AGENT);
    }
    // Checked when the configuration is read.
    HeaderValue::from_str(&format!("{USER_AGENT} {suffix}"))
        .unwrap_or(HeaderValue::from_static(USER_AGENT))
}

impl Client {
    /// [`Client::send`], unless the request's origin is held or its request budget is spent:
    /// then nothing is sent. An answer that asks the cache to slow down (429, 503 with
    /// `Retry-After`, a 403 that is a rate limit) holds the origin, and is a [`Failure::Held`]
    /// rather than an answer; one whose rate-limit fields say nothing is left holds it too, and
    /// stands.
    pub(crate) async fn held_send(&self, call: Call<'_>) -> Result<Answer, Failure> {
        let Some(origin) = hold::origin(&call.request.url) else {
            return self.send(call).await;
        };
        if let Some(until) = self.holds.held(&origin).await {
            tracing::debug!(cache = %call.route.name, %origin, "the upstream is held; not asking it");
            return Err(Failure::Held {
                message: format!("{origin} asked the cache to slow down; held for now"),
                until,
            });
        }
        let slot = self.spend(call, &origin).await?;
        let mut answer = self.send(call).await?;
        answer.slot = slot;
        let now = SystemTime::now();
        let asked = answer
            .headers
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok());
        let labels = || {
            [
                KeyValue::new("cache", call.route.name.as_str().to_owned()),
                KeyValue::new("origin", origin.clone()),
            ]
        };
        if let Some(signal) = &answer.rate {
            let [cache, origin] = labels();
            self.metrics.upstream.remaining.record(
                signal.remaining,
                &[cache, origin, KeyValue::new("source", "headers")],
            );
        }
        let fetch = &call.route.fetch;
        let Some((hold, cause)) =
            ratelimit::hold(answer.status, asked, answer.rate.as_ref(), now, fetch)
        else {
            return Ok(answer);
        };
        let until = now + hold;
        if self.holds.hold(&origin, until).await {
            let remaining = answer.rate.map(|signal| signal.remaining);
            let field = answer.rate.map_or("", |signal| signal.field);
            match cause {
                Cause::Status => tracing::warn!(
                    cache = %call.route.name,
                    %origin,
                    status = answer.status.as_u16(),
                    retry_after = asked.unwrap_or(""),
                    remaining,
                    hold = ?hold,
                    "the upstream asked the cache to slow down; holding it: stale copies are served and misses answered 503 until then"
                ),
                Cause::Headers => tracing::warn!(
                    cache = %call.route.name,
                    %origin,
                    status = answer.status.as_u16(),
                    field,
                    hold = ?hold,
                    "the upstream says its rate limit is spent; holding it until the limit resets: stale copies are served and misses answered 503 until then"
                ),
            }
            let [cache, origin] = labels();
            self.metrics.upstream.holds.add(
                1,
                &[
                    cache,
                    origin,
                    KeyValue::new("status", i64::from(answer.status.as_u16())),
                    KeyValue::new("cause", cause.name()),
                ],
            );
        }
        match cause {
            // The answer stands; the requests after it wait for the reset.
            Cause::Headers => Ok(answer),
            Cause::Status => Err(Failure::Held {
                message: format!("{origin} answered {}", answer.status),
                until,
            }),
        }
    }

    /// Takes the request's share of its upstream's request budget, if it has one: the cache's
    /// `fetch.upstreams` budget for it, else, unless the cache's credentials go with it, the
    /// protocol's. A budget spent past `fetch.budget_wait` is a [`Failure::Held`] until it has
    /// room again, warned of at most once a minute per cache and origin.
    async fn spend(
        &self,
        call: Call<'_>,
        origin: &str,
    ) -> Result<Option<OwnedSemaphorePermit>, Failure> {
        let fetch = &call.route.fetch;
        let budget = match fetch.budget(&call.request.url) {
            Some(configured) => configured.budget(origin),
            None if !fetch.headers.is_empty()
                && call.route.protocol.upstream_credentials(call.request) =>
            {
                None
            }
            None => call.route.protocol.upstream_budget(call.request),
        };
        let Some(budget) = budget else {
            return Ok(None);
        };
        let labels = || {
            [
                KeyValue::new("cache", call.route.name.as_str().to_owned()),
                KeyValue::new("origin", origin.to_owned()),
            ]
        };
        match self.budgets.take(&budget, fetch.budget_wait.0).await {
            Ok(taken) => {
                if let Some(left) = taken.left {
                    let [cache, origin] = labels();
                    self.metrics.upstream.remaining.record(
                        u64::from(left),
                        &[cache, origin, KeyValue::new("source", "budget")],
                    );
                }
                Ok(taken.slot)
            }
            Err(wait) => {
                self.metrics.upstream.budget_spent.add(1, &labels());
                if let Some(suppressed) = self.spent.due(call.route.name.as_str(), origin) {
                    tracing::warn!(
                        cache = %call.route.name,
                        %origin,
                        scope = %budget.scope,
                        wait = ?wait,
                        suppressed,
                        "the upstream's request budget is spent; not asking it until it has room: stale copies are served and misses answered 503 until then"
                    );
                }
                Err(Failure::Held {
                    message: format!("the cache's request budget for {origin} is spent"),
                    until: SystemTime::now() + wait,
                })
            }
        }
    }
}
