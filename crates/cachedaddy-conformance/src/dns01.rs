//! The DNS-01 provider suite: what every [`Dns01Provider`] does against its service, run by
//! each provider crate against a fake of its service's API (the docs, *Writing a DNS provider*).
//!
//! The harness gives a provider talking to a fresh fake service holding one zone, a provider
//! whose credentials that service refuses, a way to read what the service holds, and a way to
//! make the service go away. The cases cover presenting and cleaning up a record, presenting
//! twice, cleaning up what is already gone, two records at one name (a domain and its
//! wildcard), many names at once, and how the service's failures are typed.
//!
//! Values are what ACME's are: 43 characters of base64url. A provider declaring
//! [`Dns01Needs::rolling`](cachedaddy_api::Dns01Needs::rolling) (a service that keeps the last
//! few values at a name and cannot delete one, as acme-dns) is held to that: its records are
//! not expected to leave on clean-up, and no more of them are presented at one name than it
//! keeps.

#![allow(
    clippy::missing_panics_doc,
    reason = "every case is a test: it panics, naming what failed, when the provider breaks the contract"
)]

use std::future::Future;
use std::sync::Arc;

use cachedaddy_api::{Dns01Provider, Error, TxtRecord};

/// A provider under test and the fake service it talks to.
pub trait Dns01Harness: Sized + Send + Sync + 'static {
    /// A fresh fake service holding one zone ([`Dns01Harness::zone`]) with no TXT records.
    fn new() -> impl Future<Output = Self> + Send;

    /// Why the suite cannot run here, if it cannot.
    #[must_use]
    fn skip() -> Option<String> {
        None
    }

    /// The zone, fully qualified with its trailing dot (`example.test.`).
    fn zone(&self) -> String;

    /// The provider, with credentials the service takes.
    fn provider(&self) -> Arc<dyn Dns01Provider>;

    /// The provider with credentials the service refuses.
    fn provider_with_refused_credentials(&self) -> Arc<dyn Dns01Provider>;

    /// The TXT values the service holds at `name` (fully qualified) now.
    fn values(&self, name: &str) -> impl Future<Output = Vec<String>> + Send;

    /// Makes the service stop answering, as one that went away.
    fn go_away(&self) -> impl Future<Output = ()> + Send;
}

/// A challenge value as ACME makes them: 43 characters of base64url, `label` first.
#[must_use]
pub fn value(label: &str) -> String {
    let mut text: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(43)
        .collect();
    while text.len() < 43 {
        text.push('x');
    }
    text
}

/// The challenge record of `label` in the harness's zone, with `value(text)`.
#[must_use]
pub fn record<H: Dns01Harness>(harness: &H, label: &str, text: &str) -> TxtRecord {
    TxtRecord {
        name: format!("_acme-challenge.{label}.{}", harness.zone()),
        zone: harness.zone(),
        value: value(text),
    }
}

/// How many values the provider keeps at a name, if it keeps only the last few.
fn rolling(provider: &dyn Dns01Provider) -> Option<u8> {
    provider.needs().rolling
}

fn sorted(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values.dedup();
    values
}

/// A presented record is served at its name, and gone once cleaned up.
pub async fn present_then_clean_up<H: Dns01Harness>() {
    let harness = H::new().await;
    let provider = harness.provider();
    let txt = record(&harness, "cache", "first");
    assert_eq!(harness.values(&txt.name).await, Vec::<String>::new());
    let id = provider.create(txt.clone()).await.unwrap();
    assert!(harness.values(&txt.name).await.contains(&txt.value));
    provider.delete(txt.clone(), id).await.unwrap();
    if rolling(&*provider).is_none() {
        assert_eq!(harness.values(&txt.name).await, Vec::<String>::new());
    }
}

/// Presenting the same record twice succeeds and holds it once; cleaning up after both leaves
/// nothing, and neither clean-up fails.
pub async fn presenting_twice_is_idempotent<H: Dns01Harness>() {
    let harness = H::new().await;
    let provider = harness.provider();
    let txt = record(&harness, "cache", "same");
    let first = provider.create(txt.clone()).await.unwrap();
    let second = provider.create(txt.clone()).await.unwrap();
    assert_eq!(
        sorted(harness.values(&txt.name).await),
        std::slice::from_ref(&txt.value)
    );
    provider.delete(txt.clone(), first).await.unwrap();
    provider.delete(txt.clone(), second).await.unwrap();
    if rolling(&*provider).is_none() {
        assert_eq!(harness.values(&txt.name).await, Vec::<String>::new());
    }
}

