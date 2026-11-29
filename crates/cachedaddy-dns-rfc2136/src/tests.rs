//! The provider against the fake server: signed updates applied, beside other records and by
//! value; a wrong key, an unsigned update and a refusal each failing with the server's answer.

use cachedaddy_api::{Dns01Provider, Error, HumanDuration, RecordId, Secret, TxtRecord};

use crate::testing::{FakeDns, Key};
use crate::{Algorithm, Config, Rfc2136};

fn key(algorithm: Algorithm) -> Key {
    Key {
        name: "cachedaddy-acme.".to_owned(),
        algorithm,
        secret: (0..32).collect(),
    }
}

fn config(server: &FakeDns, key: Option<&Key>) -> Config {
    Config {
        server: server.address.to_string(),
        zone: None,
        tsig_key: key.map(|k| k.name.clone()),
        tsig_algorithm: key.map_or(Algorithm::HmacSha256, |k| k.algorithm),
        tsig_secret: key.map(|k| Secret::new(k.base64())),
        unsigned: key.is_none(),
        ttl: 60,
        timeout: HumanDuration(std::time::Duration::from_secs(5)),
    }
}

fn record(value: &str) -> TxtRecord {
    TxtRecord {
        name: "_acme-challenge.cache.example.test.".to_owned(),
        zone: "example.test.".to_owned(),
        value: value.to_owned(),
    }
}

#[tokio::test]
async fn signed_updates_add_and_delete_one_record_each() {
    for algorithm in [
        Algorithm::HmacSha256,
        Algorithm::HmacSha384,
        Algorithm::HmacSha512,
    ] {
        let key = key(algorithm);
        let server = FakeDns::start("example.test", Some(key.clone())).await;
        let provider = Rfc2136::new(&config(&server, Some(&key))).unwrap();
        // A name and its wildcard share the challenge name: both records live side by side.
        let apex = provider.create(record("apex-value")).await.unwrap();
        let wildcard = provider.create(record("wildcard-value")).await.unwrap();
        assert_eq!(apex, RecordId("example.test.".to_owned()));
        assert_eq!(
            server.txt("_acme-challenge.cache.example.test"),
            ["apex-value", "wildcard-value"],
            "{algorithm:?}"
        );
        provider
            .delete(record("apex-value"), apex.clone())
            .await
            .unwrap();
        assert_eq!(
            server.txt("_acme-challenge.cache.example.test"),
            ["wildcard-value"]
        );
        // Deleting what is already gone succeeds.
        provider.delete(record("apex-value"), apex).await.unwrap();
        provider
            .delete(record("wildcard-value"), wildcard)
            .await
            .unwrap();
        assert_eq!(
            server.txt("_acme-challenge.cache.example.test"),
            Vec::<String>::new()
        );
        assert_eq!(server.lock().updates, 5);
        assert_eq!(server.lock().bad_signatures, 0);
    }
}

#[tokio::test]
async fn a_wrong_secret_is_refused_by_the_server() {
    let good = key(Algorithm::HmacSha256);
    let server = FakeDns::start("example.test", Some(good.clone())).await;
    let mut wrong = good.clone();
    wrong.secret = vec![7; 32];
    let provider = Rfc2136::new(&config(&server, Some(&wrong))).unwrap();
    let error = provider.create(record("v")).await.unwrap_err();
    assert!(matches!(error, Error::Unauthenticated(_)), "{error}");
    assert!(error.to_string().contains("NOTAUTH"), "{error}");
    assert!(error.to_string().contains("BadSig"), "{error}");
    assert_eq!(
        server.txt("_acme-challenge.cache.example.test"),
        Vec::<String>::new()
    );
    assert_eq!(server.lock().bad_signatures, 1);

    // Another key name: BADKEY.
    let mut other = good.clone();
    other.name = "someone-else.".to_owned();
    let provider = Rfc2136::new(&config(&server, Some(&other))).unwrap();
    let error = provider.create(record("v")).await.unwrap_err();
    assert!(error.to_string().contains("BadKey"), "{error}");
}

