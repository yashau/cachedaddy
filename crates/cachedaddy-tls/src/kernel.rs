//! Kernel TLS (the docs, *Kernel TLS*): after rustls's handshake, a listener's HTTP/1.1
//! connection hands its record encryption, both ways, to Linux's `tls` module, so the socket
//! carries plaintext from then on and a hit's file goes out with `sendfile` as over plain HTTP.
//!
//! - [`support`] is what this kernel offers, probed at startup on a loopback connection: the
//!   `tls` upper layer protocol (the module loaded, or built in), and which of TLS 1.3's
//!   ciphers it takes both ways. [`summary`] says it in a line for the log. While it says
//!   unavailable, a reload probes again ([`probe_again`]), so a module loaded since is used.
//! - [`eligible`] tells, after a handshake, whether that connection can move, or why not
//!   ([`Fallback`]): it stays in rustls then, as every connection did before.
//! - [`install`] moves one: the secrets out of rustls, into the socket. If the kernel refuses
//!   after the secrets are out, the connection cannot go on in either place and is closed.
//! - [`receive`] reads what the kernel decrypted, telling application data from the client's
//!   alerts and handshake messages; [`send_close_notify`] sends the alert that ends a
//!   connection's writing.
//! - [`Counts`] count, per listener, the connections moved, those left in rustls by reason, and
//!   those closed because the kernel cannot follow ([`Close`]): a client's `KeyUpdate` (rustls's
//!   secret extraction gives no next secret), or [`HARD_LIMIT`].
//!
//! Elsewhere than Linux nothing moves: [`support`] says unavailable.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// The most plaintext a TLS 1.3 record carries (RFC 8446, *Record Layer*).
pub const MAX_PLAINTEXT: u64 = 1 << 14;

/// Bytes a kernel TLS connection may send before the response that follows is its last
/// (`connection: close`): 64 GiB, below the point (128 GiB by default) at which a Java client
/// asks for a `KeyUpdate`, which would end the connection mid-way.
pub const SOFT_LIMIT: u64 = 1 << 36;

/// Bytes a kernel TLS connection may send at all: 256 GiB, below AES-GCM's confidentiality
/// limit of 2^24.5 full records (about 389 GB) for one key (RFC 8446, *Limits on Key Usage*),
/// which the kernel neither counts nor rekeys for.
pub const HARD_LIMIT: u64 = 1 << 38;

/// TLS record content types (RFC 8446, *Record Protocol*).
const ALERT: u8 = 21;
const HANDSHAKE: u8 = 22;
const APPLICATION_DATA: u8 = 23;

/// Why a connection stayed in rustls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// The kernel has no `tls` upper layer protocol (the module is not loaded, or not Linux).
    Unavailable,
    /// The kernel cannot take the agreed cipher both ways.
    Cipher,
    /// TLS 1.2 was agreed.
    Version,
    /// HTTP/2 was agreed: hyper frames every body in user space, so there is no `sendfile` to
    /// gain.
    Http2,
    /// The kernel refused the secrets once they were out of rustls: the connection was closed.
    Failed,
}

impl Fallback {
    /// Every reason, in the order the metrics list them.
    pub const ALL: [Self; 5] = [
        Self::Unavailable,
        Self::Cipher,
        Self::Version,
        Self::Http2,
        Self::Failed,
    ];

    /// Its name in the metrics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Cipher => "cipher",
            Self::Version => "version",
            Self::Http2 => "http2",
            Self::Failed => "failed",
        }
    }
}

/// Why a kernel TLS connection was closed by cachedaddy rather than by its client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Close {
    /// The client updated its keys, which the kernel cannot follow.
    KeyUpdate,
    /// It sent [`SOFT_LIMIT`] (closed after a response) or [`HARD_LIMIT`] (cut).
    Limit,
}

impl Close {
    /// Every reason, in the order the metrics list them.
    pub const ALL: [Self; 2] = [Self::KeyUpdate, Self::Limit];

    /// Its name in the metrics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::KeyUpdate => "key-update",
            Self::Limit => "limit",
        }
    }
}

/// One listener's kernel TLS counters, with atomics; the same serve a listener across reloads.
#[derive(Debug)]
pub struct Counts {
    listener: String,
    connections: AtomicU64,
    fallbacks: [AtomicU64; Fallback::ALL.len()],
    closes: [AtomicU64; Close::ALL.len()],
}

static COUNTS: Mutex<Vec<Arc<Counts>>> = Mutex::new(Vec::new());

impl Counts {
    /// The counters of the listener named `listener`, made the first time it is asked for.
    #[must_use]
    pub fn for_listener(listener: &str) -> Arc<Self> {
        let mut all = COUNTS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(found) = all.iter().find(|c| c.listener == listener) {
            return Arc::clone(found);
        }
        let made = Arc::new(Self {
            listener: listener.to_owned(),
            connections: AtomicU64::new(0),
            fallbacks: Default::default(),
            closes: Default::default(),
        });
        all.push(Arc::clone(&made));
        made
    }

