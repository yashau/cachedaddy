//! TLS for every connection cachedaddy makes or accepts (design.md, *Post-quantum key
//! exchange*): rustls on aws-lc-rs, with the hybrid X25519MLKEM768 key exchange (X25519 and
//! ML-KEM-768 together, draft-ietf-tls-ecdhe-mlkem) everywhere.
//!
//! What is post-quantum is the key exchange, which protects recorded traffic against a future
//! quantum computer ("harvest now, decrypt later"). Certificates and their signatures stay
//! classical (public CAs issue no post-quantum ones); forging a signature needs a quantum computer
//! during the handshake, not after it.
//!
//! - [`KeyExchange`] says which groups a configuration offers or accepts: `pq-only`
//!   (X25519MLKEM768 alone, so TLS 1.3 only) or `pq-first` (X25519MLKEM768, then X25519, P-256
//!   and P-384). Listeners default to `pq-only`, outbound clients to `pq-first` ([`outbound`]).
//! - [`cipher_suites`] are AES-128-GCM, AES-256-GCM and ChaCha20-Poly1305 in that order of a
//!   listener's preference, AES-GCM from whichever library is faster on the CPU ([`AesGcm`]).
//! - [`ServerHandshakes`] counts a listener's handshakes by group, and those refused for want of
//!   a shared group, without a lock.
//! - Outbound handshakes are counted by client, host and group ([`client_handshake`]): by
//!   [`Observed`], a connector that reads the group of each connection it makes, or, for clients
//!   that build their connections out of sight (reqwest), by [`observed_provider`], whose groups
//!   count themselves. A classical group is a fallback, warned of once per client and host.
//! - [`counts`] is what the metrics read.

use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll};

use http::Uri;
use hyper_rustls::MaybeHttpsStream;
use rustls::crypto::aws_lc_rs::{self, kx_group};
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::pki_types::CertificateDer;
use rustls::{
    AlertDescription, ClientConfig, ConfigBuilder, NamedGroup, ProtocolVersion, RootCertStore,
    ServerConfig, SupportedProtocolVersion, WantsVerifier,
};
use serde::{Deserialize, Serialize};

static TLS13_ONLY: &[&SupportedProtocolVersion] = &[&rustls::version::TLS13];

/// The groups a TLS configuration offers (a client) or accepts (a server).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeyExchange {
    /// X25519MLKEM768 alone, over TLS 1.3 (the group exists only there): a peer without it
    /// fails the handshake.
    PqOnly,
    /// X25519MLKEM768 first, then the classical X25519, P-256 and P-384 for a peer without it.
    PqFirst,
}

impl KeyExchange {
    /// Its name in the configuration.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PqOnly => "pq-only",
            Self::PqFirst => "pq-first",
        }
    }

    /// The groups, in preference order.
    #[must_use]
    pub fn groups(self) -> Vec<&'static dyn SupportedKxGroup> {
        match self {
            Self::PqOnly => vec![kx_group::X25519MLKEM768],
            Self::PqFirst => vec![
                kx_group::X25519MLKEM768,
                kx_group::X25519,
                kx_group::SECP256R1,
                kx_group::SECP384R1,
            ],
        }
    }

    /// The protocol versions: TLS 1.3 alone for `pq-only`, else 1.3 and 1.2.
    #[must_use]
    pub fn versions(self) -> &'static [&'static SupportedProtocolVersion] {
        match self {
            Self::PqOnly => TLS13_ONLY,
            Self::PqFirst => rustls::DEFAULT_VERSIONS,
        }
    }

    const fn code(self) -> u8 {
        match self {
            Self::PqOnly => 1,
            Self::PqFirst => 2,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::PqOnly,
            _ => Self::PqFirst,
        }
    }
}

