//! The request budgets the replicas count together ([`MetadataStore::take_budget`]): one call of
//! the `budget_take` function (`migrations/0005_budgets.sql`), which counts a budget's slots by
//! the server's clock under an advisory lock of the budget's own.
//!
//! [`MetadataStore::take_budget`]: cachedaddy_api::MetadataStore::take_budget

use std::time::Duration;

use cachedaddy_api::{BUDGET_SLOTS, BudgetGrant, BudgetTake, Result};
use sqlx::PgPool;

use crate::db;

/// Takes from `take`'s budget: see [`cachedaddy_api::MetadataStore::take_budget`].
pub(super) async fn take_budget(pool: &PgPool, take: BudgetTake) -> Result<BudgetGrant> {
    let window_ms = i64::try_from(take.window.as_millis()).unwrap_or(i64::MAX);
    let slot_ms = (window_ms / i64::try_from(BUDGET_SLOTS).unwrap_or(32)).max(1);
    let (granted, left, slot_left_ms, retry_ms): (i64, i64, i64, i64) =
        sqlx::query_as("select * from budget_take($1, $2, $3, $4)")
            .bind(take.key.as_str())
            .bind(i64::from(take.limit.max(1)))
            .bind(slot_ms)
            .bind(i64::from(take.want.max(1)))
            .fetch_one(pool)
            .await
            .map_err(db)?;
    let count = |n: i64| u32::try_from(n.max(0)).unwrap_or(u32::MAX);
    let millis = |n: i64| Duration::from_millis(u64::try_from(n.max(0)).unwrap_or(0));
    Ok(BudgetGrant {
        granted: count(granted),
        left: count(left),
        slot_left: millis(slot_left_ms),
        retry: millis(retry_ms),
    })
}