    /// Counts a connection moved into the kernel.
    pub fn moved(&self) {
        self.connections.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a connection left in rustls (or, for [`Fallback::Failed`], closed).
    pub fn fell_back(&self, why: Fallback) {
        self.fallbacks[why as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a kernel TLS connection closed for `why`.
    pub fn closed(&self, why: Close) {
        self.closes[why as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// Connections moved into the kernel.
    #[must_use]
    pub fn connections(&self) -> u64 {
        self.connections.load(Ordering::Relaxed)
    }

    /// Connections left in rustls for `why`.
    #[must_use]
    pub fn fallbacks(&self, why: Fallback) -> u64 {
        self.fallbacks[why as usize].load(Ordering::Relaxed)
    }

    /// Kernel TLS connections closed for `why`.
    #[must_use]
    pub fn closes(&self, why: Close) -> u64 {
        self.closes[why as usize].load(Ordering::Relaxed)
    }
}

/// Every listener's kernel TLS counters, as the metrics read them.
#[must_use]
pub fn counts() -> Vec<Arc<Counts>> {
    COUNTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

impl Counts {
    /// The listener counted.
    #[must_use]
    pub fn listener(&self) -> &str {
        &self.listener
    }
}

/// The TLS 1.3 ciphers the kernel may take, in [`Support`]'s order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cipher {
    Aes128Gcm,
    Aes256Gcm,
    Chacha20Poly1305,
}

impl Cipher {
    const ALL: [Self; 3] = [Self::Aes128Gcm, Self::Aes256Gcm, Self::Chacha20Poly1305];

    const fn name(self) -> &'static str {
        match self {
            Self::Aes128Gcm => "AES-128-GCM",
            Self::Aes256Gcm => "AES-256-GCM",
            Self::Chacha20Poly1305 => "ChaCha20-Poly1305",
        }
    }

    fn of(suite: rustls::CipherSuite) -> Option<Self> {
        use rustls::CipherSuite as S;
        match suite {
            S::TLS13_AES_128_GCM_SHA256 => Some(Self::Aes128Gcm),
            S::TLS13_AES_256_GCM_SHA384 => Some(Self::Aes256Gcm),
            S::TLS13_CHACHA20_POLY1305_SHA256 => Some(Self::Chacha20Poly1305),
            _ => None,
        }
    }
}

/// What this kernel offers for kernel TLS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Support {
    /// Why there is no kernel TLS at all, if there is none.
    unavailable: Option<String>,
    /// Whether it takes each of [`Cipher::ALL`] both ways.
    ciphers: [bool; 3],
}

impl Support {
    /// No kernel TLS, for `why`.
    #[must_use]
    pub fn unavailable(why: impl Into<String>) -> Self {
        Self {
            unavailable: Some(why.into()),
            ciphers: [false; 3],
        }
    }

    /// Why there is no kernel TLS, if there is none.
    #[must_use]
    pub fn why_unavailable(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }

    fn takes(&self, cipher: Cipher) -> bool {
        self.unavailable.is_none() && self.ciphers[cipher as usize]
    }
}

/// What the probes found: the first, and a later one that found kernel TLS where the first
/// found none. Each is set once, so what a connection reads is a reference without a lock, and
/// once kernel TLS is found nothing probes again.
struct Probes {
    first: OnceLock<Support>,
    later: OnceLock<Support>,
}

impl Probes {
    const fn new() -> Self {
        Self {
            first: OnceLock::new(),
            later: OnceLock::new(),
        }
    }

    /// What the last probe that counts found, `probe` run the first time it is asked for.
    fn get(&self, probe: impl FnOnce() -> Support) -> &Support {
        match self.later.get() {
            Some(found) => found,
            None => self.first.get_or_init(probe),
        }
    }

    /// Runs `probe` again if what [`Self::get`] says has no kernel TLS; what it found if it
    /// found kernel TLS, kept from then on.
    fn again(&self, probe: impl Fn() -> Support) -> Option<&Support> {
        self.get(&probe).unavailable.as_ref()?;
        let found = probe();
        if found.unavailable.is_some() {
            return None;
        }
        // Two at once both found it; the first kept is as good as the other.
        let _ = self.later.set(found);
        self.later.get()
    }
}

static PROBES: Probes = Probes::new();

/// What this kernel offers, probed the first time it is asked for (or by [`probe_again`]).
pub fn support() -> &'static Support {
    PROBES.get(probe)
}

/// Probes again if the last probe found no kernel TLS, as a reload does: the `tls` module may
/// have been loaded since. What it found if kernel TLS is there now, which [`support`] says from
/// then on, so connections accepted after it can move; `None` if nothing changed (kernel TLS
/// was there already, or still is not). Never on a connection's path, which only reads.
#[must_use]
pub fn probe_again() -> Option<&'static Support> {
    PROBES.again(probe)
}

/// [`support`] in a line, for the log.
#[must_use]
pub fn summary(support: &Support) -> String {
    if let Some(why) = &support.unavailable {
        return format!("unavailable: {why}; TLS is encrypted in user space");
    }
    let taken: Vec<&str> = Cipher::ALL
        .iter()
        .filter(|&&c| support.takes(c))
        .map(|c| c.name())
        .collect();
    let refused: Vec<&str> = Cipher::ALL
        .iter()
        .filter(|&&c| !support.takes(c))
        .map(|c| c.name())
        .collect();
    if taken.is_empty() {
        return "unavailable: the kernel takes none of TLS 1.3's ciphers; TLS is encrypted in \
                user space"
            .to_owned();
    }
    let line = format!("available for TLS 1.3 with {}", taken.join(", "));
    if refused.is_empty() {
        return line;
    }
    format!(
        "{line} (not {}: such connections stay in user space)",
        refused.join(", ")
    )
}

/// Whether `connection`, its handshake done, can move into the kernel as `support` says.
///
/// # Errors
///
/// Why it stays in rustls.
pub fn eligible(support: &Support, connection: &rustls::ServerConnection) -> Result<(), Fallback> {
    if support.unavailable.is_some() {
        return Err(Fallback::Unavailable);
    }
    if connection.alpn_protocol() == Some(b"h2") {
        return Err(Fallback::Http2);
    }
    if connection.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3) {
        return Err(Fallback::Version);
    }
    let cipher = connection
        .negotiated_cipher_suite()
        .and_then(|suite| Cipher::of(suite.suite()));
    match cipher {
        Some(cipher) if support.takes(cipher) => Ok(()),
        _ => Err(Fallback::Cipher),
    }
}

