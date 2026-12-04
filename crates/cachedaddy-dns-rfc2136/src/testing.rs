//! A small authoritative DNS server for tests: one zone or several, answering queries over UDP
//! and TCP and taking RFC 2136 updates over TCP, checked with TSIG by hickory-proto's verifier
//! and answered signed. It stands in for BIND or Knot in process; the real servers are tested on
//! the test machines.
//!
//! It answers what a DNS-01 order asks: each zone's SOA (in the answer for the apex, in the
//! authority section below it), its NS (`ns.<zone>`) and that name's A record (127.0.0.1, or
//! what [`Zone::addresses`] says), CNAMEs it is given, and TXT records added by updates. A query
//! for another type at a CNAME is answered as a recursive resolver would: the CNAME, then what
//! its target holds when the target is in one of its zones. So it can also stand in for the
//! resolver a CA validates through, for a challenge name whose CNAME leads into another zone.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use cachedaddy_conformance::serve::FakePort;
use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::rdata::{A, CNAME, NS, SOA, TXT};
use hickory_proto::rr::{DNSClass, Name, RData, Record, RecordType, TSigResponseContext, TSigner};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UdpSocket;

use crate::Algorithm;

/// The server's state, which a test reads and changes.
#[derive(Debug, Default)]
pub struct Zone {
    /// TXT values by owner name (lowercase, with its dot).
    pub txt: BTreeMap<String, Vec<String>>,
    /// CNAMEs by owner name (lowercase, with its dot): the target.
    pub cnames: BTreeMap<String, String>,
    /// The address of a zone's nameserver `ns.<zone>` by that name (lowercase, with its dot);
    /// 127.0.0.1 when absent.
    pub addresses: BTreeMap<String, Ipv4Addr>,
    /// Updates are answered REFUSED while set.
    pub refuse: bool,
    /// How many updates were applied.
    pub updates: usize,
    /// How many updates were refused for a bad or missing signature.
    pub bad_signatures: usize,
}

/// A running fake server.
#[derive(Debug)]
pub struct FakeDns {
    /// Where it listens, the same port on UDP and TCP.
    pub address: SocketAddr,
    /// Its (first) zone, with its dot.
    pub zone: Name,
    /// Its state.
    pub state: Arc<Mutex<Zone>>,
    port: FakePort,
}

/// The TSIG key a [`FakeDns`] accepts.
#[derive(Debug, Clone)]
pub struct Key {
    /// Its name.
    pub name: String,
    /// Its algorithm.
    pub algorithm: Algorithm,
    /// Its secret, raw.
    pub secret: Vec<u8>,
}

impl Key {
    fn signer(&self) -> TSigner {
        TSigner::new(
            self.secret.clone(),
            self.algorithm.tsig(),
            Name::from_ascii(&self.name).expect("a key name"),
            300,
        )
        .expect("a supported algorithm")
    }

    /// The secret in base64, as configured.
    #[must_use]
    pub fn base64(&self) -> String {
        data_encoding::BASE64.encode(&self.secret)
    }
}

impl FakeDns {
    /// Starts a server for `zone` on 127.0.0.1, on a free port, taking updates signed with `key`
    /// (or unsigned ones, without a key).
    ///
    /// # Panics
    ///
    /// If it cannot bind.
    pub async fn start(zone: &str, key: Option<Key>) -> Self {
        Self::start_zones(&[zone], key).await
    }

