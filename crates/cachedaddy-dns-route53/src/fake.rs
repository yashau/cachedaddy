//! A fake of Route 53's API, in process, for the tests (and other crates' tests, with the feature
//! `testing`): one hosted zone, its TXT record sets, changes that are `PENDING` once and then
//! `INSYNC`, and every request's `SigV4` signature checked against the secret it knows (so the
//! provider's signing of real requests is tested, not just the vectors). A hook
//! ([`FakeRoute53::on_change`]) hands every change to a test, so a fake DNS server can serve the
//! records.

#![allow(
    clippy::too_many_lines,
    clippy::format_collect,
    reason = "a test double: one router, building small XML answers"
)]

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use cachedaddy_conformance::serve::FakePort;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;

use crate::sigv4::{self, Credentials, Unsigned};
use crate::xml;

/// The access key the fake knows.
pub const ACCESS_KEY: &str = "AKIDFAKEROUTE53";

/// Its secret.
pub const SECRET: &str = "fake/secret/key";

/// The hosted zone's id.
pub const ZONE_ID: &str = "Z0FAKE000000000000000";

/// What [`FakeRoute53::on_change`] calls.
type Hook = Arc<dyn Fn(&str, Vec<String>) + Send + Sync>;

#[derive(Default)]
struct State {
    /// TXT record sets by name (lowercase, with its dot): TTL and values as sent (quoted).
    sets: BTreeMap<String, (u32, Vec<String>)>,
    /// Changes by id: how many times each was asked about.
    changes: HashMap<String, u32>,
    next: u64,
    calls: Vec<String>,
    hook: Option<Hook>,
}

impl State {
    /// Hands the values now at `name` to the hook.
    fn changed(&self, name: &str) {
        if let Some(hook) = &self.hook {
            hook(
                name,
                self.sets.get(name).map_or_else(Vec::new, |(_, values)| {
                    values
                        .iter()
                        .map(|v| v.trim_matches('"').to_owned())
                        .collect()
                }),
            );
        }
    }
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("sets", &self.sets)
            .field("calls", &self.calls)
            .finish_non_exhaustive()
    }
}

/// A name's labels reversed (`net.example.challenge`), the order Route 53 lists its zones in.
fn reversed(name: &str) -> Vec<String> {
    name.trim_end_matches('.')
        .split('.')
        .rev()
        .map(str::to_ascii_lowercase)
        .collect()
}

/// A running fake.
#[derive(Debug)]
pub struct FakeRoute53 {
    /// Its base URL, as `endpoint`.
    pub endpoint: String,
    zone: String,
    state: Arc<Mutex<State>>,
    port: FakePort,
}

fn xml_answer(status: StatusCode, body: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "text/xml")
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

fn error(status: StatusCode, code: &str, message: &str) -> Response<Full<Bytes>> {
    xml_answer(
        status,
        format!(
            "<?xml version=\"1.0\"?><ErrorResponse><Error><Type>Sender</Type><Code>{code}</Code>\
             <Message>{message}</Message></Error><RequestId>fake</RequestId></ErrorResponse>"
        ),
    )
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query(uri: &http::Uri) -> Vec<(String, String)> {
    uri.query()
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect()
}

/// `20150830T123600Z` as a time.
fn parse_amz_date(text: &str) -> Option<SystemTime> {
    let n = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(4..6)?, n(6..8)?);
    let (hh, mm, ss) = (n(9..11)?, n(11..13)?, n(13..15)?);
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = u64::try_from(days * 86_400 + hh * 3600 + mm * 60 + ss).ok()?;
    Some(UNIX_EPOCH + Duration::from_secs(secs))
}

