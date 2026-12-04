//! The cost of the key exchange (design.md, *Post-quantum key exchange*, *Cost*): full TLS 1.3
//! handshakes in memory on one thread, no resumption, with a P-256 certificate, per group; the
//! server's and the client's time per handshake and the bytes exchanged; then the server sealing
//! 256 MiB in 16 KiB writes. Pin it to a core for steady numbers:
//!
//! ```text
//! cargo build --release -p cachedaddy-tls --example handshakes
//! taskset -c 1 target/release/examples/handshakes [handshakes, default 3000]
//! ```

use std::io::{Read as _, Write as _};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cachedaddy_tls::KeyExchange;
use rustls::crypto::SupportedKxGroup;
use rustls::crypto::aws_lc_rs::kx_group;
use rustls::pki_types::{PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};

fn main() {
    let n: u32 = std::env::args()
        .nth(1)
        .map_or(3000, |n| n.parse().expect("a number of handshakes"));
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert = certified.cert.der().clone();
    let key = PrivateKeyDer::try_from(certified.signing_key.serialize_der()).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone()).unwrap();
    let groups: [(&str, &'static dyn SupportedKxGroup); 2] = [
        ("X25519", kx_group::X25519),
        ("X25519MLKEM768", kx_group::X25519MLKEM768),
    ];
    for (name, group) in groups {
        let mut provider = cachedaddy_tls::provider(KeyExchange::PqOnly);
        provider.kx_groups = vec![group];
        let provider = Arc::new(provider);
        let server = Arc::new(
            ServerConfig::builder_with_provider(Arc::clone(&provider))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone()], key.clone_key())
                .unwrap(),
        );
        let mut client = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots.clone())
            .with_no_client_auth();
        client.resumption = rustls::client::Resumption::disabled();
        let client = Arc::new(client);
        let (mut server_time, mut client_time, mut bytes) = (Duration::ZERO, Duration::ZERO, 0);
        // The first 200 warm up.
        for i in 0..n + 200 {
            let (_, _, times) = handshake(&server, &client);
            if i >= 200 {
                server_time += times.server;
                client_time += times.client;
                bytes += times.bytes;
            }
        }
        let micros = |t: Duration| t.as_secs_f64() * 1e6 / f64::from(n);
        println!(
            "{name:16} server {:6.1} µs/handshake ({:5.0}/s per core), client {:6.1} µs, {} bytes",
            micros(server_time),
            1e6 / micros(server_time),
            micros(client_time),
            bytes / usize::try_from(n).unwrap()
        );
        let (mut s, mut c, _) = handshake(&server, &client);
        let chunk = vec![0x5a_u8; 16 << 10];
        let (mut sealed, mut sink, mut seal) = (Vec::new(), vec![0; 1 << 20], Duration::ZERO);
        for _ in 0..(256 << 20) / chunk.len() {
            let t = Instant::now();
            s.writer().write_all(&chunk).unwrap();
            sealed.clear();
            while s.wants_write() {
                s.write_tls(&mut sealed).unwrap();
            }
            seal += t.elapsed();
            let mut rest = sealed.as_slice();
            while !rest.is_empty() {
                c.read_tls(&mut rest).unwrap();
                c.process_new_packets().unwrap();
                while c.reader().read(&mut sink).is_ok_and(|n| n > 0) {}
            }
        }
        println!(
            "{name:16} {:?}: the server seals {:.0} MB/s per core",
            s.negotiated_cipher_suite().unwrap().suite(),
            256.0 * 1.048_576 / seal.as_secs_f64()
        );
    }
}

/// What one handshake cost each side, and the bytes both sent.
struct Times {
    server: Duration,
    client: Duration,
    bytes: usize,
}

/// A full handshake between new connections, each side timed as it works.
fn handshake(
    server: &Arc<ServerConfig>,
    client: &Arc<ClientConfig>,
) -> (ServerConnection, ClientConnection, Times) {
    let mut times = Times {
        server: Duration::ZERO,
        client: Duration::ZERO,
        bytes: 0,
    };
    let t = Instant::now();
    let name = ServerName::try_from("localhost").unwrap();
    let mut c = ClientConnection::new(Arc::clone(client), name).unwrap();
    times.client += t.elapsed();
    let t = Instant::now();
    let mut s = ServerConnection::new(Arc::clone(server)).unwrap();
    times.server += t.elapsed();
    let mut buffer = Vec::new();
    while c.is_handshaking() || s.is_handshaking() {
        buffer.clear();
        let t = Instant::now();
        while c.wants_write() {
            c.write_tls(&mut buffer).unwrap();
        }
        times.client += t.elapsed();
        times.bytes += buffer.len();
        if !buffer.is_empty() {
            let t = Instant::now();
            s.read_tls(&mut buffer.as_slice()).unwrap();
            s.process_new_packets().unwrap();
            times.server += t.elapsed();
        }
        buffer.clear();
        let t = Instant::now();
        while s.wants_write() {
            s.write_tls(&mut buffer).unwrap();
        }
        times.server += t.elapsed();
        times.bytes += buffer.len();
        if !buffer.is_empty() {
            let t = Instant::now();
            c.read_tls(&mut buffer.as_slice()).unwrap();
            c.process_new_packets().unwrap();
            times.client += t.elapsed();
        }
    }
    (s, c, times)
}
