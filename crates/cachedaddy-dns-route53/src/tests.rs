//! What the conformance suite does not cover: credentials' sources, waiting for `INSYNC`, the
//! hosted zone by id, the declared need, and Route 53's errors named.

use std::path::PathBuf;

use cachedaddy_api::{Dns01Provider, Error, Secret, TxtRecord};

use crate::conformance::{config, keys};
use crate::fake::{FakeRoute53, SECRET, ZONE_ID};
use crate::{Config, Environment, Route53, credentials};

fn environment(vars: &[(&str, &str)], home: Option<PathBuf>) -> Environment {
    let vars: Vec<(String, String)> = vars
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    Environment {
        var: Box::new(move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())),
        home,
    }
}

fn bare() -> Config {
    toml::from_str("").unwrap()
}

#[test]
fn credentials_come_from_settings_then_environment_then_the_shared_file() {
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().to_path_buf();
    std::fs::create_dir_all(dir.join(".aws")).unwrap();
    std::fs::write(
        dir.join(".aws/credentials"),
        "[default]\naws_access_key_id = AKIDFILE\naws_secret_access_key = file-secret\n\n\
         [acme]\naws_access_key_id=AKIDPROFILE\naws_secret_access_key=profile-secret\naws_session_token = tok\n",
    )
    .unwrap();
    let home = Some(dir.clone());
    let env_keys = [
        ("AWS_ACCESS_KEY_ID", "AKIDENV"),
        ("AWS_SECRET_ACCESS_KEY", "env-secret"),
    ];

    let mut settings = bare();
    settings.access_key_id = Some("AKIDSET".to_owned());
    settings.secret_access_key = Some(Secret::new("set-secret".to_owned()));
    assert_eq!(
        credentials(&settings, &environment(&env_keys, home.clone()))
            .unwrap()
            .access_key_id,
        "AKIDSET"
    );

    assert_eq!(
        credentials(&bare(), &environment(&env_keys, home.clone()))
            .unwrap()
            .access_key_id,
        "AKIDENV"
    );
    assert_eq!(
        credentials(&bare(), &environment(&[], home.clone()))
            .unwrap()
            .access_key_id,
        "AKIDFILE"
    );

    let from_profile = credentials(
        &bare(),
        &environment(&[("AWS_PROFILE", "acme")], home.clone()),
    )
    .unwrap();
    assert_eq!(from_profile.access_key_id, "AKIDPROFILE");
    assert_eq!(from_profile.session_token.as_deref(), Some("tok"));
    let mut named = bare();
    named.profile = Some("acme".to_owned());
    assert_eq!(
        credentials(&named, &environment(&[], home.clone()))
            .unwrap()
            .access_key_id,
        "AKIDPROFILE"
    );

    let error = credentials(&bare(), &environment(&[], Some(dir.join("nowhere")))).unwrap_err();
    assert!(
        matches!(&error, Error::Invalid(m) if m.contains("no AWS credentials")),
        "{error:?}"
    );
    let mut half = bare();
    half.access_key_id = Some("AKID".to_owned());
    assert!(credentials(&half, &environment(&[], home)).is_err());
}

#[tokio::test]
async fn a_record_is_presented_only_once_in_sync_and_the_need_is_declared() {
    let fake = FakeRoute53::start("example.test.");
    let provider = Route53::new(config(&fake), keys(SECRET)).unwrap();
    assert!(provider.needs().reports_propagation);
    let record = TxtRecord {
        name: "_acme-challenge.cache.example.test.".to_owned(),
        zone: "example.test.".to_owned(),
        value: "v".to_owned(),
    };
    provider.create(record).await.unwrap();
    // The change was asked about until INSYNC (the fake is PENDING once).
    let polls = fake
        .calls()
        .iter()
        .filter(|c| c.starts_with("GET /2013-04-01/change/"))
        .count();
    assert_eq!(polls, 2, "{:?}", fake.calls());
}

#[tokio::test]
async fn a_hosted_zone_id_skips_the_lookup() {
    let fake = FakeRoute53::start("example.test.");
    let mut settings = config(&fake);
    settings.hosted_zone_id = Some(format!("/hostedzone/{ZONE_ID}"));
    let provider = Route53::new(settings, keys(SECRET)).unwrap();
    let record = TxtRecord {
        name: "_acme-challenge.cache.example.test.".to_owned(),
        zone: "example.test.".to_owned(),
        value: "v".to_owned(),
    };
    provider.create(record).await.unwrap();
    assert!(
        !fake.calls().iter().any(|c| c.contains("hostedzonesbyname")),
        "{:?}",
        fake.calls()
    );
    assert_eq!(fake.values("_acme-challenge.cache.example.test."), ["v"]);
}

#[tokio::test]
async fn route_53_s_errors_are_named() {
    let fake = FakeRoute53::start("example.test.");
    let provider = Route53::new(config(&fake), keys("wrong")).unwrap();
    let error = provider
        .create(TxtRecord {
            name: "_acme-challenge.cache.example.test.".to_owned(),
            zone: "example.test.".to_owned(),
            value: "v".to_owned(),
        })
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("403") && error.to_string().contains("SignatureDoesNotMatch"),
        "{error}"
    );
    let unknown = Route53::new(config(&fake), keys(SECRET))
        .unwrap()
        .create(TxtRecord {
            name: "_acme-challenge.other.test.".to_owned(),
            zone: "other.test.".to_owned(),
            value: "v".to_owned(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&unknown, Error::Invalid(m) if m.contains("no hosted zone holding _acme-challenge.other.test.")
            && m.contains("looked for other.test., _acme-challenge.other.test.")),
        "{unknown:?}"
    );
}

#[tokio::test]
async fn the_hosted_zone_is_found_by_walking_up_the_record_s_name() {
    // Route 53 holds only the challenge zone; the resolvers named its parent (a split view).
    let fake = FakeRoute53::start("challenge.example.net.");
    let provider = Route53::new(config(&fake), keys(SECRET)).unwrap();
    let record = TxtRecord {
        name: "cache.challenge.example.net.".to_owned(),
        zone: "example.net.".to_owned(),
        value: "v".to_owned(),
    };
    let id = provider.create(record.clone()).await.unwrap();
    assert_eq!(fake.values("cache.challenge.example.net."), ["v"]);
    // The core's zone first, then the record's own name down; a zone listed after the name
    // asked for (Route 53 lists from `dnsname` on) is not taken for it.
    let lookups: Vec<String> = fake
        .calls()
        .into_iter()
        .filter(|call| call.contains("hostedzonesbyname"))
        .collect();
    assert_eq!(lookups.len(), 3, "{lookups:?}");
    for (call, name) in lookups.iter().zip([
        "example.net.",
        "cache.challenge.example.net.",
        "challenge.example.net.",
    ]) {
        assert!(call.contains(&format!("dnsname={name}&")), "{call}");
    }
    provider.delete(record, id).await.unwrap();
    assert_eq!(
        fake.values("cache.challenge.example.net."),
        Vec::<String>::new()
    );
}