impl std::fmt::Display for KeyExchange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// aws-lc-rs's provider with `kx`'s groups and [`cipher_suites`]. Its signature algorithms and
/// randomness are the provider's own. Every configuration, listener or client, starts here.
#[must_use]
pub fn provider(kx: KeyExchange) -> CryptoProvider {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = kx.groups();
    provider.cipher_suites = cipher_suites();
    provider
}

/// Which library's AES-GCM the cipher suites use: the faster one on this CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AesGcm {
    /// aws-lc-rs's, the provider's own.
    AwsLc,
    /// *ring*'s.
    Ring,
}

/// The CPU features that decide [`AesGcm`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // one per CPU feature
pub struct AesGcmFeatures {
    /// VAES and VPCLMULQDQ with AVX2: AES-GCM over two blocks per instruction.
    pub vaes_avx2: bool,
    /// AVX-512 F, DQ, BW and VL: with VAES and VPCLMULQDQ, four blocks per instruction.
    pub avx512: bool,
}

impl AesGcmFeatures {
    /// This CPU's, as the operating system lets them be used.
    #[must_use]
    pub fn detect() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::is_x86_feature_detected as has;
            Self {
                vaes_avx2: has!("vaes") && has!("vpclmulqdq") && has!("avx2"),
                avx512: has!("avx512f") && has!("avx512dq") && has!("avx512bw") && has!("avx512vl"),
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        Self::default()
    }

    /// The faster AES-GCM with these features. aws-lc-rs has AES-GCM code for VAES with AVX-512
    /// but none for VAES with AVX2 alone, where it falls back to one block per instruction;
    /// *ring* has the AVX2 code. On a CPU with VAES and AVX2 but not AVX-512 (AMD Zen 3,
    /// Intel's client cores, a virtual CPU that hides AVX-512) *ring* seals 16 KiB records in
    /// about two thirds of aws-lc-rs's time; with AVX-512, aws-lc-rs is the faster by a third;
    /// without VAES, aws-lc-rs is as fast or (without carry-less multiply) faster.
    #[must_use]
    pub const fn faster(self) -> AesGcm {
        if self.vaes_avx2 && !self.avx512 {
            AesGcm::Ring
        } else {
            AesGcm::AwsLc
        }
    }
}

/// This CPU's faster AES-GCM, chosen once.
#[must_use]
pub fn aes_gcm() -> AesGcm {
    static CHOSEN: OnceLock<AesGcm> = OnceLock::new();
    *CHOSEN.get_or_init(|| AesGcmFeatures::detect().faster())
}

/// The cipher suites of every configuration, in the order a listener prefers them: TLS 1.3's
/// AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305, then TLS 1.2's the same way (ECDSA certificates
/// before RSA), AES-GCM from [`aes_gcm`]. AES-128-GCM first: ten AES rounds against
/// AES-256-GCM's fourteen, a sixth to a fifth less of the cipher's time on every byte served.
/// A key search by a quantum computer is what separates the two: AES-128 is the yardstick of
/// NIST's first post-quantum security category, AES-256 of its fifth, and X25519MLKEM768 sits
/// in the third. A client that wants AES-256-GCM alone still gets it. ChaCha20-Poly1305 last:
/// on a CPU with AES instructions it costs the server about a third more per byte, so a
/// listener takes it first only from a client that asks for it first ([`leads_with_chacha`]).
#[must_use]
pub fn cipher_suites() -> Vec<rustls::SupportedCipherSuite> {
    cipher_suites_with(aes_gcm())
}

/// [`cipher_suites`] with AES-GCM from `aes`.
#[must_use]
pub fn cipher_suites_with(aes: AesGcm) -> Vec<rustls::SupportedCipherSuite> {
    use rustls::crypto::aws_lc_rs::cipher_suite as lc;
    use rustls::crypto::ring::cipher_suite as ring;
    let (aes13, aes12) = match aes {
        AesGcm::AwsLc => (
            [lc::TLS13_AES_128_GCM_SHA256, lc::TLS13_AES_256_GCM_SHA384],
            [
                lc::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
                lc::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
                lc::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
                lc::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
            ],
        ),
        AesGcm::Ring => (
            [
                ring::TLS13_AES_128_GCM_SHA256,
                ring::TLS13_AES_256_GCM_SHA384,
            ],
            [
                ring::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
                ring::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
                ring::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
                ring::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
            ],
        ),
    };
    vec![
        aes13[0],
        aes13[1],
        lc::TLS13_CHACHA20_POLY1305_SHA256,
        aes12[0],
        aes12[1],
        lc::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        aes12[2],
        aes12[3],
        lc::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
    ]
}