    /// Starts a server for each of `zones`, as [`FakeDns::start`] does for one.
    ///
    /// # Panics
    ///
    /// If it cannot bind, or `zones` is empty.
    pub async fn start_zones(zones: &[&str], key: Option<Key>) -> Self {
        let zones: Vec<Name> = zones
            .iter()
            .map(|zone| {
                let mut zone = Name::from_ascii(zone).expect("a zone name");
                zone.set_fqdn(true);
                zone
            })
            .collect();
        let zone = zones.first().expect("a zone").clone();
        // The same port on TCP and UDP: a TCP port the system chose, whose UDP twin may be taken,
        // in which case another one is chosen.
        let (port, tcp, udp) = loop {
            let (port, tcp) = FakePort::bind();
            if let Ok(udp) = UdpSocket::bind(port.address()).await {
                break (port, tcp, udp);
            }
        };
        let state = Arc::new(Mutex::new(Zone::default()));
        let server = Arc::new(Server {
            zones,
            key: key.map(|key| key.signer()),
            state: Arc::clone(&state),
        });
        let udp_server = Arc::clone(&server);
        port.tasks().spawn(async move {
            let mut buffer = vec![0; 4096];
            loop {
                let Ok((read, peer)) = udp.recv_from(&mut buffer).await else {
                    continue;
                };
                if let Some(answer) = udp_server.answer(&buffer[..read], false) {
                    let _ = udp.send_to(&answer, peer).await;
                }
            }
        });
        let connections = port.tasks();
        port.tasks().spawn(async move {
            loop {
                let Ok((mut stream, _)) = tcp.accept().await else {
                    continue;
                };
                let server = Arc::clone(&server);
                connections.spawn(async move {
                    loop {
                        let Ok(length) = stream.read_u16().await else {
                            return;
                        };
                        let mut request = vec![0; usize::from(length)];
                        if stream.read_exact(&mut request).await.is_err() {
                            return;
                        }
                        let Some(answer) = server.answer(&request, true) else {
                            return;
                        };
                        let length = u16::try_from(answer.len()).unwrap();
                        let mut framed = length.to_be_bytes().to_vec();
                        framed.extend_from_slice(&answer);
                        if stream.write_all(&framed).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Self {
            address: port.address(),
            zone,
            state,
            port,
        }
    }

    /// Stops answering, as a server that went away, and returns once it has: every open
    /// connection is closed, a later update is refused (the TCP port stays held), and a later
    /// query gets no answer.
    pub async fn halt(&self) {
        self.port.go_away().await;
    }

    /// The TXT values at `name` now.
    #[must_use]
    pub fn txt(&self, name: &str) -> Vec<String> {
        self.lock().txt.get(&key(name)).cloned().unwrap_or_default()
    }

    /// Locks its state.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, Zone> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A name as a map key: lowercase, with its dot.
fn key(name: &str) -> String {
    let mut name = name.to_ascii_lowercase();
    if !name.ends_with('.') {
        name.push('.');
    }
    name
}

/// How many CNAMEs a query is followed through.
const MAX_CNAMES: usize = 8;

struct Server {
    zones: Vec<Name>,
    key: Option<TSigner>,
    state: Arc<Mutex<Zone>>,
}

/// `answer`, encoded, with a TSIG record made by `context` if given.
fn signed(mut answer: Message, context: Option<TSigResponseContext>) -> Vec<u8> {
    let Some(context) = context else {
        return answer.to_vec().unwrap();
    };
    let unsigned = answer.to_vec().unwrap();
    answer.set_signature(context.sign(&unsigned).unwrap());
    answer.to_vec().unwrap()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Server {
    fn lock(&self) -> std::sync::MutexGuard<'_, Zone> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn answer(&self, bytes: &[u8], tcp: bool) -> Option<Vec<u8>> {
        let request = Message::from_vec(bytes).ok()?;
        if request.metadata.message_type != MessageType::Query {
            return None;
        }
        match request.metadata.op_code {
            OpCode::Update if tcp => Some(self.update(&request, bytes)),
            OpCode::Query => Some(self.query(&request)),
            _ => {
                let answer = Message::error_msg(
                    request.metadata.id,
                    request.metadata.op_code,
                    ResponseCode::NotImp,
                );
                answer.to_vec().ok()
            }
        }
    }

    /// The zone holding `name`: the longest of its zones that does.
    fn zone_of(&self, name: &Name) -> Option<&Name> {
        self.zones
            .iter()
            .filter(|zone| zone.zone_of(name))
            .max_by_key(|zone| zone.num_labels())
    }

    fn soa(zone: &Name) -> Record {
        let ns = Name::from_ascii("ns").unwrap().append_domain(zone).unwrap();
        let admin = Name::from_ascii("hostmaster")
            .unwrap()
            .append_domain(zone)
            .unwrap();
        Record::from_rdata(
            zone.clone(),
            60,
            RData::SOA(SOA::new(ns, admin, 1, 3600, 600, 86_400, 60)),
        )
    }

    fn query(&self, request: &Message) -> Vec<u8> {
        let mut answer = Message::response(request.metadata.id, OpCode::Query);
        answer.metadata.authoritative = true;
        answer.metadata.recursion_desired = request.metadata.recursion_desired;
        answer.queries.clone_from(&request.queries);
        let Some(query) = request.queries.first() else {
            answer.metadata.response_code = ResponseCode::FormErr;
            return answer.to_vec().unwrap();
        };
        let mut name = query.name().clone();
        if self.zone_of(&name).is_none() {
            answer.metadata.response_code = ResponseCode::Refused;
            return answer.to_vec().unwrap();
        }
        let state = self.lock();
        // CNAMEs first: the CNAME itself, then, for any other type, on to its target while the
        // target is in one of the zones.
        for _ in 0..MAX_CNAMES {
            let Some(target) = state.cnames.get(&key(&name.to_ascii())) else {
                break;
            };
            let target = Name::from_ascii(target).unwrap();
            answer.add_answer(Record::from_rdata(
                name.clone(),
                60,
                RData::CNAME(CNAME(target.clone())),
            ));
            if query.query_type() == RecordType::CNAME || self.zone_of(&target).is_none() {
                return answer.to_vec().unwrap();
            }
            name = target;
        }
        let zone = self.zone_of(&name).expect("a name in a zone").clone();
        let ns = Name::from_ascii("ns")
            .unwrap()
            .append_domain(&zone)
            .unwrap();
        let owner = key(&name.to_ascii());
        let mut found = false;
        match query.query_type() {
            RecordType::TXT => {
                for value in state.txt.get(&owner).into_iter().flatten() {
                    found = true;
                    let txt = TXT::try_new(std::iter::once(value.as_bytes().to_vec())).unwrap();
                    answer.add_answer(Record::from_rdata(name.clone(), 60, RData::TXT(txt)));
                }
            }
            RecordType::SOA if name.eq_ignore_root(&zone) => {
                found = true;
                answer.add_answer(Self::soa(&zone));
            }
            RecordType::NS if name.eq_ignore_root(&zone) => {
                found = true;
                answer.add_answer(Record::from_rdata(
                    name.clone(),
                    60,
                    RData::NS(NS(ns.clone())),
                ));
            }
            RecordType::A if name.eq_ignore_root(&ns) => {
                found = true;
                let address = state
                    .addresses
                    .get(&owner)
                    .copied()
                    .unwrap_or(Ipv4Addr::LOCALHOST);
                answer.add_answer(Record::from_rdata(name.clone(), 60, RData::A(A(address))));
            }
            _ => {}
        }
        if !found {
            // The SOA tells a resolver which zone the name is in.
            answer.add_authority(Self::soa(&zone));
            let exists = name.eq_ignore_root(&zone)
                || name.eq_ignore_root(&ns)
                || state.txt.contains_key(&owner);
            if !exists {
                answer.metadata.response_code = ResponseCode::NXDomain;
            }
        }
        answer.to_vec().unwrap()
    }

    /// Checks an update's TSIG signature: the context to sign the answer with (none without a
    /// key), or the error answer.
    fn authenticate(
        &self,
        request: &Message,
        bytes: &[u8],
    ) -> Result<Option<TSigResponseContext>, Vec<u8>> {
        let id = request.metadata.id;
        let time = now();
        let Some(signer) = &self.key else {
            return Ok(None);
        };
        let Some(signature) = &request.signature else {
            self.lock().bad_signatures += 1;
            return Err(
                Message::error_msg(id, OpCode::Update, ResponseCode::Refused)
                    .to_vec()
                    .unwrap(),
            );
        };
        let answer = Message::error_msg(id, OpCode::Update, ResponseCode::NotAuth);
        if signature.name != *signer.signer_name()
            || signature.data.algorithm != *signer.algorithm()
        {
            self.lock().bad_signatures += 1;
            let context = TSigResponseContext::unknown_key(id, time, signature.name.clone());
            return Err(signed(answer, Some(context)));
        }
        match signer.verify_message_byte(bytes, None, true) {
            Ok((mac, _, range)) if range.contains(&time) => Ok(Some(TSigResponseContext::new(
                id,
                time,
                signer.clone(),
                mac,
                None,
            ))),
            _ => {
                self.lock().bad_signatures += 1;
                let context = TSigResponseContext::bad_signature(id, time, signer.clone());
                Err(signed(answer, Some(context)))
            }
        }
    }

    fn update(&self, request: &Message, bytes: &[u8]) -> Vec<u8> {
        let id = request.metadata.id;
        let context = match self.authenticate(request, bytes) {
            Ok(context) => context,
            Err(answer) => return answer,
        };
        let zone = request.queries.first().and_then(|zone| {
            (zone.query_type() == RecordType::SOA)
                .then(|| {
                    self.zones
                        .iter()
                        .find(|held| held.eq_ignore_root(zone.name()))
                })
                .flatten()
        });
        let Some(zone) = zone else {
            return signed(
                Message::error_msg(id, OpCode::Update, ResponseCode::NotZone),
                context,
            );
        };
        let mut state = self.lock();
        if state.refuse {
            drop(state);
            return signed(
                Message::error_msg(id, OpCode::Update, ResponseCode::Refused),
                context,
            );
        }
        for record in &request.authorities {
            if self.zone_of(&record.name) != Some(zone) {
                drop(state);
                return signed(
                    Message::error_msg(id, OpCode::Update, ResponseCode::NotZone),
                    context,
                );
            }
            let owner = key(&record.name.to_ascii());
            match (record.dns_class, &record.data) {
                (DNSClass::IN, RData::TXT(txt)) => {
                    let value: String = txt
                        .txt_data
                        .iter()
                        .map(|p| String::from_utf8_lossy(p))
                        .collect();
                    let values = state.txt.entry(owner).or_default();
                    if !values.contains(&value) {
                        values.push(value);
                    }
                }
                (DNSClass::NONE, RData::TXT(txt)) => {
                    let value: String = txt
                        .txt_data
                        .iter()
                        .map(|p| String::from_utf8_lossy(p))
                        .collect();
                    if let Some(values) = state.txt.get_mut(&owner) {
                        values.retain(|v| *v != value);
                        if values.is_empty() {
                            state.txt.remove(&owner);
                        }
                    }
                }
                (DNSClass::ANY, _) => {
                    state.txt.remove(&owner);
                }
                _ => {
                    drop(state);
                    return signed(
                        Message::error_msg(id, OpCode::Update, ResponseCode::FormErr),
                        context,
                    );
                }
            }
        }
        state.updates += 1;
        drop(state);
        let mut answer = Message::response(id, OpCode::Update);
        answer.queries.clone_from(&request.queries);
        signed(answer, context)
    }
}