impl FakeRoute53 {
    /// Starts a fake holding the hosted zone `zone` (with its dot).
    ///
    /// # Panics
    ///
    /// If it cannot bind.
    #[must_use]
    pub fn start(zone: &str) -> Self {
        let (port, listener) = FakePort::bind();
        let state = Arc::new(Mutex::new(State::default()));
        let fake = Self {
            endpoint: format!("http://{}", port.address()),
            zone: zone.to_owned(),
            state: Arc::clone(&state),
            port,
        };
        let zone = zone.to_owned();
        let connections = fake.port.tasks();
        fake.port.tasks().spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    continue;
                };
                let (state, zone) = (Arc::clone(&state), zone.clone());
                let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                    let (state, zone) = (Arc::clone(&state), zone.clone());
                    async move { Ok::<_, Infallible>(handle(&state, &zone, request).await) }
                });
                connections.spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(tcp), service)
                        .await;
                });
            }
        });
        fake
    }

    /// Calls `hook` with a name (lowercase, with its dot) and the TXT values there (unquoted)
    /// after every change at that name.
    pub fn on_change(&self, hook: impl Fn(&str, Vec<String>) + Send + Sync + 'static) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .hook = Some(Arc::new(hook));
    }

    /// The TXT values at `name`, unquoted.
    #[must_use]
    pub fn values(&self, name: &str) -> Vec<String> {
        let mut name = name.to_ascii_lowercase();
        if !name.ends_with('.') {
            name.push('.');
        }
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sets
            .get(&name)
            .map_or_else(Vec::new, |(_, values)| {
                values
                    .iter()
                    .map(|v| v.trim_matches('"').to_owned())
                    .collect()
            })
    }

    /// The calls so far, as `METHOD /path` or `METHOD /path?query`.
    #[must_use]
    pub fn calls(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calls
            .clone()
    }

    /// Stops answering, and returns once it has: the listener and every open connection are
    /// closed, and its port refuses connections.
    pub async fn go_away(&self) {
        self.port.go_away().await;
    }

    /// Its zone, with its dot.
    #[must_use]
    pub fn zone(&self) -> &str {
        &self.zone
    }
}

/// Whether `parts` and `body` carry a valid signature by the fake's key.
fn signed(parts: &http::request::Parts, body: &[u8]) -> Result<(), &'static str> {
    let header = |name: &str| parts.headers.get(name).and_then(|v| v.to_str().ok());
    let authorization = header("authorization").ok_or("MissingAuthenticationToken")?;
    if !authorization.contains(&format!("Credential={ACCESS_KEY}/")) {
        return Err("InvalidClientTokenId");
    }
    let time = header("x-amz-date")
        .and_then(parse_amz_date)
        .ok_or("IncompleteSignature")?;
    let mut headers = vec![("host".to_owned(), header("host").unwrap_or("").to_owned())];
    if let Some(kind) = header("content-type") {
        headers.push(("content-type".to_owned(), kind.to_owned()));
    }
    let expected = sigv4::sign(
        &Credentials {
            access_key_id: ACCESS_KEY.to_owned(),
            secret_access_key: SECRET.to_owned(),
            session_token: None,
        },
        "us-east-1",
        "route53",
        &Unsigned {
            method: parts.method.as_str(),
            path: parts.uri.path(),
            query: &query(&parts.uri),
            headers: &headers,
            body,
        },
        false,
        time,
    );
    let expected = &expected
        .iter()
        .find(|(n, _)| n == "authorization")
        .unwrap()
        .1;
    if expected == authorization {
        Ok(())
    } else {
        Err("SignatureDoesNotMatch")
    }
}

