//! Two replicas in one process streaming a fetch in flight from one to the other
//! ([`crate::replica`]): each its own fetcher, server and internal listener, sharing one blob
//! store, one metadata store and one coordinator whose leases name their holder's internal
//! endpoint, as the PostgreSQL coordinator's do.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{
    Acquired, BoxFuture, Coordinator, Digest, HumanDuration, Lease, LeaseKey, Result, Secret,
};
use http_body_util::{BodyExt as _, Empty};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use super::{Harness, Setup, data};
use crate::InProcessCoordinator;
use crate::handler::Handler as _;
use crate::replica::sign::{Keys, NONCE, SIGNATURE, Signed, TIME, nonce, seconds};
use crate::settings::Internal;
use crate::tests::ClosedPort;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "fedcba9876543210fedcba9876543210";

/// The leases of one replica: the shared in-process coordinator's, with each held lease naming
/// the internal endpoint of the replica that took it.
#[derive(Debug)]
struct Named {
    shared: Arc<InProcessCoordinator>,
    owners: Arc<Mutex<HashMap<LeaseKey, String>>>,
    me: String,
}

impl Coordinator for Named {
    fn acquire(&self, key: LeaseKey) -> BoxFuture<'_, Result<Acquired>> {
        Box::pin(async move {
            let acquired = self.shared.acquire(key.clone()).await?;
            let mut owners = self.owners.lock().unwrap();
            Ok(match acquired {
                Acquired::Granted(lease) => {
                    owners.insert(key, self.me.clone());
                    Acquired::Granted(lease)
                }
                Acquired::Held { .. } => Acquired::Held {
                    owner: owners.get(&key).cloned().unwrap_or_default(),
                },
            })
        })
    }
    fn renew(&self, lease: Lease) -> BoxFuture<'_, Result<Option<Lease>>> {
        self.shared.renew(lease)
    }
    fn release(&self, lease: Lease) -> BoxFuture<'_, Result<()>> {
        self.shared.release(lease)
    }
    fn reading(&self, digest: Digest) -> BoxFuture<'_, Result<bool>> {
        self.shared.reading(digest)
    }
}