/// What one [`receive`] read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Received {
    /// Application data, this many bytes of it.
    Data(usize),
    /// The client closed: its `close_notify`, or the end of the stream.
    Closed,
    /// The client updated its keys.
    KeyUpdate,
    /// An alert other than `close_notify`: its description.
    Alert(u8),
    /// A record the connection cannot take now: its content type.
    Unexpected(u8),
}

/// The alert's level and description that a closing writer sends (RFC 8446, *Closure Alerts*).
const CLOSE_NOTIFY: [u8; 2] = [1, 0];

/// What a record of type `kind` holding `content` (whole or its start) means.
fn classify(kind: u8, content: &[u8], bytes: usize) -> Received {
    match kind {
        APPLICATION_DATA if bytes == 0 => Received::Closed,
        APPLICATION_DATA => Received::Data(bytes),
        ALERT => match content {
            [_, 0] => Received::Closed,
            [_, description] => Received::Alert(*description),
            _ => Received::Unexpected(ALERT),
        },
        // KeyUpdate is handshake message type 24 (RFC 8446, *Key and Initialization Vector
        // Update*); a server sees no other after the handshake (no post-handshake client
        // authentication is asked for).
        HANDSHAKE if content.first() == Some(&24) => Received::KeyUpdate,
        other => Received::Unexpected(other),
    }
}

/// The control message that makes a `sendmsg` on a kernel TLS socket one record of type
/// `kind` (`SOL_TLS`, `TLS_SET_RECORD_TYPE`): a `cmsghdr` (`cmsg_len` a `size_t`, then the
/// level and type as `int`s, padded to a `size_t`'s alignment) and the one byte, the whole
/// padded to that alignment, as the kernel reads it (`CMSG_SPACE(1)`).
fn record_type_control(kind: u8) -> [u8; CONTROL] {
    let mut control = [0u8; CONTROL];
    control[..WORD].copy_from_slice(&(CMSG_HEADER + 1).to_ne_bytes());
    control[WORD..WORD + 4].copy_from_slice(&SOL_TLS.to_ne_bytes());
    control[WORD + 4..WORD + 8].copy_from_slice(&TLS_SET_RECORD_TYPE.to_ne_bytes());
    control[CMSG_HEADER] = kind;
    control
}

const WORD: usize = size_of::<usize>();
/// `CMSG_LEN(0)`: the header, padded.
const CMSG_HEADER: usize = (WORD + 8).next_multiple_of(WORD);
/// `CMSG_SPACE(1)`.
const CONTROL: usize = CMSG_HEADER + WORD;
const SOL_TLS: i32 = 282;
const TLS_SET_RECORD_TYPE: i32 = 1;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{install, receive, send_close_notify};

#[cfg(target_os = "linux")]
fn probe() -> Support {
    linux::probe()
}

#[cfg(not(target_os = "linux"))]
fn probe() -> Support {
    Support::unavailable("kernel TLS is Linux's")
}

#[cfg(test)]
mod tests;