/// Whether a client's offer puts ChaCha20-Poly1305 before AES-GCM: the first suite it offers
/// that [`cipher_suites`] has (skipping GREASE and the rest) is a ChaCha20-Poly1305 one. A
/// client does so when its CPU has no AES instructions, and AES-GCM would then cost it several
/// times what ChaCha20-Poly1305 does; a listener follows the client's order for it and its own
/// for every other.
#[must_use]
pub fn leads_with_chacha(offered: &[rustls::CipherSuite]) -> bool {
    use rustls::CipherSuite as S;
    offered
        .iter()
        .find(|suite| {
            matches!(
                suite,
                S::TLS13_AES_128_GCM_SHA256
                    | S::TLS13_AES_256_GCM_SHA384
                    | S::TLS13_CHACHA20_POLY1305_SHA256
                    | S::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
                    | S::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
                    | S::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
                    | S::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
                    | S::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384
                    | S::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256
            )
        })
        .is_some_and(|suite| {
            matches!(
                suite,
                S::TLS13_CHACHA20_POLY1305_SHA256
                    | S::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
                    | S::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256
            )
        })
}

/// A server configuration on [`provider`]`(kx)` and `kx`'s protocol versions, to be given its
/// client verification and certificate.
///
/// # Panics
///
/// Never: aws-lc-rs supports every version either mode names.
#[must_use]
pub fn server_builder(kx: KeyExchange) -> ConfigBuilder<ServerConfig, WantsVerifier> {
    ServerConfig::builder_with_provider(Arc::new(provider(kx)))
        .with_protocol_versions(kx.versions())
        .expect("aws-lc-rs supports TLS 1.2 and 1.3")
}

/// A client configuration on `provider` (whose groups `kx` chose) and `kx`'s protocol versions,
/// to be given its server verification.
///
/// # Panics
///
/// Never for a provider made by [`provider`] or [`observed_provider`].
#[must_use]
pub fn client_builder_with(
    provider: CryptoProvider,
    kx: KeyExchange,
) -> ConfigBuilder<ClientConfig, WantsVerifier> {
    ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(kx.versions())
        .expect("aws-lc-rs supports TLS 1.2 and 1.3")
}

/// A client configuration offering `kx`'s groups and verifying servers against `roots`, with no
/// client certificate.
#[must_use]
pub fn client_config(kx: KeyExchange, roots: RootCertStore) -> ClientConfig {
    client_builder_with(provider(kx), kx)
        .with_root_certificates(roots)
        .with_no_client_auth()
}

static OUTBOUND: AtomicU8 = AtomicU8::new(KeyExchange::PqFirst.code());

/// Sets what outbound clients offer unless their own setting says otherwise (`[outbound]
/// key_exchange`). Clients take it when they are built, so it is set at startup, before any.
pub fn set_outbound(kx: KeyExchange) {
    OUTBOUND.store(kx.code(), Ordering::Relaxed);
}

/// What outbound clients offer by default: `pq-first` unless [`set_outbound`] said otherwise.
#[must_use]
pub fn outbound() -> KeyExchange {
    KeyExchange::from_code(OUTBOUND.load(Ordering::Relaxed))
}

/// The group names counted, as IANA's registry spells them; any other group counts as `other`.
pub const GROUPS: [&str; 5] = [
    "X25519MLKEM768",
    "X25519",
    "secp256r1",
    "secp384r1",
    "other",
];

