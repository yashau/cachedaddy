//! The lookups around a challenge against the fake authoritative server, in process: a CNAME
//! followed, the zone found from the SOA in the authority section, its nameservers from NS, and
//! the wait for a record ending when it is served and failing, by name, when it is not.

use std::time::Duration;

use cachedaddy_acme::dns;
use cachedaddy_dns_rfc2136::testing::FakeDns;
use hickory_proto::rr::Name;

fn name(text: &str) -> Name {
    Name::from_ascii(text).unwrap()
}

#[tokio::test]
async fn a_challenge_name_s_cname_is_followed() {
    let server = FakeDns::start("example.test", None).await;
    let resolvers = [server.address];
    let challenge = name("_acme-challenge.cache.example.test.");
    // No CNAME: the name itself.
    let end = dns::follow_cnames(&resolvers, &challenge).await.unwrap();
    assert_eq!(end, challenge);
    // A chain of two.
    server.lock().cnames.insert(
        "_acme-challenge.cache.example.test.".to_owned(),
        "hop.example.test.".to_owned(),
    );
    server.lock().cnames.insert(
        "hop.example.test.".to_owned(),
        "cache.challenges.example.test.".to_owned(),
    );
    let end = dns::follow_cnames(&resolvers, &challenge).await.unwrap();
    assert_eq!(end, name("cache.challenges.example.test."));
    // A loop is an error naming where it loops.
    server.lock().cnames.insert(
        "cache.challenges.example.test.".to_owned(),
        "_acme-challenge.cache.example.test.".to_owned(),
    );
    let error = dns::follow_cnames(&resolvers, &challenge)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("loop"), "{error}");
}

#[tokio::test]
async fn the_zone_and_its_nameservers_are_found() {
    let server = FakeDns::start("example.test", None).await;
    let resolvers = [server.address];
    // A challenge name with no records yet: the SOA comes in the authority section.
    let zone = dns::find_zone(&resolvers, &name("_acme-challenge.a.b.example.test."))
        .await
        .unwrap();
    assert_eq!(zone, name("example.test."));
    let nameservers = dns::nameservers(&resolvers, &zone).await.unwrap();
    assert_eq!(nameservers, ["127.0.0.1:53".parse().unwrap()]);
}

#[tokio::test]
async fn the_wait_ends_once_every_nameserver_serves_the_value() {
    let server = FakeDns::start("example.test", None).await;
    let challenge = name("_acme-challenge.cache.example.test.");
    // Not there: the wait gives up and says what the server had.
    let error = dns::wait_visible(&[server.address], &challenge, "v", Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(error.contains("did not reach every nameserver"), "{error}");
    assert!(error.contains("has []"), "{error}");
    // Another value beside it does not count; the value itself does.
    server.lock().txt.insert(
        "_acme-challenge.cache.example.test.".to_owned(),
        vec!["other".to_owned()],
    );
    assert!(
        dns::wait_visible(&[server.address], &challenge, "v", Duration::from_secs(1))
            .await
            .is_err()
    );
    server
        .lock()
        .txt
        .get_mut("_acme-challenge.cache.example.test.")
        .unwrap()
        .push("v".to_owned());
    dns::wait_visible(&[server.address], &challenge, "v", Duration::from_secs(1))
        .await
        .unwrap();
}
