//! The request budgets the replicas sharing a store count together
//! ([`MetadataStore::take_budget`]).

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{BudgetGrant, BudgetTake, MetadataStore};

use super::{MetadataHarness, open};

fn take(key: &str, limit: u32, window: Duration, want: u32) -> BudgetTake {
    BudgetTake {
        key: key.to_owned(),
        limit,
        window,
        want,
    }
}

async fn grant(store: &dyn MetadataStore, take: BudgetTake) -> BudgetGrant {
    store
        .take_budget(take)
        .await
        .unwrap()
        .expect("a store that shares budgets stopped sharing them")
}

/// A store that shares budgets grants at most a budget's limit in its window, as much of what is
/// asked as is left, and says when it has room again; budgets of different keys are apart; two
/// handles on the store (two replicas) taking at once are granted exactly the limit between them;
/// and the requests leave the count once the window has passed. A store that does not share them
/// (`None`, a single node's) has nothing more to show.
pub async fn shared_budgets_keep_their_limit<H: MetadataHarness>() {
    let harness = H::new().await;
    let store = open(&harness).await;
    let hour = Duration::from_hours(1);
    let Some(first) = store
        .take_budget(take("hourly", 10, hour, 4))
        .await
        .unwrap()
    else {
        return;
    };
    assert_eq!((first.granted, first.left), (4, 6));
    assert_eq!(first.retry, Duration::ZERO);
    // A slot is a 32nd of the window: what is granted is sent within it.
    assert!(
        !first.slot_left.is_zero() && first.slot_left <= hour / 32,
        "{first:?}"
    );
    let second = grant(&*store, take("hourly", 10, hour, 4)).await;
    assert_eq!((second.granted, second.left), (4, 2));
    // Only what is left is granted.
    let third = grant(&*store, take("hourly", 10, hour, 4)).await;
    assert_eq!((third.granted, third.left), (2, 0));
    // Spent: nothing, and room again once the first slot is wholly out of the window.
    let spent = grant(&*store, take("hourly", 10, hour, 1)).await;
    assert_eq!((spent.granted, spent.left), (0, 0));
    assert!(
        spent.retry > hour.saturating_sub(hour / 32) && spent.retry <= hour + hour / 32,
        "{spent:?}"
    );
    // Another key, or the same scope with other figures under another key, is another budget.
    let other = grant(&*store, take("hourly-other", 10, hour, 4)).await;
    assert_eq!((other.granted, other.left), (4, 6));

    // Two replicas, 64 takes at once against each of 16 budgets of 50: exactly 50 between them.
    let replica = open(&harness).await;
    let mut takes = Vec::new();
    for i in 0..1024_u32 {
        let store = Arc::clone(if i % 2 == 0 { &store } else { &replica });
        let key = format!("raced-{}", i % 16);
        takes.push(tokio::spawn(async move {
            (
                i % 16,
                grant(&*store, take(&key, 50, hour, 1 + i % 3)).await,
            )
        }));
    }
    let mut granted = [0; 16];
    for taken in takes {
        let (budget, grant) = taken.await.unwrap();
        granted[budget as usize] += grant.granted;
    }
    assert_eq!(
        granted, [50; 16],
        "two replicas were granted more or less than the limit"
    );
    let after = grant(&*replica, take("raced-0", 50, hour, 1)).await;
    assert_eq!((after.granted, after.left), (0, 0));

    // A short window: spent, then back once it has passed.
    let window = Duration::from_millis(640);
    assert_eq!(grant(&*store, take("short", 2, window, 2)).await.granted, 2);
    let spent = grant(&*store, take("short", 2, window, 1)).await;
    assert_eq!(spent.granted, 0);
    assert!(spent.retry <= window + window / 32, "{spent:?}");
    tokio::time::sleep(spent.retry + Duration::from_millis(20)).await;
    let back = grant(&*replica, take("short", 2, window, 2)).await;
    assert_eq!((back.granted, back.left), (2, 0));
}