/// A socket for an internal listener, bound to a free port and held until the listener takes
/// it: the listener must name its port before it starts (other replicas dial it), and a port
/// only picked and let go could be taken by another test in between.
fn socket() -> (std::net::TcpListener, u16) {
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

fn internal(port: u16, secret: &str) -> Internal {
    Internal {
        address: SocketAddr::from(([127, 0, 0, 1], port)),
        advertise: None,
        secret: Secret::new(secret),
        rotating_secret: None,
        window: HumanDuration(Duration::from_secs(30)),
        allow: Vec::new(),
        tls: None,
    }
}

/// A replica's setup: `internal` if it runs an internal listener, `me` as its leases' owner.
struct Replica {
    internal: Option<Internal>,
    /// The internal listener's socket, bound already.
    socket: Option<std::net::TcpListener>,
    me: String,
}

/// A listening replica with `secret`.
fn listening(secret: &str) -> Replica {
    let (socket, port) = socket();
    Replica {
        internal: Some(internal(port, secret)),
        socket: Some(socket),
        me: format!("http://127.0.0.1:{port}"),
    }
}

/// Replicas A and B, B on A's stores, sharing one coordinator.
async fn pair(a: Replica, b: Replica) -> (Harness, Harness) {
    pair_with(a, b, Setup::default).await
}

/// [`pair`], each replica made from `base`.
async fn pair_with(a: Replica, b: Replica, base: fn() -> Setup) -> (Harness, Harness) {
    pair_each(a, b, base, base).await
}

/// [`pair`], A made from `base_a` and B from `base_b`.
async fn pair_each(
    a: Replica,
    b: Replica,
    base_a: fn() -> Setup,
    base_b: fn() -> Setup,
) -> (Harness, Harness) {
    let shared = Arc::new(InProcessCoordinator::new());
    let owners = Arc::default();
    let coordinator = |me: String| -> Arc<dyn Coordinator> {
        Arc::new(Named {
            shared: Arc::clone(&shared),
            owners: Arc::clone(&owners),
            me,
        })
    };
    let a_harness = Harness::with(Setup {
        coordinator: Some(coordinator(a.me)),
        internal: a.internal,
        internal_socket: a.socket,
        ..base_a()
    })
    .await;
    let (blob, metadata) = (Arc::clone(&a_harness.blob), Arc::clone(&a_harness.metadata));
    let b_harness = Harness::with(Setup {
        coordinator: Some(coordinator(b.me)),
        internal: b.internal,
        internal_socket: b.socket,
        wrap: Some(Box::new(move |_, _| (blob, metadata))),
        ..base_b()
    })
    .await;
    (a_harness, b_harness)
}

/// The sum of a counter's series whose labels include `label`.
fn count(h: &Harness, name: &str, label: &str) -> u64 {
    let text = h.metrics.render().unwrap();
    text.lines()
        .filter(|line| line.starts_with(name) && line.contains(label))
        .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
        .sum()
}

/// The first chunk of a body.
async fn first(body: &mut Incoming) -> Vec<u8> {
    loop {
        let frame = body.frame().await.unwrap().unwrap();
        if let Ok(data) = frame.into_data()
            && !data.is_empty()
        {
            return data.to_vec();
        }
    }
}

/// The rest of a body after `got`, or why it broke off.
async fn rest(body: Incoming, mut got: Vec<u8>) -> std::result::Result<Vec<u8>, String> {
    let more = body.collect().await.map_err(|e| e.to_string())?;
    got.extend_from_slice(&more.to_bytes());
    Ok(got)
}

const LEN: u64 = 4 << 20;

fn gated() -> (String, String) {
    (format!("/i/gated/{LEN}"), format!("/gated/{LEN}"))
}

/// A client on replica B gets its first bytes while replica A's upstream is still held halfway,
/// streamed from A's spool; B never asks upstream, and both bodies are whole and the same.
#[tokio::test]
async fn the_second_replica_streams_while_the_first_still_fetches() {
    let (a, b) = pair(listening(SECRET), listening(SECRET)).await;
    let (path, upstream) = gated();
    let mut on_a = a.send("GET", &path, &[]).await.into_body();
    let a_first = first(&mut on_a).await;
    let on_b = tokio::time::timeout(Duration::from_secs(5), b.send("GET", &path, &[]))
        .await
        .expect("B answers while A's upstream is held");
    assert_eq!(on_b.status(), 200);
    assert_eq!(
        on_b.headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok()),
        Some(LEN.to_string().as_str()),
        "upstream's length reaches B's client"
    );
    assert_eq!(
        on_b.headers()["cache-status"],
        "cachedaddy; fwd=uri-miss; fwd-status=200; collapsed"
    );
    let mut on_b = on_b.into_body();
    let b_first = tokio::time::timeout(Duration::from_secs(5), first(&mut on_b))
        .await
        .expect("a first byte on B while A's upstream is held halfway");
    assert_ne!(b_first, Vec::<u8>::new());
    assert_eq!(a.upstream.count(&upstream), 1);
    assert_eq!(b.upstream.count(&upstream), 0, "B never asks upstream");
    a.upstream.gate.add_permits(1);
    let whole = data(LEN);
    assert_eq!(rest(on_a, a_first).await.unwrap(), whole);
    assert_eq!(rest(on_b, b_first).await.unwrap(), whole);
    a.fetcher.idle().await;
    b.fetcher.idle().await;
    assert_eq!(
        count(&b, "cachedaddy_replica_streams", "result=\"complete\""),
        1
    );
    assert_eq!(count(&b, "cachedaddy_replica_fallbacks", ""), 0);
    // Committed by A alone; B's next request is a hit from the shared stores.
    let again = b.get(&path).await;
    assert_eq!(again.body.unwrap(), whole);
    assert_eq!(b.upstream.count(&upstream), 0);
    a.stop().await;
    b.stop().await;
}

