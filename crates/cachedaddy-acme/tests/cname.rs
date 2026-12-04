//! A certificate's challenge name whose CNAME leads into a challenge zone of its own, in
//! process: the resolvers (a fake authoritative server holding both zones) serve
//! `_acme-challenge.cache.example.org` as a CNAME to `cache.challenge.example.net`, and the
//! provider's credentials see only `challenge.example.net`. For Cloudflare and Route 53 (fakes of
//! their APIs, whose changes the fake DNS server serves), the name and its wildcard put two
//! records at the CNAME's target, side by side, in the challenge zone; the core waits on the
//! challenge zone's nameservers; no zone lookup ever names `example.org`; and both records are
//! deleted afterwards.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cachedaddy_acme::config::Acme;
use cachedaddy_acme::dns;
use cachedaddy_acme::order::{self, Published};
use cachedaddy_api::{Dns01Provider, HumanDuration, Secret};
use cachedaddy_dns_cloudflare::fake::{FakeCloudflare, TOKEN};
use cachedaddy_dns_rfc2136::testing::{FakeDns, Zone};
use cachedaddy_dns_route53::fake::{ACCESS_KEY, FakeRoute53, SECRET};
use cachedaddy_dns_route53::sigv4::Credentials;
use hickory_proto::rr::Name;

const DOMAIN: &str = "cache.example.org";
const TARGET: &str = "cache.challenge.example.net.";
const CHALLENGE_ZONE: &str = "challenge.example.net.";
/// Where the challenge zone's nameserver is, apart from the certificate names' zone's
/// (127.0.0.1): the servers the core waits on show which zone it asked.
const CHALLENGE_NS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 53);

/// The resolvers: `example.org` with the CNAME, and the challenge zone.
async fn resolvers() -> FakeDns {
    let dns = FakeDns::start_zones(&["example.org", "challenge.example.net"], None).await;
    dns.lock().cnames.insert(
        "_acme-challenge.cache.example.org.".to_owned(),
        TARGET.to_owned(),
    );
    dns.lock()
        .addresses
        .insert("ns.challenge.example.net.".to_owned(), CHALLENGE_NS);
    dns
}

/// A hook putting a provider's changes into the fake DNS server.
fn serve_in(dns: &FakeDns) -> impl Fn(&str, Vec<String>) + Send + Sync + 'static {
    let state: Arc<Mutex<Zone>> = Arc::clone(&dns.state);
    move |name, values| {
        let mut name = name.to_ascii_lowercase();
        if !name.ends_with('.') {
            name.push('.');
        }
        let mut zone = state.lock().unwrap_or_else(PoisonError::into_inner);
        if values.is_empty() {
            zone.txt.remove(&name);
        } else {
            zone.txt.insert(name, values);
        }
    }
}

fn acme(dns: &FakeDns) -> Acme {
    Acme {
        directory: "https://ca.example.org/directory".to_owned(),
        accept_terms: true,
        contact: Vec::new(),
        ca_file: None,
        resolvers: vec![dns.address],
        nameservers: Vec::new(),
        propagation_timeout: HumanDuration(Duration::from_secs(5)),
        follow_cname: true,
    }
}

fn value(label: &str) -> String {
    cachedaddy_conformance::dns01::value(label)
}

fn sorted(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values
}

/// Presents the name's and the wildcard's challenges (both `_acme-challenge.cache.example.org`)
/// through `provider`, checks where they went and that both are served, cleans up, and returns
/// the servers the core would wait on.
async fn present_both(
    dns: &FakeDns,
    provider: &dyn Dns01Provider,
    held: impl Fn() -> Vec<String>,
) -> Vec<SocketAddr> {
    let acme = acme(dns);
    let published = Published::default();
    let (apex, wildcard) = (value("apex"), value("wildcard"));
    let (record, servers) =
        order::publish(&acme, &acme.resolvers, provider, DOMAIN, &apex, &published)
            .await
            .unwrap();
    assert_eq!(record.name, TARGET);
    assert_eq!(record.zone, CHALLENGE_ZONE);
    // `*.cache.example.org`'s challenge is for `cache.example.org` too: the same name.
    let (second, again) = order::publish(
        &acme,
        &acme.resolvers,
        provider,
        DOMAIN,
        &wildcard,
        &published,
    )
    .await
    .unwrap();
    assert_eq!((second.name.as_str(), &again), (TARGET, &servers));
    // Side by side at the target, at the provider and in the DNS.
    assert_eq!(held(), sorted(vec![apex.clone(), wildcard.clone()]));
    let target = Name::from_ascii(TARGET).unwrap();
    for wanted in [&apex, &wildcard] {
        dns::wait_visible(&[dns.address], &target, wanted, Duration::from_secs(2))
            .await
            .unwrap();
    }
    // Both deleted.
    order::clean_up(provider, &published).await;
    assert_eq!(held(), Vec::<String>::new());
    assert_eq!(dns.txt(TARGET), Vec::<String>::new());
    servers
}

#[tokio::test]
async fn cloudflare_writes_at_the_cname_target_with_a_token_for_the_challenge_zone_only() {
    let dns = resolvers().await;
    // The token sees one zone: the challenge zone.
    let cloudflare = FakeCloudflare::start("challenge.example.net");
    cloudflare.on_change(serve_in(&dns));
    let provider = cachedaddy_dns_cloudflare::Cloudflare::new(cachedaddy_dns_cloudflare::Config {
        api_token: Secret::new(TOKEN.to_owned()),
        zone_id: None,
        ttl: 60,
        timeout: HumanDuration(Duration::from_secs(2)),
        endpoint: cloudflare.endpoint.clone(),
    })
    .unwrap();
    let servers = present_both(&dns, &provider, || {
        sorted(cloudflare.values("cache.challenge.example.net"))
    })
    .await;
    // The challenge zone's nameserver, not example.org's.
    assert_eq!(servers, [SocketAddr::from((CHALLENGE_NS, 53))]);
    let lookups: Vec<String> = cloudflare
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("GET /client/v4/zones?"))
        .collect();
    assert_ne!(lookups, Vec::<String>::new());
    assert!(
        lookups
            .iter()
            .all(|call| call == "GET /client/v4/zones?name=challenge.example.net"),
        "{lookups:?}"
    );
}

