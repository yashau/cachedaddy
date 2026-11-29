//! What the conformance suite does not cover: the settings, `zone_id` skipping the lookup, the
//! quoting of TXT content, and Cloudflare's errors mapped and named.

use cachedaddy_api::{Dns01Provider, Error, HumanDuration, Secret, TxtRecord};

use crate::fake::{FakeCloudflare, TOKEN, ZONE_ID};
use crate::{Cloudflare, Config};

fn config(fake: &FakeCloudflare) -> Config {
    Config {
        api_token: Secret::new(TOKEN.to_owned()),
        zone_id: None,
        ttl: 60,
        timeout: HumanDuration(std::time::Duration::from_secs(2)),
        endpoint: fake.endpoint.clone(),
    }
}

fn record(name: &str, zone: &str) -> TxtRecord {
    TxtRecord {
        name: name.to_owned(),
        zone: zone.to_owned(),
        value: "the-value".to_owned(),
    }
}

#[test]
fn settings_are_checked_and_default() {
    let parsed: Config = toml::from_str("api_token = \"t\"").unwrap();
    assert_eq!(parsed.ttl, 60);
    assert_eq!(parsed.endpoint, crate::API);
    assert_eq!(
        parsed.timeout,
        HumanDuration(std::time::Duration::from_secs(10))
    );
    assert!(toml::from_str::<Config>("api_token = \"t\"\nzone = \"x\"").is_err());
    let mut bad = parsed.clone();
    bad.ttl = 30;
    assert!(matches!(Cloudflare::new(bad), Err(Error::Invalid(m)) if m.contains("ttl")));
    let mut auto = parsed.clone();
    auto.ttl = 1;
    assert!(Cloudflare::new(auto).is_ok());
    let mut empty = parsed;
    empty.api_token = Secret::new(" ".to_owned());
    assert!(matches!(Cloudflare::new(empty), Err(Error::Invalid(m)) if m.contains("api_token")));
}

#[tokio::test]
async fn a_zone_id_skips_the_lookup_and_content_is_quoted() {
    let fake = FakeCloudflare::start("example.test").await;
    let mut config = config(&fake);
    config.zone_id = Some(ZONE_ID.to_owned());
    let provider = Cloudflare::new(config).unwrap();
    let txt = record("_acme-challenge.cache.example.test.", "example.test.");
    let id = provider.create(txt.clone()).await.unwrap();
    assert!(
        fake.calls().iter().all(
            |call| !call.starts_with("GET /client/v4/zones ") && call != "GET /client/v4/zones"
        ),
        "{:?}",
        fake.calls()
    );
    assert_eq!(
        fake.values("_acme-challenge.cache.example.test"),
        ["the-value"]
    );
    // Sent in quotes, as Cloudflare asks for TXT content.
    assert_eq!(
        fake.contents("_acme-challenge.cache.example.test"),
        ["\"the-value\""]
    );
    provider.delete(txt, id).await.unwrap();
}

#[tokio::test]
async fn a_zone_the_token_cannot_see_is_named() {
    let fake = FakeCloudflare::start("example.test").await;
    let provider = Cloudflare::new(config(&fake)).unwrap();
    let error = provider
        .create(record("_acme-challenge.other.test.", "other.test."))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Error::Invalid(m) if m.contains("no zone other.test")),
        "{error:?}"
    );
}

#[tokio::test]
async fn cloudflare_s_errors_are_named() {
    let fake = FakeCloudflare::start("example.test").await;
    let mut config = config(&fake);
    config.api_token = Secret::new("wrong".to_owned());
    let error = Cloudflare::new(config)
        .unwrap()
        .create(record(
            "_acme-challenge.cache.example.test.",
            "example.test.",
        ))
        .await
        .unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("403") && text.contains("10000 Authentication error"),
        "{text}"
    );
}