/// B waits for A's commit (today's behaviour) and counts the fallback: whole bodies, one
/// upstream fetch.
async fn falls_back(a: &Harness, b: &Harness, reason: &str) {
    let (path, upstream) = gated();
    let mut on_a = a.send("GET", &path, &[]).await.into_body();
    let a_first = first(&mut on_a).await;
    let waiting = async { super::Reply::read(b.send("GET", &path, &[]).await).await };
    let releasing = async {
        // B tried A and fell back before A's fetch may finish.
        for _ in 0..500 {
            if count(b, "cachedaddy_replica_fallbacks", reason) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            count(b, "cachedaddy_replica_fallbacks", reason),
            1,
            "{reason}"
        );
        a.upstream.gate.add_permits(1);
        rest(on_a, a_first).await.unwrap()
    };
    let whole = data(LEN);
    let (on_b, a_body) = tokio::join!(waiting, releasing);
    assert_eq!(a_body, whole);
    assert_eq!(on_b.status, 200);
    assert_eq!(on_b.body.unwrap(), whole, "served from A's commit");
    assert_eq!(b.upstream.count(&upstream), 0);
    assert_eq!(count(b, "cachedaddy_replica_streams", ""), 0);
}

/// A replica signing with another secret is refused, and waits for the commit instead.
#[tokio::test]
async fn a_wrong_secret_is_refused_and_falls_back() {
    let (a, b) = pair(listening(SECRET), listening(OTHER)).await;
    falls_back(&a, &b, "reason=\"refused\"").await;
    assert_eq!(
        count(&a, "cachedaddy_replica_refusals", "reason=\"signature\""),
        1
    );
    a.stop().await;
    b.stop().await;
}

/// A holder whose internal listener is off (its endpoint unreachable) or that runs none (its
/// leases name no endpoint): the waiting replica waits for the commit.
#[tokio::test]
async fn a_holder_without_an_internal_listener_falls_back() {
    let closed = ClosedPort::new();
    let off = Replica {
        internal: None,
        socket: None,
        me: format!("http://{}", closed.address),
    };
    let (a, b) = pair(off, listening(SECRET)).await;
    falls_back(&a, &b, "reason=\"unreachable\"").await;
    a.stop().await;
    b.stop().await;

    let none = Replica {
        internal: None,
        socket: None,
        me: "cache-1/4242".to_owned(),
    };
    let (a, b) = pair(none, listening(SECRET)).await;
    falls_back(&a, &b, "reason=\"no_endpoint\"").await;
    a.stop().await;
    b.stop().await;
}

/// When the holder dies mid-stream, the waiting replica's clients get a cut body, as an
/// in-process waiter's do, also for a body of no declared length, where only the stream's end
/// tells a client it is short; nothing is committed for them, and a retry fetches anew.
#[tokio::test]
async fn the_holder_dying_mid_stream_cuts_the_bodies_and_a_retry_fetches() {
    let (a, b) = pair(listening(SECRET), listening(SECRET)).await;
    let (path, upstream) = (
        format!("/i/gated-chunked/{LEN}"),
        format!("/gated-chunked/{LEN}"),
    );
    let mut on_a = a.send("GET", &path, &[]).await.into_body();
    let a_first = first(&mut on_a).await;
    let on_b = b.send("GET", &path, &[]).await;
    assert_eq!(on_b.status(), 200);
    let mut on_b = on_b.into_body();
    let b_first = first(&mut on_b).await;
    // A's fetch stops, as at the end of a shutdown's grace or a crash.
    assert_eq!(a.fetcher.abort().await, 1);
    assert!(rest(on_a, a_first).await.is_err(), "A's client is cut");
    assert!(rest(on_b, b_first).await.is_err(), "B's client is cut");
    b.fetcher.idle().await;
    assert_eq!(count(&b, "cachedaddy_replica_streams", "result=\"cut\""), 1);
    assert!(
        b.metadata
            .get_entry(Harness::key(&path))
            .await
            .unwrap()
            .is_none(),
        "nothing committed"
    );
    // The retry: A's lease was released when its fetch stopped, so B fetches.
    b.upstream.gate.add_permits(1);
    let retry = b.get(&path).await;
    assert_eq!(retry.status, 200);
    assert_eq!(retry.body.unwrap(), data(LEN));
    assert_eq!(b.upstream.count(&upstream), 1);
    a.stop().await;
    b.stop().await;
}