#[tokio::test]
async fn route_53_writes_at_the_cname_target_in_the_challenge_zone_s_hosted_zone() {
    let dns = resolvers().await;
    let route53 = FakeRoute53::start(CHALLENGE_ZONE);
    route53.on_change(serve_in(&dns));
    let provider = cachedaddy_dns_route53::Route53::new(
        toml::from_str(&format!("endpoint = \"{}\"", route53.endpoint)).unwrap(),
        Credentials {
            access_key_id: ACCESS_KEY.to_owned(),
            secret_access_key: SECRET.to_owned(),
            session_token: None,
        },
    )
    .unwrap();
    let servers = present_both(&dns, &provider, || sorted(route53.values(TARGET))).await;
    // Route 53 reports propagation itself (INSYNC): no nameservers to wait on.
    assert_eq!(servers, Vec::<SocketAddr>::new());
    let lookups: Vec<String> = route53
        .calls()
        .into_iter()
        .filter(|call| call.contains("hostedzonesbyname"))
        .collect();
    assert_ne!(lookups, Vec::<String>::new());
    assert!(
        lookups
            .iter()
            .all(|call| call.contains("dnsname=challenge.example.net.")
                && !call.contains("example.org")),
        "{lookups:?}"
    );
    // The IAM actions the flow needs: the set is read before a value joins or leaves it, and the
    // change is polled until INSYNC; the lookup only without `hosted_zone_id`.
    let actions: std::collections::BTreeSet<&str> = route53
        .calls()
        .iter()
        .map(
            |call| match call.split_once('?').map_or(call.as_str(), |(path, _)| path) {
                "GET /2013-04-01/hostedzonesbyname" => "route53:ListHostedZonesByName",
                c if c.starts_with("GET /2013-04-01/hostedzone/") => {
                    "route53:ListResourceRecordSets"
                }
                c if c.starts_with("POST /2013-04-01/hostedzone/") => {
                    "route53:ChangeResourceRecordSets"
                }
                c if c.starts_with("GET /2013-04-01/change/") => "route53:GetChange",
                other => panic!("an unexpected call: {other}"),
            },
        )
        .collect();
    assert_eq!(
        actions.into_iter().collect::<Vec<_>>(),
        [
            "route53:ChangeResourceRecordSets",
            "route53:GetChange",
            "route53:ListHostedZonesByName",
            "route53:ListResourceRecordSets",
        ]
    );
}

#[tokio::test]
async fn with_a_zone_id_cloudflare_asks_for_the_challenge_zone_s_records_alone() {
    let dns = resolvers().await;
    let cloudflare = FakeCloudflare::start("challenge.example.net");
    cloudflare.on_change(serve_in(&dns));
    let provider = cachedaddy_dns_cloudflare::Cloudflare::new(cachedaddy_dns_cloudflare::Config {
        api_token: Secret::new(TOKEN.to_owned()),
        zone_id: Some(cachedaddy_dns_cloudflare::fake::ZONE_ID.to_owned()),
        ttl: 60,
        timeout: HumanDuration(Duration::from_secs(2)),
        endpoint: cloudflare.endpoint.clone(),
    })
    .unwrap();
    present_both(&dns, &provider, || {
        sorted(cloudflare.values("cache.challenge.example.net"))
    })
    .await;
    // Only the zone's DNS records (Zone:DNS:Edit); no zone listing (Zone:Zone:Read).
    let records = format!(
        "/client/v4/zones/{}/dns_records",
        cachedaddy_dns_cloudflare::fake::ZONE_ID
    );
    let calls = cloudflare.calls();
    assert!(
        calls
            .iter()
            .all(|call| call.split_once(' ').unwrap().1.starts_with(&records)),
        "{calls:?}"
    );
}

#[tokio::test]
async fn the_cname_is_followed_again_at_every_order() {
    let dns = resolvers().await;
    let cloudflare = FakeCloudflare::start("challenge.example.net");
    cloudflare.on_change(serve_in(&dns));
    let provider = cachedaddy_dns_cloudflare::Cloudflare::new(cachedaddy_dns_cloudflare::Config {
        api_token: Secret::new(TOKEN.to_owned()),
        zone_id: None,
        ttl: 60,
        timeout: HumanDuration(Duration::from_secs(2)),
        endpoint: cloudflare.endpoint.clone(),
    })
    .unwrap();
    let acme = acme(&dns);
    let place = |value: String| {
        let (acme, provider) = (&acme, &provider);
        async move {
            let published = Published::default();
            let (record, _) =
                order::publish(acme, &acme.resolvers, provider, DOMAIN, &value, &published)
                    .await
                    .unwrap();
            order::clean_up(provider, &published).await;
            record.name
        }
    };
    assert_eq!(place(value("first")).await, TARGET);
    // The CNAME moves to another name: the next order writes there.
    dns.lock().cnames.insert(
        "_acme-challenge.cache.example.org.".to_owned(),
        "moved.challenge.example.net.".to_owned(),
    );
    assert_eq!(place(value("second")).await, "moved.challenge.example.net.");
}