async fn handle(
    state: &Mutex<State>,
    zone: &str,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let (parts, body) = request.into_parts();
    let body = body
        .collect()
        .await
        .map_or_else(|_| Bytes::new(), http_body_util::Collected::to_bytes);
    let path = parts.uri.path().to_owned();
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .calls
        .push(format!("{} {}", parts.method, parts.uri));
    if let Err(code) = signed(&parts, &body) {
        return error(
            StatusCode::FORBIDDEN,
            code,
            "The request signature we calculated does not match",
        );
    }
    let params: HashMap<String, String> = query(&parts.uri).into_iter().collect();
    let rrset = format!("/2013-04-01/hostedzone/{ZONE_ID}/rrset");
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    match (parts.method, path.as_str()) {
        (Method::GET, "/2013-04-01/hostedzonesbyname") => {
            let wanted = params.get("dnsname").cloned().unwrap_or_default();
            // As Route 53: the zones from `dnsname` on, in the order of their reversed labels,
            // so the one zone is listed for any name ordered before it, its own or not.
            let zones = if reversed(zone) >= reversed(&wanted) {
                format!(
                    "<HostedZone><Id>/hostedzone/{ZONE_ID}</Id><Name>{zone}</Name></HostedZone>"
                )
            } else {
                String::new()
            };
            xml_answer(
                StatusCode::OK,
                format!(
                    "<ListHostedZonesByNameResponse><HostedZones>{zones}</HostedZones></ListHostedZonesByNameResponse>"
                ),
            )
        }
        (Method::GET, p) if p == rrset => {
            let wanted = params
                .get("name")
                .cloned()
                .unwrap_or_default()
                .to_ascii_lowercase();
            // Record sets from `name` on, in order; the provider asks for one.
            let sets: String = state
                .sets
                .range(wanted..)
                .take(1)
                .map(|(name, (ttl, values))| {
                    let records: String = values
                        .iter()
                        .map(|v| {
                            format!(
                                "<ResourceRecord><Value>{}</Value></ResourceRecord>",
                                xml::escape(v)
                            )
                        })
                        .collect();
                    format!(
                        "<ResourceRecordSet><Name>{name}</Name><Type>TXT</Type><TTL>{ttl}</TTL>\
                         <ResourceRecords>{records}</ResourceRecords></ResourceRecordSet>"
                    )
                })
                .collect();
            xml_answer(
                StatusCode::OK,
                format!(
                    "<ListResourceRecordSetsResponse><ResourceRecordSets>{sets}</ResourceRecordSets></ListResourceRecordSetsResponse>"
                ),
            )
        }
        (Method::POST, p) if p == rrset => {
            let text = String::from_utf8_lossy(&body).into_owned();
            let (Some(action), Some(name), Some(ttl)) = (
                xml::text(&text, "Action"),
                xml::text(&text, "Name"),
                xml::text(&text, "TTL").and_then(|t| t.parse::<u32>().ok()),
            ) else {
                return error(StatusCode::BAD_REQUEST, "InvalidInput", "Invalid XML");
            };
            let name = name.to_ascii_lowercase();
            if !(name == zone || name.ends_with(&format!(".{zone}"))) {
                return error(
                    StatusCode::BAD_REQUEST,
                    "InvalidChangeBatch",
                    "not in the zone",
                );
            }
            let values = xml::texts(&text, "Value");
            match action.as_str() {
                // As Route 53, a record set needs at least one record.
                "UPSERT" if values.is_empty() => {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "InvalidChangeBatch",
                        "ResourceRecordSet must contain at least one ResourceRecord",
                    );
                }
                "UPSERT" => {
                    state.sets.insert(name.clone(), (ttl, values));
                    state.changed(&name);
                }
                "DELETE" => {
                    if state.sets.get(&name) != Some(&(ttl, values)) {
                        return error(
                            StatusCode::BAD_REQUEST,
                            "InvalidChangeBatch",
                            "Tried to delete resource record set but it was not found or the values did not match",
                        );
                    }
                    state.sets.remove(&name);
                    state.changed(&name);
                }
                _ => return error(StatusCode::BAD_REQUEST, "InvalidInput", "Invalid action"),
            }
            state.next += 1;
            let id = format!("C{:012}", state.next);
            state.changes.insert(id.clone(), 0);
            xml_answer(
                StatusCode::OK,
                format!(
                    "<ChangeResourceRecordSetsResponse><ChangeInfo><Id>/change/{id}</Id>\
                     <Status>PENDING</Status></ChangeInfo></ChangeResourceRecordSetsResponse>"
                ),
            )
        }
        (Method::GET, p) if p.starts_with("/2013-04-01/change/") => {
            let id = p.trim_start_matches("/2013-04-01/change/").to_owned();
            let Some(asked) = state.changes.get_mut(&id) else {
                return error(StatusCode::NOT_FOUND, "NoSuchChange", "No such change");
            };
            *asked += 1;
            // Pending the first time it is asked about, in sync after.
            let status = if *asked > 1 { "INSYNC" } else { "PENDING" };
            xml_answer(
                StatusCode::OK,
                format!(
                    "<GetChangeResponse><ChangeInfo><Id>/change/{id}</Id><Status>{status}</Status></ChangeInfo></GetChangeResponse>"
                ),
            )
        }
        _ => error(StatusCode::NOT_FOUND, "NoSuchResource", "Not found"),
    }
}