/// Sends a request for `key` to the internal listener at `address`, signed with `secret` at
/// `time` with `nonce`; returns its status.
async fn ask(address: SocketAddr, secret: &str, time: SystemTime, nonce: &str) -> u16 {
    let path = crate::replica::path("test", "gated/1");
    let authority = address.to_string();
    let signature = Keys::new(&Secret::new(secret), None).sign(&Signed {
        method: "GET",
        path: &path,
        authority: &authority,
        cache: "test",
        key: "gated/1",
        time: seconds(time),
        nonce,
    });
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let request = http::Request::builder()
        .uri(&path)
        .header("host", &authority)
        .header(TIME, seconds(time))
        .header(NONCE, nonce)
        .header(SIGNATURE, signature)
        .body(Empty::<Bytes>::new())
        .unwrap();
    sender
        .send_request(request)
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// The internal listener starts on the socket bound for it before its address was named, so
/// the port it advertises is never one another process took in between.
#[tokio::test]
async fn the_internal_listener_starts_on_the_socket_bound_for_it() {
    let (socket, port) = socket();
    let a = Harness::with(Setup {
        internal: Some(internal(port, SECRET)),
        internal_socket: Some(socket),
        ..Setup::default()
    })
    .await;
    let address = a.internal.unwrap();
    assert_eq!(address, SocketAddr::from(([127, 0, 0, 1], port)));
    // It is that socket, serving the endpoint.
    let response = raw_get(address).await;
    assert!(
        response.starts_with("HTTP/1.1 404") && response.contains("not an internal path"),
        "{response}"
    );
    a.stop().await;
}

/// The whole answer to a plain `GET /` at `address`.
async fn raw_get(address: SocketAddr) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).await.unwrap();
    text
}

/// The internal listener accepts a request signed with the secret once, within the window:
/// sent again it is a replay, signed too long ago (or ahead) it has expired, and signed with
/// another secret it is refused. Each refusal is counted by its reason.
#[tokio::test]
async fn the_internal_listener_refuses_wrong_expired_and_replayed_signatures() {
    let (socket, port) = socket();
    let a = Harness::with(Setup {
        internal: Some(internal(port, SECRET)),
        internal_socket: Some(socket),
        ..Setup::default()
    })
    .await;
    let address = a.internal.unwrap();
    let now = SystemTime::now();
    let once = nonce();
    assert_eq!(
        ask(address, SECRET, now, &once).await,
        404,
        "accepted; nothing in flight"
    );
    assert_eq!(ask(address, SECRET, now, &once).await, 401, "replayed");
    let old = now - Duration::from_secs(120);
    assert_eq!(ask(address, SECRET, old, &nonce()).await, 401, "expired");
    let ahead = now + Duration::from_secs(120);
    assert_eq!(ask(address, SECRET, ahead, &nonce()).await, 401, "ahead");
    assert_eq!(
        ask(address, OTHER, now, &nonce()).await,
        401,
        "wrong secret"
    );
    for (reason, n) in [("replayed", 1), ("expired", 2), ("signature", 1)] {
        assert_eq!(
            count(
                &a,
                "cachedaddy_replica_refusals",
                &format!("reason=\"{reason}\"")
            ),
            n,
            "{reason}"
        );
    }
    a.stop().await;
}

/// A holder that answers every request with `body` and then `suffix` as the body's SHA-256:
/// the stream another replica would send, made wrong on purpose.
async fn fake_holder(body: &'static [u8], declared: usize, suffix: [u8; 32]) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |_| async move {
                    let mut all = body.to_vec();
                    all.extend_from_slice(&suffix);
                    let response = http::Response::builder()
                        .header("content-type", "text/plain")
                        .header("x-cachedaddy-length", declared)
                        .body(http_body_util::Full::new(Bytes::from(all)))
                        .unwrap();
                    Ok::<_, std::convert::Infallible>(response)
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    address
}