#[tokio::test]
async fn an_unsigned_update_is_refused_where_a_key_is_needed() {
    let server = FakeDns::start("example.test", Some(key(Algorithm::HmacSha256))).await;
    let provider = Rfc2136::new(&config(&server, None)).unwrap();
    let error = provider.create(record("v")).await.unwrap_err();
    assert!(matches!(error, Error::Unauthenticated(_)), "{error}");
    assert!(error.to_string().contains("REFUSED"), "{error}");
    assert_eq!(
        server.txt("_acme-challenge.cache.example.test"),
        Vec::<String>::new()
    );

    // Where the server takes unsigned updates, `unsigned = true` works.
    let open = FakeDns::start("example.test", None).await;
    let provider = Rfc2136::new(&config(&open, None)).unwrap();
    provider.create(record("v")).await.unwrap();
    assert_eq!(open.txt("_acme-challenge.cache.example.test"), ["v"]);
}

#[tokio::test]
async fn a_refused_update_names_the_server_s_answer() {
    let key = key(Algorithm::HmacSha256);
    let server = FakeDns::start("example.test", Some(key.clone())).await;
    server.lock().refuse = true;
    let provider = Rfc2136::new(&config(&server, Some(&key))).unwrap();
    let error = provider.create(record("v")).await.unwrap_err();
    assert!(
        error.to_string().contains("refused to add a TXT record"),
        "{error}"
    );
    assert!(error.to_string().contains("REFUSED"), "{error}");
}

#[tokio::test]
async fn a_name_outside_the_zone_is_never_sent() {
    let key = key(Algorithm::HmacSha256);
    let server = FakeDns::start("example.test", Some(key.clone())).await;
    let provider = Rfc2136::new(&config(&server, Some(&key))).unwrap();
    let mut outside = record("v");
    outside.zone = "other.test.".to_owned();
    let error = provider.create(outside).await.unwrap_err();
    assert!(error.to_string().contains("is not in the zone"), "{error}");
    assert_eq!(server.lock().updates, 0);

    // A configured zone overrides the one found.
    let mut configured = config(&server, Some(&key));
    configured.zone = Some("example.test".to_owned());
    let provider = Rfc2136::new(&configured).unwrap();
    let mut found_elsewhere = record("v");
    found_elsewhere.zone = "cache.example.test.".to_owned();
    provider.create(found_elsewhere).await.unwrap();
    assert_eq!(server.txt("_acme-challenge.cache.example.test"), ["v"]);
}

#[test]
fn settings_need_a_key_or_an_explicit_unsigned() {
    let parse = |text: &str| -> Result<Config, String> {
        toml::from_str::<Config>(text).map_err(|error| error.message().to_owned())
    };
    let config = parse("server = '192.0.2.53:53'\ntsig_key = 'k'\ntsig_secret = 'AAEC'").unwrap();
    assert_eq!(config.tsig_algorithm, Algorithm::HmacSha256);
    assert_eq!(config.ttl, 60);
    let config =
        parse("server = 'ns.example:53'\nunsigned = true\ntsig_algorithm = 'hmac-sha512'").unwrap();
    assert!(config.unsigned);
    for (text, error) in [
        ("server = '192.0.2.53:53'", "or unsigned = true"),
        ("server = '192.0.2.53'\nunsigned = true", "needs a port"),
        (
            "server = 'a:53'\ntsig_key = 'k'",
            "tsig_key needs tsig_secret",
        ),
        (
            "server = 'a:53'\ntsig_secret = 'AAEC'",
            "tsig_secret needs tsig_key",
        ),
        (
            "server = 'a:53'\ntsig_key = 'k'\ntsig_secret = 'not base64!'",
            "not base64",
        ),
        (
            "server = 'a:53'\ntsig_key = 'k'\ntsig_secret = 'AAEC'\nunsigned = true",
            "takes no TSIG key",
        ),
        (
            "server = 'a:53'\nunsigned = true\ntsig_algorithm = 'hmac-md5'",
            "unknown variant",
        ),
        (
            "server = 'a:53'\nunsigned = true\nport = 53",
            "unknown field",
        ),
    ] {
        let message = parse(text).unwrap_err();
        assert!(message.contains(error), "{text}: {message}");
    }
    // The secret prints redacted.
    let config = parse("server = 'a:53'\ntsig_key = 'k'\ntsig_secret = 'AAEC'").unwrap();
    let printed = toml::to_string(&config).unwrap();
    assert!(
        printed.contains("<redacted>") && !printed.contains("AAEC"),
        "{printed}"
    );
}