/// The index of `group` in [`GROUPS`].
fn slot(group: NamedGroup) -> usize {
    match group {
        NamedGroup::X25519MLKEM768 => 0,
        NamedGroup::X25519 => 1,
        NamedGroup::secp256r1 => 2,
        NamedGroup::secp384r1 => 3,
        _ => 4,
    }
}

/// `group`'s name as counted and logged.
#[must_use]
pub fn group_name(group: NamedGroup) -> &'static str {
    GROUPS[slot(group)]
}

/// Whether `group` is post-quantum (ML-KEM, alone or in a hybrid).
#[must_use]
pub fn is_post_quantum(group: NamedGroup) -> bool {
    matches!(
        group,
        NamedGroup::X25519MLKEM768
            | NamedGroup::secp256r1MLKEM768
            | NamedGroup::MLKEM512
            | NamedGroup::MLKEM768
            | NamedGroup::MLKEM1024
    )
}

/// The rustls error behind `error`, if one is: in its source chain, or inside an
/// [`io::Error`] there, however deep (tokio-rustls returns one in an `io::Error`, which
/// hyper-rustls wraps in another). An `io::Error`'s own `source` skips the error it wraps, so
/// the walk steps into it instead.
#[must_use]
pub fn rustls_error<'a>(error: &'a (dyn StdError + 'static)) -> Option<&'a rustls::Error> {
    let mut next = Some(error);
    while let Some(error) = next {
        if let Some(found) = error.downcast_ref::<rustls::Error>() {
            return Some(found);
        }
        next = match error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
        {
            Some(inner) => Some(inner),
            None => error.source(),
        };
    }
    None
}

/// One listener's handshakes: by group, and those refused for want of a shared group. Counted
/// with atomics, never a lock; the same counters serve a listener across reloads.
#[derive(Debug)]
pub struct ServerHandshakes {
    listener: String,
    by_group: [AtomicU64; GROUPS.len()],
    refused: AtomicU64,
}

static SERVERS: Mutex<Vec<Arc<ServerHandshakes>>> = Mutex::new(Vec::new());

impl ServerHandshakes {
    /// The counters of the listener named `listener`, made the first time it is asked for.
    #[must_use]
    pub fn for_listener(listener: &str) -> Arc<Self> {
        let mut servers = SERVERS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(found) = servers.iter().find(|s| s.listener == listener) {
            return Arc::clone(found);
        }
        let made = Arc::new(Self {
            listener: listener.to_owned(),
            by_group: Default::default(),
            refused: AtomicU64::new(0),
        });
        servers.push(Arc::clone(&made));
        made
    }

    /// Counts a finished handshake by the group it agreed.
    pub fn completed(&self, connection: &rustls::ServerConnection) {
        let group = connection
            .negotiated_key_exchange_group()
            .map_or(NamedGroup::Unknown(0), SupportedKxGroup::name);
        self.by_group[slot(group)].fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a failed handshake if it failed for want of a group the client and this listener
    /// share, or of TLS 1.3 where only TLS 1.3 is accepted (under `pq-only`: a client without
    /// X25519MLKEM768, or offering TLS 1.2 alone, which has no such group), and says whether it
    /// did.
    pub fn failed(&self, error: &io::Error) -> bool {
        let refused = matches!(
            rustls_error(error),
            Some(rustls::Error::PeerIncompatible(
                rustls::PeerIncompatible::NoKxGroupsInCommon
                    | rustls::PeerIncompatible::SupportedVersionsExtensionRequired
                    | rustls::PeerIncompatible::Tls12NotOfferedOrEnabled
            ))
        );
        if refused {
            self.refused.fetch_add(1, Ordering::Relaxed);
        }
        refused
    }

    /// Handshakes completed with `group` (one of [`GROUPS`]).
    #[must_use]
    pub fn with_group(&self, group: &str) -> u64 {
        GROUPS
            .iter()
            .position(|name| *name == group)
            .map_or(0, |i| self.by_group[i].load(Ordering::Relaxed))
    }

    /// Handshakes refused for want of a shared group.
    #[must_use]
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }
}

/// One outbound client's handshakes with one host.
#[derive(Debug, Default, Clone, Copy)]
struct ClientCounts {
    by_group: [u64; GROUPS.len()],
    refused: u64,
}

#[derive(Default)]
struct Clients {
    counts: HashMap<(&'static str, String), ClientCounts>,
    /// The client and host pairs warned of: a fallback, a refusal.
    warned: HashSet<(&'static str, String, bool)>,
}

fn clients() -> &'static Mutex<Clients> {
    static CLIENTS: OnceLock<Mutex<Clients>> = OnceLock::new();
    CLIENTS.get_or_init(Mutex::default)
}

/// Counts an outbound handshake of `client` (`upstream`, `s3`, `acme`...) with `host` by the
/// group agreed. A classical group is a fallback: the far end has no X25519MLKEM768. The first
/// fallback per client and host is warned of.
pub fn client_handshake(client: &'static str, host: &str, group: NamedGroup) {
    let mut clients = clients().lock().unwrap_or_else(PoisonError::into_inner);
    clients
        .counts
        .entry((client, host.to_owned()))
        .or_default()
        .by_group[slot(group)] += 1;
    if !is_post_quantum(group) && clients.warned.insert((client, host.to_owned(), false)) {
        drop(clients);
        tracing::warn!(
            client,
            host,
            group = group_name(group),
            "TLS fell back to classical key exchange: the server offers no X25519MLKEM768 \
             (counted in cachedaddy.tls.client.handshakes; warned once per host)"
        );
    }
}

/// Counts an outbound handshake of `client` with `host` refused under `pq-only`: the far end
/// would not agree X25519MLKEM768. The first per client and host is warned of.
pub fn client_refused(client: &'static str, host: &str) {
    let mut clients = clients().lock().unwrap_or_else(PoisonError::into_inner);
    clients
        .counts
        .entry((client, host.to_owned()))
        .or_default()
        .refused += 1;
    if clients.warned.insert((client, host.to_owned(), true)) {
        drop(clients);
        tracing::warn!(
            client,
            host,
            "TLS handshake refused under key_exchange = \"pq-only\": the server offers no \
             X25519MLKEM768; set \"pq-first\" for it to allow classical key exchange"
        );
    }
}

/// Whether `error`, from a handshake that offered `pq-only`, is the far end refusing for want
/// of the group: its `handshake_failure` alert (what a server without X25519MLKEM768 sends), or
/// a retry asking for a group never offered.
#[must_use]
pub fn refused_for_pq(error: &(dyn StdError + 'static)) -> bool {
    matches!(
        rustls_error(error),
        Some(
            rustls::Error::AlertReceived(AlertDescription::HandshakeFailure)
                | rustls::Error::PeerIncompatible(rustls::PeerIncompatible::NoKxGroupsInCommon)
                | rustls::Error::PeerMisbehaved(
                    rustls::PeerMisbehaved::IllegalHelloRetryRequestWithUnofferedNamedGroup
                        | rustls::PeerMisbehaved::SelectedUnofferedKxGroup
                )
        )
    )
}

/// Every handshake counted so far, as the metrics read them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    /// (listener, group, handshakes), for each group seen.
    pub server: Vec<(String, &'static str, u64)>,
    /// (listener, handshakes refused for want of a shared group).
    pub server_refused: Vec<(String, u64)>,
    /// (client, host, group, handshakes), for each group seen.
    pub client: Vec<(&'static str, String, &'static str, u64)>,
    /// (client, host, handshakes refused under `pq-only`), where any were.
    pub client_refused: Vec<(&'static str, String, u64)>,
}

/// Every handshake counted so far.
#[must_use]
pub fn counts() -> Counts {
    let mut counts = Counts::default();
    for server in SERVERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
    {
        for (i, group) in GROUPS.iter().enumerate() {
            let n = server.by_group[i].load(Ordering::Relaxed);
            if n > 0 {
                counts.server.push((server.listener.clone(), group, n));
            }
        }
        counts
            .server_refused
            .push((server.listener.clone(), server.refused()));
    }
    let clients = clients().lock().unwrap_or_else(PoisonError::into_inner);
    for ((client, host), seen) in &clients.counts {
        for (i, group) in GROUPS.iter().enumerate() {
            if seen.by_group[i] > 0 {
                counts
                    .client
                    .push((client, host.clone(), group, seen.by_group[i]));
            }
        }
        if seen.refused > 0 {
            counts
                .client_refused
                .push((client, host.clone(), seen.refused));
        }
    }
    counts
}

/// The handshakes `client` made with `host` with `group` (one of [`GROUPS`]), and those refused.
#[must_use]
pub fn client_counts(client: &str, host: &str, group: &str) -> (u64, u64) {
    let clients = clients().lock().unwrap_or_else(PoisonError::into_inner);
    clients
        .counts
        .iter()
        .find(|((c, h), _)| *c == client && h == host)
        .map_or((0, 0), |(_, seen)| {
            let i = GROUPS.iter().position(|name| *name == group);
            (i.map_or(0, |i| seen.by_group[i]), seen.refused)
        })
}

/// A connector over hyper-rustls's that counts the group of every TLS connection it makes, by
/// client and host ([`client_handshake`]), and under `pq-only` the handshakes refused for want
/// of X25519MLKEM768 ([`client_refused`]).
#[derive(Debug, Clone)]
pub struct Observed<C> {
    inner: C,
    client: &'static str,
    kx: KeyExchange,
}

impl<C> Observed<C> {
    /// `inner`, whose TLS configuration offers `kx`'s groups, counted as `client`'s.
    pub fn new(inner: C, client: &'static str, kx: KeyExchange) -> Self {
        Self { inner, client, kx }
    }
}

type BoxError = Box<dyn StdError + Send + Sync>;

impl<C, T> tower_service::Service<Uri> for Observed<C>
where
    C: tower_service::Service<Uri, Response = MaybeHttpsStream<T>, Error = BoxError>,
    C::Future: Send + 'static,
    T: Send + 'static,
{
    type Response = MaybeHttpsStream<T>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let (client, kx) = (self.client, self.kx);
        let host = uri.host().unwrap_or_default().to_owned();
        let connecting = self.inner.call(uri);
        Box::pin(async move {
            match connecting.await {
                Ok(stream) => {
                    if let MaybeHttpsStream::Https(tls) = &stream {
                        let group = tls
                            .inner()
                            .get_ref()
                            .1
                            .negotiated_key_exchange_group()
                            .map_or(NamedGroup::Unknown(0), SupportedKxGroup::name);
                        client_handshake(client, &host, group);
                    }
                    Ok(stream)
                }
                Err(error) => {
                    if kx == KeyExchange::PqOnly && refused_for_pq(&*error) {
                        client_refused(client, &host);
                    }
                    Err(error)
                }
            }
        })
    }
}

/// [`provider`]`(kx)` with groups that count each key exchange they complete as `client`'s with
/// `host` ([`client_handshake`]): for clients that make their connections out of sight, such
/// as reqwest's, given a configuration of their own. A refusal under `pq-only` shows only as
/// the client's error, uncounted.
#[must_use]
pub fn observed_provider(kx: KeyExchange, client: &'static str, host: &str) -> CryptoProvider {
    type Made = HashMap<(KeyExchange, &'static str, String), Vec<&'static dyn SupportedKxGroup>>;
    static MADE: OnceLock<Mutex<Made>> = OnceLock::new();
    let mut made = MADE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // rustls holds groups as `&'static`: each (mode, client, host) is made once and kept for
    // the process's life, so a reload that builds a client again leaks nothing more.
    let groups = made
        .entry((kx, client, host.to_owned()))
        .or_insert_with(|| {
            let host: &'static str = Box::leak(host.to_owned().into_boxed_str());
            kx.groups()
                .into_iter()
                .map(|inner| {
                    let group: &'static dyn SupportedKxGroup = Box::leak(Box::new(CountingGroup {
                        inner,
                        client,
                        host,
                    }));
                    group
                })
                .collect()
        })
        .clone();
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = groups;
    provider
}

/// A client configuration on [`observed_provider`]`(kx, client, host)` verifying servers as
/// reqwest itself does: against the system's trusted roots, plus `extra`. For reqwest clients,
/// given it with `tls_backend_preconfigured` (it sets no ALPN, so they speak HTTP/1.1).
///
/// # Errors
///
/// If the system's roots cannot be loaded.
pub fn system_roots_config(
    kx: KeyExchange,
    client: &'static str,
    host: &str,
    extra: Vec<CertificateDer<'static>>,
) -> Result<ClientConfig, rustls::Error> {
    let provider = Arc::new(observed_provider(kx, client, host));
    let verifier =
        rustls_platform_verifier::Verifier::new_with_extra_roots(extra, Arc::clone(&provider))?;
    Ok(ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(kx.versions())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth())
}

/// A group whose key exchanges count themselves when they complete.
#[derive(Debug)]
struct CountingGroup {
    inner: &'static dyn SupportedKxGroup,
    client: &'static str,
    host: &'static str,
}

impl SupportedKxGroup for CountingGroup {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        Ok(Box::new(Counting {
            inner: self.inner.start()?,
            client: self.client,
            host: self.host,
        }))
    }

    fn start_and_complete(&self, peer: &[u8]) -> Result<CompletedKeyExchange, rustls::Error> {
        self.inner.start_and_complete(peer)
    }

    fn ffdhe_group(&self) -> Option<rustls::ffdhe_groups::FfdheGroup<'static>> {
        self.inner.ffdhe_group()
    }

    fn name(&self) -> NamedGroup {
        self.inner.name()
    }

    fn fips(&self) -> bool {
        self.inner.fips()
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        self.inner.usable_for_version(version)
    }
}