/// A body whose bytes do not hash to the SHA-256 the holder sends after them is cut for every
/// client, counted as a verification failure, and never committed; nor is one shorter than the
/// length upstream declared.
#[tokio::test]
async fn a_streamed_body_that_does_not_verify_is_cut_and_never_committed() {
    use sha2::Digest as _;
    let right: [u8; 32] = sha2::Sha256::digest(b"hello").into();
    for (body, suffix, case) in [
        (&b"hello world"[..], [0u8; 32], "wrong digest"),
        (&b"hello"[..], right, "short"),
    ] {
        // The holder declares "hello world"'s length.
        let holder = fake_holder(body, 11, suffix).await;
        let shared = Arc::new(InProcessCoordinator::new());
        let owners = Arc::new(Mutex::new(HashMap::new()));
        let fake = Named {
            shared: Arc::clone(&shared),
            owners: Arc::clone(&owners),
            me: format!("http://{holder}"),
        };
        let (socket, port) = socket();
        let b = Harness::with(Setup {
            coordinator: Some(Arc::new(Named {
                shared,
                owners,
                me: "unused".to_owned(),
            })),
            internal: Some(internal(port, SECRET)),
            internal_socket: Some(socket),
            ..Setup::default()
        })
        .await;
        let lease = match fake
            .acquire(LeaseKey::fetch(Harness::key("/i/hello")))
            .await
            .unwrap()
        {
            Acquired::Granted(lease) => lease,
            Acquired::Held { .. } => panic!("free"),
        };
        let reply = super::Reply::read(b.send("GET", "/i/hello", &[]).await).await;
        assert_eq!(reply.status, 200, "{case}");
        assert!(reply.body.is_err(), "{case}: the client's body is cut");
        b.fetcher.idle().await;
        assert_eq!(
            count(&b, "cachedaddy_replica_streams", "result=\"cut\""),
            1,
            "{case}"
        );
        assert_eq!(
            count(&b, "cachedaddy_verification_failures", ""),
            1,
            "{case}"
        );
        assert!(
            b.metadata
                .get_entry(Harness::key("/i/hello"))
                .await
                .unwrap()
                .is_none(),
            "{case}: nothing committed"
        );
        assert_eq!(b.upstream.count("/hello"), 0, "{case}");
        fake.release(lease).await.unwrap();
        b.stop().await;
    }
}

