//! The PostgreSQL coordinator beyond the conformance suite: expiry is the database's clock, and
//! the lease row says who holds it. Skipped, with a message, where no server is configured.

use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Acquired, CacheKey, CacheName, Coordinator, EntryKey, HumanDuration, LeaseKey,
};
use cachedaddy_coord_pg::{Config, PgCoordinator};
use cachedaddy_meta_pg::testing::{Scratch, skip};

fn key() -> LeaseKey {
    LeaseKey::Fetch {
        entry: EntryKey {
            cache: CacheName::new("npm").unwrap(),
            key: CacheKey::new("/lodash"),
        },
        part: None,
    }
}

async fn replica(scratch: &Scratch, owner: &str) -> PgCoordinator {
    PgCoordinator::open(&Config {
        lease: HumanDuration(Duration::from_secs(60)),
        owner: Some(owner.to_owned()),
        connection: scratch.connection(),
    })
    .await
    .unwrap()
}

/// A lease lapses when the database's clock passes its `expires_at`, whatever the replicas'
/// clocks say: moving the row's expiry back (as if the database's time had run on) lets another
/// replica take it over at once, though its own clock says the lease has a minute left. And a
/// holder's local expiry is the database's remaining time on its own clock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expiry_is_the_databases_clock() {
    if let Some(reason) = skip() {
        println!("skipped: {reason}");
        return;
    }
    let scratch = Scratch::new();
    let (a, b) = (
        replica(&scratch, "a:1").await,
        replica(&scratch, "b:1").await,
    );
    let before = SystemTime::now();
    let Acquired::Granted(lease) = a.acquire(key()).await.unwrap() else {
        panic!("granted");
    };
    let left = lease.expires_at.duration_since(before).unwrap();
    assert!(
        left > Duration::from_secs(55) && left <= Duration::from_secs(61),
        "a minute on this clock: {left:?}"
    );
    assert_eq!(
        b.acquire(key()).await.unwrap(),
        Acquired::Held {
            owner: "a:1".to_owned()
        }
    );
    let pool = cachedaddy_meta_pg::connect(&scratch.connection())
        .await
        .unwrap();
    let (holder, owner): (String, String) =
        sqlx::query_as("select holder, owner from leases where key = '/lodash'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(owner, "a:1");
    assert!(
        holder.contains(&format!("pid {}", std::process::id())),
        "{holder}"
    );
    sqlx::query("update leases set expires_at = clock_timestamp() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    let Acquired::Granted(taken) = b.acquire(key()).await.unwrap() else {
        panic!("taken over once the database's clock passed the expiry");
    };
    assert!(taken.token > lease.token);
    assert_eq!(a.renew(lease).await.unwrap(), None);
    b.release(taken).await.unwrap();
}
