//! What the conformance suite does not cover: the settings, the account chosen by fulldomain,
//! the rolling need, and acme-dns's errors named.

use cachedaddy_api::{Dns01Provider, Error, HumanDuration, TxtRecord};
use cachedaddy_conformance::dns01::value;

use crate::fake::FakeAcmeDns;
use crate::{AcmeDns, Config};

#[test]
fn settings_are_checked_and_parse_as_register_answers() {
    let parsed: Config = toml::from_str(
        r#"
        server = "https://acme-dns.example.org"
        [[accounts]]
        fulldomain = "d420c923.acme-dns.example.org"
        subdomain = "d420c923"
        username = "eabcdb41"
        password = "pbAXVjlIOE01xbut7YnAbkhMQIkcwoHO0ek2j4Q0"
        "#,
    )
    .unwrap();
    assert_eq!(
        parsed.timeout,
        HumanDuration(std::time::Duration::from_secs(10))
    );
    assert!(AcmeDns::new(parsed.clone()).is_ok());
    let mut none = parsed.clone();
    none.accounts.clear();
    assert!(matches!(AcmeDns::new(none), Err(Error::Invalid(m)) if m.contains("accounts")));
    let mut twice = parsed.clone();
    twice.accounts.push(twice.accounts[0].clone());
    assert!(matches!(AcmeDns::new(twice), Err(Error::Invalid(m)) if m.contains("twice")));
    let mut ftp = parsed;
    ftp.server = "ftp://acme-dns.example.org".to_owned();
    assert!(AcmeDns::new(ftp).is_err());
}

#[tokio::test]
async fn the_account_is_the_one_the_cname_leads_to_and_values_roll() {
    let fake = FakeAcmeDns::start().await;
    let first = fake.register("aaaa.acme.example.test");
    let second = fake.register("bbbb.acme.example.test");
    let provider = AcmeDns::new(Config {
        server: fake.server.clone(),
        accounts: vec![first, second],
        timeout: HumanDuration(std::time::Duration::from_secs(2)),
    })
    .unwrap();
    assert_eq!(provider.needs().rolling, Some(2));
    let record = |name: &str, text: &str| TxtRecord {
        name: name.to_owned(),
        zone: "acme.example.test.".to_owned(),
        value: value(text),
    };
    provider
        .create(record("BBBB.acme.example.test.", "one"))
        .await
        .unwrap();
    assert_eq!(fake.values("bbbb.acme.example.test"), [value("one")]);
    assert_eq!(fake.values("aaaa.acme.example.test"), Vec::<String>::new());
    // A third value pushes the first out; delete does nothing.
    provider
        .create(record("bbbb.acme.example.test.", "two"))
        .await
        .unwrap();
    let id = provider
        .create(record("bbbb.acme.example.test.", "three"))
        .await
        .unwrap();
    assert_eq!(
        fake.values("bbbb.acme.example.test"),
        [value("two"), value("three")]
    );
    provider
        .delete(record("bbbb.acme.example.test.", "three"), id)
        .await
        .unwrap();
    assert_eq!(
        fake.values("bbbb.acme.example.test"),
        [value("two"), value("three")]
    );
    // A name no account has: the error says to register and CNAME.
    let error = provider
        .create(record("_acme-challenge.cache.example.test.", "x"))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Error::Invalid(m) if m.contains("CNAME")),
        "{error:?}"
    );
}

#[tokio::test]
async fn acme_dns_s_errors_are_named() {
    let fake = FakeAcmeDns::start().await;
    let account = fake.register("aaaa.acme.example.test");
    let provider = AcmeDns::new(Config {
        server: fake.server.clone(),
        accounts: vec![account],
        timeout: HumanDuration(std::time::Duration::from_secs(2)),
    })
    .unwrap();
    // acme-dns takes only 43-character values.
    let error = provider
        .create(TxtRecord {
            name: "aaaa.acme.example.test.".to_owned(),
            zone: "acme.example.test.".to_owned(),
            value: "short".to_owned(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Error::Invalid(m) if m.contains("400") && m.contains("bad_txt")),
        "{error:?}"
    );
}