/// A holder fetching a huge object in parts (R20) streams only the contiguous prefix of its
/// spool, as its own clients read it: with the first part held at 64 KiB and every later part
/// already landed, the waiting replica's client has at most those 64 KiB; once the first part
/// arrives, the whole object, in order.
#[tokio::test]
async fn a_holder_fetching_in_parts_streams_only_the_contiguous_prefix() {
    use super::parts::{SIZE, asked, setup};
    let (a, b) = pair_with(listening(SECRET), listening(SECRET), setup).await;
    let path = format!("/i/ranged/slowfirst/{SIZE}");
    let upstream = format!("/ranged/slowfirst/{SIZE}");
    let mut on_a = a.send("GET", &path, &[]).await.into_body();
    let a_first = first(&mut on_a).await;
    // Every later part has been asked; give them time to land past the prefix.
    for _ in 0..500 {
        if asked(&a, &upstream).len() == 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(asked(&a, &upstream).len(), 5, "the later parts were asked");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let on_b = b.send("GET", &path, &[]).await;
    assert_eq!(on_b.status(), 200);
    let mut on_b = on_b.into_body();
    let mut got_b = Vec::new();
    while let Ok(Some(Ok(frame))) =
        tokio::time::timeout(Duration::from_millis(500), on_b.frame()).await
    {
        if let Ok(data) = frame.into_data() {
            got_b.extend_from_slice(&data);
        }
    }
    assert!(
        got_b.len() <= 64 << 10,
        "only the contiguous prefix reaches the other replica: {} bytes",
        got_b.len()
    );
    let whole = data(SIZE);
    assert!(got_b[..] == whole[..got_b.len()], "the prefix, in order");
    a.upstream.gate.add_permits(1);
    assert!(rest(on_a, a_first).await.unwrap() == whole);
    assert!(
        rest(on_b, got_b).await.unwrap() == whole,
        "then the whole object"
    );
    b.fetcher.idle().await;
    assert_eq!(
        count(&b, "cachedaddy_replica_streams", "result=\"complete\""),
        1
    );
    assert_eq!(b.upstream.count(&upstream), 0, "B never asks upstream");
    a.stop().await;
    b.stop().await;
}

/// A replica with a minimum release age judges a request before it joins any fetch, its own or
/// another replica's: while A (without one) fetches an artefact of a version an hour old, B (with
/// three days) refuses it at once rather than streaming it from A, and a version old enough is
/// streamed from A's fetch as any other object.
#[tokio::test]
async fn a_held_artefact_is_never_streamed_from_another_replicas_fetch() {
    fn aged() -> Setup {
        super::min_age::setup(Duration::from_hours(72), crate::min_age::Mode::Enforce)
    }
    let (a, b) = pair_each(listening(SECRET), listening(SECRET), Setup::default, aged).await;
    let spec = "1.0:2592000,1.1:3600";
    let held = format!("/mx/1.1/{LEN}/rel/{spec}");
    let mut on_a = a.send("GET", &held, &[]).await.into_body();
    let a_first = first(&mut on_a).await;
    let refused = tokio::time::timeout(Duration::from_secs(5), b.get(&held))
        .await
        .expect("B answers while A's upstream is held");
    assert_eq!(refused.status, 404);
    assert!(
        refused.text().contains("withheld by min_age"),
        "{}",
        refused.text()
    );
    assert_eq!(count(&b, "cachedaddy_replica_streams", ""), 0);
    a.upstream.gate.add_permits(1);
    assert_eq!(rest(on_a, a_first).await.unwrap(), data(LEN));
    a.fetcher.idle().await;
    // Committed by A, it is still refused by B, from the shared stores too.
    assert_eq!(b.get(&held).await.status, 404);
    // A version old enough is streamed from A's fetch as usual.
    let old = format!("/mx/1.0/{LEN}/rel/{spec}");
    let mut on_a = a.send("GET", &old, &[]).await.into_body();
    let a_first = first(&mut on_a).await;
    let on_b = tokio::time::timeout(Duration::from_secs(5), b.send("GET", &old, &[]))
        .await
        .expect("B answers while A's upstream is held");
    assert_eq!(on_b.status(), 200);
    let mut on_b = on_b.into_body();
    let b_first = tokio::time::timeout(Duration::from_secs(5), first(&mut on_b))
        .await
        .expect("a first byte on B while A's upstream is held halfway");
    a.upstream.gate.add_permits(1);
    assert_eq!(rest(on_b, b_first).await.unwrap(), data(LEN));
    assert_eq!(rest(on_a, a_first).await.unwrap(), data(LEN));
    a.fetcher.idle().await;
    b.fetcher.idle().await;
    assert_eq!(
        count(&b, "cachedaddy_replica_streams", "result=\"complete\""),
        1
    );
    assert_eq!(a.upstream.count(&format!("/gated/{LEN}")), 2);
    assert_eq!(b.upstream.count(&format!("/gated/{LEN}")), 0);
    a.stop().await;
    b.stop().await;
}

/// A holder that takes connections on its internal port and never answers (hung, or its port
/// silently dropping what it sends): once its lease ends, the waiting replica stops waiting for
/// its head and takes the fetch over, rather than waiting out the connect and response timeouts.
#[tokio::test]
async fn a_silent_holder_is_left_once_its_lease_ends() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let holder = silent.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = silent.accept().await {
            held.push(stream);
        }
    });
    let shared = Arc::new(InProcessCoordinator::new());
    let owners = Arc::new(Mutex::new(HashMap::new()));
    let fake = Named {
        shared: Arc::clone(&shared),
        owners: Arc::clone(&owners),
        me: format!("http://{holder}"),
    };
    let (socket, port) = socket();
    let b = Harness::with(Setup {
        coordinator: Some(Arc::new(Named {
            shared,
            owners,
            me: "unused".to_owned(),
        })),
        internal: Some(internal(port, SECRET)),
        internal_socket: Some(socket),
        ..Setup::default()
    })
    .await;
    let Acquired::Granted(lease) = fake
        .acquire(LeaseKey::fetch(Harness::key("/i/hello")))
        .await
        .unwrap()
    else {
        panic!("free");
    };
    let started = std::time::Instant::now();
    let releasing = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        fake.release(lease).await.unwrap();
    };
    let waiting = async { super::Reply::read(b.send("GET", "/i/hello", &[]).await).await };
    let ((), reply) = tokio::join!(releasing, waiting);
    // The test's connect and response timeouts add up to 7 s.
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "answered after {:?}",
        started.elapsed()
    );
    assert_eq!(reply.status, 200);
    assert_eq!(
        b.upstream.count("/hello"),
        1,
        "fetched by the waiting replica"
    );
    assert_eq!(
        count(&b, "cachedaddy_replica_fallbacks", "reason=\"lease_ended\""),
        1
    );
    b.stop().await;
}
