//! A cache's `fetch.upstreams` entries' request budgets (design.md, *Upstreams that ask the
//! cache to slow down*), and the checks of the entries and of `user_agent_suffix`.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

use super::{Fetch, UpstreamSettings, prefix_problem};

/// A request budget in a cache's `fetch.upstreams` (design.md, *Upstreams that ask the cache to
/// slow down*).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetSettings {
    /// At most this many requests in any span of `window`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<u32>,
    /// The span `requests` are counted over.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<HumanDuration>,
    /// At most this many requests at once, each from its send to its body's end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrent: Option<u32>,
}

/// The longest window a budget may count over.
pub const MAX_BUDGET_WINDOW: Duration = Duration::from_hours(24 * 7);

impl BudgetSettings {
    /// The budget it sets for requests to `origin`, which they share with every cache's budget
    /// of the same origin and figures; `None` for an empty table.
    #[must_use]
    pub fn budget(&self, origin: &str) -> Option<cachedaddy_api::Budget> {
        let requests = self.requests.zip(self.window).map(|(n, w)| (n, w.0));
        (requests.is_some() || self.concurrent.is_some()).then(|| cachedaddy_api::Budget {
            scope: std::borrow::Cow::Owned(origin.to_owned()),
            requests,
            concurrent: self.concurrent,
        })
    }

    /// What is wrong with it, as (key, message) pairs.
    fn problems(&self) -> Vec<(&'static str, String)> {
        let mut problems = Vec::new();
        if self.requests.is_some() != self.window.is_some() {
            problems.push(("requests", "requests and window go together".to_owned()));
        }
        if self.requests == Some(0) {
            problems.push(("requests", "must be at least 1".to_owned()));
        }
        if self.concurrent == Some(0) {
            problems.push(("concurrent", "must be at least 1".to_owned()));
        }
        if let Some(window) = self.window
            && !(Duration::from_secs(1)..=MAX_BUDGET_WINDOW).contains(&window.0)
        {
            problems.push(("window", "must be from 1s to 7d".to_owned()));
        }
        problems
    }
}

impl Fetch {
    /// The budget table of the `upstreams` entry for `url` (the longest prefix of it), if it
    /// has one.
    #[must_use]
    pub fn budget(&self, url: &str) -> Option<&BudgetSettings> {
        self.upstream(url).and_then(|own| own.budget.as_ref())
    }

    /// What is wrong with `user_agent_suffix` and the `upstreams` entries.
    pub(super) fn upstream_problems(&self) -> Vec<(String, String)> {
        let mut problems = Vec::new();
        if self.user_agent_suffix.len() > 256
            || http::HeaderValue::from_str(&self.user_agent_suffix).is_err()
        {
            problems.push((
                "user_agent_suffix".to_owned(),
                "must be at most 256 characters of visible ASCII and spaces".to_owned(),
            ));
        }
        for (prefix, upstream) in &self.upstreams {
            if let Some(problem) = prefix_problem(prefix) {
                problems.push((format!("upstreams.{prefix:?}"), problem));
            }
            if *upstream == UpstreamSettings::default() {
                problems.push((
                    format!("upstreams.{prefix:?}"),
                    "sets nothing: give connect_timeout, response_timeout, read_timeout, \
                     key_exchange or budget"
                        .to_owned(),
                ));
            }
            let set = [
                ("connect_timeout", upstream.connect_timeout),
                ("response_timeout", upstream.response_timeout),
                ("read_timeout", upstream.read_timeout),
            ];
            for (key, value) in set {
                if value.is_some_and(|value| value.0.is_zero()) {
                    problems.push((
                        format!("upstreams.{prefix:?}.{key}"),
                        "must be longer than 0ms".to_owned(),
                    ));
                }
            }
            for (key, problem) in upstream.budget.iter().flat_map(BudgetSettings::problems) {
                problems.push((format!("upstreams.{prefix:?}.budget.{key}"), problem));
            }
        }
        problems
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::BudgetSettings;
    use crate::settings::{Fetch, UpstreamSettings};

    #[test]
    fn budgets_are_checked_and_shared_by_origin_and_figures() {
        let fetch = |budget: BudgetSettings| Fetch {
            upstreams: BTreeMap::from([(
                "https://api.example.org/v1".to_owned(),
                UpstreamSettings {
                    budget: Some(budget),
                    ..UpstreamSettings::default()
                },
            )]),
            ..Fetch::default()
        };
        let hourly = BudgetSettings {
            requests: Some(60),
            window: Some(HumanDuration(Duration::from_hours(1))),
            concurrent: Some(4),
        };
        let good = fetch(hourly);
        assert_eq!(good.problems(), []);
        let set = good
            .budget("https://api.example.org/v1/x")
            .unwrap()
            .budget("https://api.example.org:443")
            .unwrap();
        assert_eq!(set.scope, "https://api.example.org:443");
        assert_eq!(set.requests, Some((60, Duration::from_hours(1))));
        assert_eq!(set.concurrent, Some(4));
        assert_eq!(good.budget("https://api.example.org/v2"), None);
        // An empty table: no budget at all (the protocol's dropped too).
        let empty = BudgetSettings::default();
        assert_eq!(fetch(empty).problems(), []);
        assert_eq!(empty.budget("https://api.example.org:443"), None);
        let key = |key: &str| format!("upstreams.\"https://api.example.org/v1\".budget.{key}");
        for (budget, wrong, message) in [
            (
                BudgetSettings {
                    window: None,
                    ..hourly
                },
                "requests",
                "requests and window go together",
            ),
            (
                BudgetSettings {
                    requests: Some(0),
                    ..hourly
                },
                "requests",
                "must be at least 1",
            ),
            (
                BudgetSettings {
                    concurrent: Some(0),
                    ..hourly
                },
                "concurrent",
                "must be at least 1",
            ),
            (
                BudgetSettings {
                    window: Some(HumanDuration(Duration::from_millis(500))),
                    ..hourly
                },
                "window",
                "must be from 1s to 7d",
            ),
            (
                BudgetSettings {
                    window: Some(HumanDuration(Duration::from_hours(24 * 8))),
                    ..hourly
                },
                "window",
                "must be from 1s to 7d",
            ),
        ] {
            assert_eq!(
                fetch(budget).problems(),
                [(key(wrong), message.to_owned())],
                "{budget:?}"
            );
        }
    }

    #[test]
    fn the_user_agent_suffix_is_one_header_value() {
        let with = |suffix: &str| Fetch {
            user_agent_suffix: suffix.to_owned(),
            ..Fetch::default()
        };
        assert_eq!(with("(+mailto:ops@example.org)").problems(), []);
        for wrong in ["a\nb".to_owned(), "x".repeat(257)] {
            assert_eq!(
                with(&wrong).problems(),
                [(
                    "user_agent_suffix".to_owned(),
                    "must be at most 256 characters of visible ASCII and spaces".to_owned()
                )]
            );
        }
    }
}
