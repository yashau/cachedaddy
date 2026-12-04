//! The DNS lookups around a DNS-01 challenge, as lego, certmagic and cert-manager do them:
//! follow `_acme-challenge`'s CNAMEs, find the zone holding the name and its authoritative
//! nameservers through recursive resolvers, then ask each nameserver directly (no recursion, so
//! no cache answers) until all of them serve the record.

use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use hickory_proto::op::{Message, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, RecordType};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpStream, UdpSocket};
use tracing::debug;

/// How long one query waits for its answer.
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// How many CNAMEs a challenge name may lead through.
const MAX_CNAMES: usize = 16;

/// How often the nameservers are asked again while a record propagates.
pub const POLL: Duration = Duration::from_secs(2);

/// The system's resolvers, the `nameserver` lines of `resolv.conf` text, on port 53.
#[must_use]
pub fn system_resolvers(resolv_conf: &str) -> Vec<SocketAddr> {
    resolv_conf
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("nameserver")).then(|| words.next())?
        })
        .filter_map(|address| {
            // A scoped IPv6 address (`fe80::1%eth0`) cannot be a SocketAddr; skip it.
            address.parse::<IpAddr>().ok()
        })
        .map(|ip| SocketAddr::new(ip, 53))
        .collect()
}

/// Sends `query` to `server` and returns its answer: over UDP, then over TCP if the answer was
/// truncated (a server that refuses TCP is asked over UDP only).
///
/// # Errors
///
/// No answer in time, or one that does not parse or does not answer this query.
pub async fn ask(
    server: SocketAddr,
    name: &Name,
    kind: RecordType,
    recursion: bool,
) -> io::Result<Message> {
    let mut message = Message::query();
    message.metadata.recursion_desired = recursion;
    message.add_query(Query::query(name.clone(), kind));
    let answer = udp(server, &message).await?;
    if answer.metadata.truncation {
        return exchange_tcp(server, &message).await;
    }
    Ok(answer)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn encode(message: &Message) -> io::Result<Vec<u8>> {
    message
        .to_vec()
        .map_err(|error| invalid(format!("cannot encode a DNS message: {error}")))
}

/// Whether `answer` answers `query`: the same id and question.
fn answers(query: &Message, answer: &Message) -> bool {
    answer.metadata.id == query.metadata.id && answer.queries == query.queries
}

async fn udp(server: SocketAddr, message: &Message) -> io::Result<Message> {
    let local: SocketAddr = if server.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        ([0_u16; 8], 0).into()
    };
    let socket = UdpSocket::bind(local).await?;
    socket.connect(server).await?;
    socket.send(&encode(message)?).await?;
    let mut buffer = vec![0; 4096];
    tokio::time::timeout(QUERY_TIMEOUT, async {
        loop {
            let read = socket.recv(&mut buffer).await?;
            // Anything else arriving on the socket (a late answer, a spoof) is skipped.
            if let Ok(answer) = Message::from_vec(&buffer[..read])
                && answers(message, &answer)
            {
                return Ok(answer);
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{server} did not answer")))?
}

/// Sends `message` over TCP (two-byte length prefixes, RFC 1035 section 4.2.2) and returns the
/// first answer, unparsed: its bytes, which a TSIG check needs.
///
/// # Errors
///
/// No connection or answer in time.
pub async fn tcp_bytes(
    server: SocketAddr,
    request: &[u8],
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    let length = u16::try_from(request.len()).map_err(|_| invalid("a DNS message too long"))?;
    tokio::time::timeout(timeout, async {
        let mut stream = TcpStream::connect(server).await?;
        let mut framed = Vec::with_capacity(request.len() + 2);
        framed.extend_from_slice(&length.to_be_bytes());
        framed.extend_from_slice(request);
        stream.write_all(&framed).await?;
        let length = stream.read_u16().await?;
        let mut answer = vec![0; usize::from(length)];
        stream.read_exact(&mut answer).await?;
        Ok(answer)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{server} did not answer")))?
}

async fn exchange_tcp(server: SocketAddr, message: &Message) -> io::Result<Message> {
    let bytes = tcp_bytes(server, &encode(message)?, QUERY_TIMEOUT).await?;
    let answer = Message::from_vec(&bytes)
        .map_err(|error| invalid(format!("{server} answered with a bad message: {error}")))?;
    if !answers(message, &answer) {
        return Err(invalid(format!("{server} answered another query")));
    }
    Ok(answer)
}

/// Asks the resolvers in turn until one answers (with any response code).
async fn resolve(resolvers: &[SocketAddr], name: &Name, kind: RecordType) -> io::Result<Message> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no resolvers are configured");
    for resolver in resolvers {
        match ask(*resolver, name, kind, true).await {
            Ok(answer) if answer.metadata.response_code == ResponseCode::ServFail => {
                last = io::Error::other(format!("{resolver} answered SERVFAIL for {name} {kind}"));
            }
            Ok(answer) => return Ok(answer),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// Follows the CNAMEs from `name`, returning where they end (`name` itself without one).
///
/// # Errors
///
/// No resolver answers, the chain loops, or it is longer than 16.
pub async fn follow_cnames(resolvers: &[SocketAddr], name: &Name) -> io::Result<Name> {
    let mut current = name.clone();
    let mut seen = BTreeSet::from([current.to_lowercase()]);
    for _ in 0..MAX_CNAMES {
        let answer = resolve(resolvers, &current, RecordType::CNAME).await?;
        let next = answer.answers.iter().find_map(|record| match &record.data {
            RData::CNAME(target) if record.name.eq_ignore_root(&current) => Some(target.0.clone()),
            _ => None,
        });
        let Some(next) = next else {
            return Ok(current);
        };
        debug!(from = %current, to = %next, "following the challenge name's CNAME");
        if !seen.insert(next.to_lowercase()) {
            return Err(invalid(format!("the CNAMEs from {name} loop at {next}")));
        }
        current = next;
    }
    Err(invalid(format!(
        "more than {MAX_CNAMES} CNAMEs from {name}"
    )))
}

/// The zone holding `name`: the owner of the SOA record a resolver gives with the answer or, for
/// a name with no records of its own (a challenge name before its record exists), in the
/// authority section.
///
/// # Errors
///
/// No resolver answers, or none names a zone.
pub async fn find_zone(resolvers: &[SocketAddr], name: &Name) -> io::Result<Name> {
    let mut current = name.clone();
    loop {
        let answer = resolve(resolvers, &current, RecordType::SOA).await?;
        let soa = answer
            .answers
            .iter()
            .chain(&answer.authorities)
            .find(|record| matches!(record.data, RData::SOA(_)) && record.name.zone_of(&current));
        if let Some(soa) = soa {
            return Ok(soa.name.clone());
        }
        if current.is_root() || current.num_labels() == 0 {
            return Err(invalid(format!("no zone holds {name}")));
        }
        current = current.base_name();
    }
}

/// The addresses (port 53) of `zone`'s authoritative nameservers, from its NS records.
///
/// # Errors
///
/// No resolver answers, the zone has no NS records, or none of them has an address.
pub async fn nameservers(resolvers: &[SocketAddr], zone: &Name) -> io::Result<Vec<SocketAddr>> {
    let answer = resolve(resolvers, zone, RecordType::NS).await?;
    let hosts: Vec<Name> = answer
        .answers
        .iter()
        .filter_map(|record| match &record.data {
            RData::NS(host) => Some(host.0.clone()),
            _ => None,
        })
        .collect();
    if hosts.is_empty() {
        return Err(invalid(format!("{zone} has no NS records")));
    }
    let mut addresses = BTreeSet::new();
    for host in &hosts {
        for kind in [RecordType::A, RecordType::AAAA] {
            let answer = resolve(resolvers, host, kind).await?;
            for record in &answer.answers {
                match record.data {
                    RData::A(a) => {
                        addresses.insert(SocketAddr::new(IpAddr::V4(a.0), 53));
                    }
                    RData::AAAA(aaaa) => {
                        addresses.insert(SocketAddr::new(IpAddr::V6(aaaa.0), 53));
                    }
                    _ => {}
                }
            }
        }
    }
    let names = || {
        hosts
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    if addresses.is_empty() {
        return Err(invalid(format!(
            "none of {zone}'s nameservers ({}) has an address",
            names()
        )));
    }
    let all: Vec<SocketAddr> = addresses.into_iter().collect();
    let reachable = routable(&all, system_route);
    if reachable.is_empty() {
        return Err(invalid(format!(
            "none of {zone}'s nameservers ({}) has an address this host has a route to: {}",
            names(),
            all.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok(reachable)
}

/// Whether this host has a route to `address`: a UDP socket's `connect` asks the routing table
/// and sends nothing.
fn system_route(address: SocketAddr) -> io::Result<()> {
    let any: SocketAddr = if address.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        ([0_u16; 8], 0).into()
    };
    std::net::UdpSocket::bind(any)?.connect(address)
}

/// Of `addresses`, those `route` finds a route to. A nameserver's addresses of a family this
/// host cannot reach (an AAAA on an IPv4-only host, an A on an IPv6-only one) are left out, so
/// the wait for a record asks the nameservers by the addresses it can, rather than failing on
/// the others until it times out.
fn routable(
    addresses: &[SocketAddr],
    route: impl Fn(SocketAddr) -> io::Result<()>,
) -> Vec<SocketAddr> {
    addresses
        .iter()
        .copied()
        .filter(|&address| match route(address) {
            Ok(()) => true,
            Err(error) => {
                debug!(%address, %error, "leaving out a nameserver address this host has no route to");
                false
            }
        })
        .collect()
}

/// The TXT values `server` serves at `name`, asked without recursion; each value's strings
/// joined, as a resolver hands them to the CA.
///
/// # Errors
///
/// No answer, or an answer other than NOERROR or NXDOMAIN.
pub async fn txt_values(server: SocketAddr, name: &Name) -> io::Result<Vec<String>> {
    let answer = ask(server, name, RecordType::TXT, false).await?;
    match answer.metadata.response_code {
        ResponseCode::NoError | ResponseCode::NXDomain => {}
        code => {
            return Err(io::Error::other(format!(
                "{server} answered {code} for {name} TXT"
            )));
        }
    }
    Ok(answer
        .answers
        .iter()
        .filter_map(|record| match &record.data {
            RData::TXT(txt) if record.name.eq_ignore_root(name) => Some(
                txt.txt_data
                    .iter()
                    .map(|part| String::from_utf8_lossy(part))
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect())
}

/// Waits until every one of `servers` serves `value` at `name`, asking every [`POLL`], for at
/// most `timeout`.
///
/// # Errors
///
/// Past `timeout`, naming the servers still without it and what each answered last.
pub async fn wait_visible(
    servers: &[SocketAddr],
    name: &Name,
    value: &str,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let mut missing = Vec::new();
        for server in servers {
            match txt_values(*server, name).await {
                Ok(values) if values.iter().any(|v| v == value) => {}
                Ok(values) => missing.push(format!("{server} has {values:?}")),
                Err(error) => missing.push(format!("{server}: {error}")),
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        if tokio::time::Instant::now() + POLL > deadline {
            return Err(format!(
                "the TXT record at {name} did not reach every nameserver in {timeout:?}: {}",
                missing.join("; ")
            ));
        }
        debug!(%name, missing = ?missing, "waiting for the challenge record to propagate");
        tokio::time::sleep(POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::net::SocketAddr;

    use super::{routable, system_resolvers};

    #[test]
    fn nameserver_addresses_without_a_route_are_left_out() {
        let addresses: Vec<SocketAddr> = ["192.0.2.53:53", "[2001:db8::53]:53", "198.51.100.53:53"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        let ipv6_only = |address: SocketAddr| {
            if address.is_ipv6() {
                Ok(())
            } else {
                Err(io::Error::from(io::ErrorKind::NetworkUnreachable))
            }
        };
        assert_eq!(routable(&addresses, ipv6_only), [addresses[1]]);
        let ipv4_only = |address: SocketAddr| {
            if address.is_ipv4() {
                Ok(())
            } else {
                Err(io::Error::from(io::ErrorKind::NetworkUnreachable))
            }
        };
        assert_eq!(
            routable(&addresses, ipv4_only),
            [addresses[0], addresses[2]]
        );
    }

    #[test]
    fn resolv_conf_gives_its_nameservers() {
        let text = "# generated\nsearch example.org\nnameserver 192.0.2.53\nnameserver  2001:db8::53 \n\
                    nameserver fe80::1%eth0\noptions edns0\nnameserver\n";
        let resolvers: Vec<String> = system_resolvers(text)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(resolvers, ["192.0.2.53:53", "[2001:db8::53]:53"]);
    }
}