/// Cleaning up a record that is already gone succeeds.
pub async fn cleaning_up_a_missing_record_succeeds<H: Dns01Harness>() {
    let harness = H::new().await;
    let provider = harness.provider();
    let txt = record(&harness, "cache", "short-lived");
    let id = provider.create(txt.clone()).await.unwrap();
    provider.delete(txt.clone(), id.clone()).await.unwrap();
    provider.delete(txt.clone(), id).await.unwrap();
    if rolling(&*provider).is_none() {
        assert_eq!(harness.values(&txt.name).await, Vec::<String>::new());
    }
}

/// A domain and its wildcard share a challenge name: each record is presented beside the other
/// and cleaned up alone, and a record put there by someone else is never touched. A rolling
/// provider keeping two values holds the domain's and the wildcard's at once.
pub async fn records_at_one_name_are_independent<H: Dns01Harness>() {
    let harness = H::new().await;
    let provider = harness.provider();
    let apex = record(&harness, "cache", "apex");
    let wildcard = record(&harness, "cache", "wildcard");
    if let Some(keeps) = rolling(&*provider) {
        assert!(
            keeps >= 2,
            "a domain and its wildcard need two values at once"
        );
        provider.create(apex.clone()).await.unwrap();
        provider.create(wildcard.clone()).await.unwrap();
        assert_eq!(
            sorted(harness.values(&apex.name).await),
            sorted(vec![apex.value.clone(), wildcard.value.clone()])
        );
        return;
    }
    let other = record(&harness, "cache", "someone-elses");
    let other_id = provider.create(other.clone()).await.unwrap();
    let apex_id = provider.create(apex.clone()).await.unwrap();
    let wildcard_id = provider.create(wildcard.clone()).await.unwrap();
    assert_eq!(
        sorted(harness.values(&apex.name).await),
        sorted(vec![
            apex.value.clone(),
            other.value.clone(),
            wildcard.value.clone()
        ])
    );
    provider.delete(apex.clone(), apex_id).await.unwrap();
    assert_eq!(
        sorted(harness.values(&apex.name).await),
        sorted(vec![other.value.clone(), wildcard.value.clone()])
    );
    provider.delete(wildcard, wildcard_id).await.unwrap();
    assert_eq!(
        harness.values(&apex.name).await,
        std::slice::from_ref(&other.value)
    );
    provider.delete(other, other_id).await.unwrap();
}

/// Records at many names, presented and cleaned up at once, each land and leave.
pub async fn concurrent_names<H: Dns01Harness>() {
    let harness = Arc::new(H::new().await);
    let provider = harness.provider();
    let records: Vec<TxtRecord> = (0..8)
        .map(|i| record(&*harness, &format!("host{i}"), &format!("value{i}")))
        .collect();
    let mut tasks = Vec::new();
    for txt in &records {
        let (provider, txt) = (Arc::clone(&provider), txt.clone());
        tasks.push(tokio::spawn(async move {
            let id = provider.create(txt.clone()).await.unwrap();
            (txt, id)
        }));
    }
    let mut created = Vec::new();
    for task in tasks {
        created.push(task.await.unwrap());
    }
    for txt in &records {
        assert_eq!(
            harness.values(&txt.name).await,
            std::slice::from_ref(&txt.value)
        );
    }
    let mut tasks = Vec::new();
    for (txt, id) in created {
        let provider = Arc::clone(&provider);
        tasks.push(tokio::spawn(async move { provider.delete(txt, id).await }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    if rolling(&*provider).is_none() {
        for txt in &records {
            assert_eq!(harness.values(&txt.name).await, Vec::<String>::new());
        }
    }
}

/// Credentials the service refuses are [`Error::Unauthenticated`], and nothing is presented.
pub async fn refused_credentials_are_unauthenticated<H: Dns01Harness>() {
    let harness = H::new().await;
    let txt = record(&harness, "cache", "refused");
    let error = harness
        .provider_with_refused_credentials()
        .create(txt.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Unauthenticated(_)), "{error:?}");
    assert_eq!(harness.values(&txt.name).await, Vec::<String>::new());
}

/// A service that went away is [`Error::Unavailable`] (a retry may succeed), within the
/// provider's own timeout.
pub async fn a_service_that_went_away_is_unavailable<H: Dns01Harness>() {
    let harness = H::new().await;
    let provider = harness.provider();
    harness.go_away().await;
    let txt = record(&harness, "cache", "gone");
    let error = tokio::time::timeout(std::time::Duration::from_secs(60), provider.create(txt))
        .await
        .expect("the provider gives up within a minute")
        .unwrap_err();
    assert!(matches!(error, Error::Unavailable(_)), "{error:?}");
}
