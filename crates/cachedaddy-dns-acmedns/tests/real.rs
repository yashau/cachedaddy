//! The provider against a real acme-dns, where `CACHEDADDY_TEST_ACMEDNS` names its API
//! (`http://127.0.0.1:8053`) and `CACHEDADDY_TEST_ACMEDNS_DNS` its DNS (`127.0.0.1:5354`); it
//! passes without doing anything elsewhere. On the test VMs only: a run registers an account,
//! presents a name's and its wildcard's values, and asks acme-dns's DNS for them.

use std::net::SocketAddr;
use std::time::Duration;

use cachedaddy_api::{Dns01Provider, HumanDuration, Secret, TxtRecord};
use cachedaddy_conformance::dns01::value;
use cachedaddy_dns_acmedns::{Account, AcmeDns, Config};
use hickory_proto::op::{Message, Query};
use hickory_proto::rr::{Name, RData, RecordType};

async fn register(server: &str) -> Account {
    let output = tokio::process::Command::new("curl")
        .args(["-sSf", "-X", "POST", &format!("{server}/register")])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    Account {
        fulldomain: answer["fulldomain"].as_str().unwrap().to_owned(),
        subdomain: answer["subdomain"].as_str().unwrap().to_owned(),
        username: answer["username"].as_str().unwrap().to_owned(),
        password: Secret::new(answer["password"].as_str().unwrap().to_owned()),
    }
}

async fn txt(dns: SocketAddr, name: &str) -> Vec<String> {
    let mut query = Message::query();
    query.add_query(Query::query(
        Name::from_ascii(name).unwrap(),
        RecordType::TXT,
    ));
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket.send_to(&query.to_vec().unwrap(), dns).await.unwrap();
    let mut buffer = vec![0; 4096];
    let (read, _) = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    let answer = Message::from_vec(&buffer[..read]).unwrap();
    let mut values: Vec<String> = answer
        .answers
        .iter()
        .filter_map(|record| match &record.data {
            RData::TXT(txt) => Some(
                txt.txt_data
                    .iter()
                    .map(|part| String::from_utf8_lossy(part).into_owned())
                    .collect(),
            ),
            _ => None,
        })
        .collect();
    values.sort();
    values
}

#[tokio::test]
async fn a_real_acme_dns_serves_what_was_presented() {
    let (Ok(server), Ok(dns)) = (
        std::env::var("CACHEDADDY_TEST_ACMEDNS"),
        std::env::var("CACHEDADDY_TEST_ACMEDNS_DNS"),
    ) else {
        return;
    };
    let dns: SocketAddr = dns.parse().unwrap();
    let account = register(&server).await;
    let fulldomain = format!("{}.", account.fulldomain);
    let provider = AcmeDns::new(Config {
        server,
        accounts: vec![account],
        timeout: HumanDuration(Duration::from_secs(5)),
    })
    .unwrap();
    let record = |text: &str| TxtRecord {
        name: fulldomain.clone(),
        zone: String::new(),
        value: value(text),
    };
    provider.create(record("apex")).await.unwrap();
    provider.create(record("wildcard")).await.unwrap();
    let mut expected = vec![value("apex"), value("wildcard")];
    expected.sort();
    assert_eq!(txt(dns, &fulldomain).await, expected);
}