/// A key exchange under way that counts itself, by the group it completes with.
struct Counting {
    inner: Box<dyn ActiveKeyExchange>,
    client: &'static str,
    host: &'static str,
}

impl ActiveKeyExchange for Counting {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, rustls::Error> {
        let (client, host, group) = (self.client, self.host, self.inner.group());
        let secret = self.inner.complete(peer)?;
        client_handshake(client, host, group);
        Ok(secret)
    }

    fn complete_for_tls_version(
        self: Box<Self>,
        peer: &[u8],
        version: &SupportedProtocolVersion,
    ) -> Result<SharedSecret, rustls::Error> {
        let (client, host, group) = (self.client, self.host, self.inner.group());
        let secret = self.inner.complete_for_tls_version(peer, version)?;
        client_handshake(client, host, group);
        Ok(secret)
    }

    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        self.inner.hybrid_component()
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        peer: &[u8],
    ) -> Result<SharedSecret, rustls::Error> {
        let group = self
            .inner
            .hybrid_component()
            .map_or(NamedGroup::Unknown(0), |(group, _)| group);
        let (client, host) = (self.client, self.host);
        let secret = self.inner.complete_hybrid_component(peer)?;
        client_handshake(client, host, group);
        Ok(secret)
    }

    fn pub_key(&self) -> &[u8] {
        self.inner.pub_key()
    }

    fn ffdhe_group(&self) -> Option<rustls::ffdhe_groups::FfdheGroup<'static>> {
        self.inner.ffdhe_group()
    }

    fn group(&self) -> NamedGroup {
        self.inner.group()
    }
}

#[cfg(test)]
mod tests;
