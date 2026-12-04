//! Signed requests between replicas: HMAC-SHA256 with the cluster's shared secret over the
//! method, the path, the holder's address, the cache, the key, the time and a nonce. The holder
//! accepts a request whose time is within its window of its own clock, whose signature is made
//! with either of its two secrets (the current one and the one being rotated), and whose nonce
//! it has not seen within twice the window; so a captured request cannot be sent again, to this
//! holder or (since its address is signed) to another one.

use std::collections::{HashSet, VecDeque};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::hmac;
use aws_lc_rs::rand::{SecureRandom as _, SystemRandom};
use cachedaddy_api::Secret;
use http::HeaderMap;

/// The request's time, in seconds since the Unix epoch.
pub(crate) const TIME: &str = "x-cachedaddy-time";
/// Its nonce: 16 random bytes in hex.
pub(crate) const NONCE: &str = "x-cachedaddy-nonce";
/// Its signature: the HMAC in hex.
pub(crate) const SIGNATURE: &str = "x-cachedaddy-signature";

/// The most nonces remembered at once; past it requests are refused (busy) until old ones
/// expire, so a flood of validly signed requests cannot grow memory without bound.
const MAX_NONCES: usize = 100_000;

/// What a signature covers.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Signed<'a> {
    pub(crate) method: &'a str,
    pub(crate) path: &'a str,
    /// The holder's advertised `host:port`, as the lease names it.
    pub(crate) authority: &'a str,
    pub(crate) cache: &'a str,
    pub(crate) key: &'a str,
    pub(crate) time: u64,
    pub(crate) nonce: &'a str,
}

impl Signed<'_> {
    /// The signed message: a version tag, then each field with its length, so no two requests
    /// have the same message.
    fn message(&self) -> Vec<u8> {
        let mut message = b"cachedaddy-internal-v1\n".to_vec();
        let time = self.time.to_string();
        for field in [
            self.method,
            self.path,
            self.authority,
            self.cache,
            self.key,
            &time,
            self.nonce,
        ] {
            message.extend_from_slice(field.len().to_string().as_bytes());
            message.push(b':');
            message.extend_from_slice(field.as_bytes());
            message.push(b'\n');
        }
        message
    }
}

/// The cluster's secrets: requests are signed with the first and accepted with either.
pub(crate) struct Keys {
    sign: hmac::Key,
    rotating: Option<hmac::Key>,
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keys")
            .field("rotating", &self.rotating.is_some())
            .finish_non_exhaustive()
    }
}

impl Keys {
    pub(crate) fn new(secret: &Secret, rotating: Option<&Secret>) -> Self {
        let key = |secret: &Secret| hmac::Key::new(hmac::HMAC_SHA256, secret.expose().as_bytes());
        Self {
            sign: key(secret),
            rotating: rotating.map(key),
        }
    }

    /// The signature of `signed`, in hex.
    pub(crate) fn sign(&self, signed: &Signed<'_>) -> String {
        hex(hmac::sign(&self.sign, &signed.message()).as_ref())
    }

    /// Whether `signature` (hex) is `signed`'s with either secret, compared in constant time.
    fn verify(&self, signed: &Signed<'_>, signature: &str) -> bool {
        let Some(tag) = unhex(signature) else {
            return false;
        };
        let message = signed.message();
        let current = hmac::verify(&self.sign, &message, &tag).is_ok();
        let rotating = self
            .rotating
            .as_ref()
            .is_some_and(|key| hmac::verify(key, &message, &tag).is_ok());
        current | rotating
    }
}

/// A fresh nonce: 16 random bytes, in hex.
pub(crate) fn nonce() -> String {
    let mut bytes = [0u8; 16];
    // The system's generator; it fails only where there is none at all.
    if SystemRandom::new().fill(&mut bytes).is_err() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        bytes = now.as_nanos().to_le_bytes();
    }
    hex(&bytes)
}

/// Seconds since the Unix epoch at `time`.
pub(crate) fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Why a request was refused. Each is counted by its [`Refusal::reason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// A signing field is missing or malformed.
    Malformed,
    /// Its time is outside the window.
    Expired,
    /// The signature is not one of the secrets'.
    Signature,
    /// Its nonce was seen already.
    Replayed,
    /// Too many nonces are remembered.
    Busy,
}

impl Refusal {
    pub(crate) const fn reason(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Expired => "expired",
            Self::Signature => "signature",
            Self::Replayed => "replayed",
            Self::Busy => "busy",
        }
    }
}

/// The holder's side: checks signatures and remembers nonces.
#[derive(Debug)]
pub(crate) struct Verifier {
    keys: Keys,
    window: Duration,
    /// This replica's advertised `host:port`, which a request to it signs.
    authority: String,
    seen: Mutex<Seen>,
}

/// The nonces seen and when each may be forgotten, oldest first.
#[derive(Debug, Default)]
struct Seen {
    nonces: HashSet<String>,
    order: VecDeque<(SystemTime, String)>,
}

impl Verifier {
    pub(crate) fn new(keys: Keys, window: Duration, authority: String) -> Self {
        Self {
            keys,
            window,
            authority,
            seen: Mutex::default(),
        }
    }

    /// Accepts or refuses a request for `cache`'s `key` with these headers at `now`.
    pub(crate) fn verify(
        &self,
        method: &str,
        path: &str,
        cache: &str,
        key: &str,
        headers: &HeaderMap,
        now: SystemTime,
    ) -> Result<(), Refusal> {
        let text = |name| headers.get(name).and_then(|v| v.to_str().ok());
        let (Some(time), Some(nonce), Some(signature)) = (text(TIME), text(NONCE), text(SIGNATURE))
        else {
            return Err(Refusal::Malformed);
        };
        let time: u64 = time.parse().map_err(|_| Refusal::Malformed)?;
        if nonce.len() != 32 || unhex(nonce).is_none() {
            return Err(Refusal::Malformed);
        }
        let signed = Signed {
            method,
            path,
            authority: &self.authority,
            cache,
            key,
            time,
            nonce,
        };
        // The signature first, so a request nobody signed tells nothing about the clock and
        // leaves no nonce behind.
        if !self.keys.verify(&signed, signature) {
            return Err(Refusal::Signature);
        }
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some((until, _)) = seen.order.front() {
            if *until > now {
                break;
            }
            if let Some((_, old)) = seen.order.pop_front() {
                seen.nonces.remove(&old);
            }
        }
        if seconds(now).abs_diff(time) > self.window.as_secs() {
            return Err(Refusal::Expired);
        }
        if seen.nonces.contains(nonce) {
            return Err(Refusal::Replayed);
        }
        if seen.nonces.len() >= MAX_NONCES {
            return Err(Refusal::Busy);
        }
        // Past twice the window its time is refused anyway, whichever way the clocks differ.
        seen.nonces.insert(nonce.to_owned());
        seen.order
            .push_back((now + self.window * 2, nonce.to_owned()));
        Ok(())
    }
}

/// `bytes` in lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// The bytes of a hex string, either case; `None` if it is not hex.
pub(crate) fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use cachedaddy_api::Secret;
    use http::{HeaderMap, HeaderValue};

    use super::{
        Keys, NONCE, Refusal, SIGNATURE, Signed, TIME, Verifier, hex, nonce, seconds, unhex,
    };

    const SECRET: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";
    const PATH: &str = "/internal/v1/flights/test/6b6579";

    fn keys(secret: &str, rotating: Option<&str>) -> Keys {
        Keys::new(&Secret::new(secret), rotating.map(Secret::new).as_ref())
    }

    /// The headers of a request signed with `secret` for `authority` at `time`.
    fn signed(secret: &str, authority: &str, time: SystemTime, nonce: &str) -> HeaderMap {
        let signature = keys(secret, None).sign(&Signed {
            method: "GET",
            path: PATH,
            authority,
            cache: "test",
            key: "key",
            time: seconds(time),
            nonce,
        });
        let mut headers = HeaderMap::new();
        headers.insert(TIME, HeaderValue::from(seconds(time)));
        headers.insert(NONCE, HeaderValue::from_str(nonce).unwrap());
        headers.insert(SIGNATURE, HeaderValue::from_str(&signature).unwrap());
        headers
    }

    fn verifier(rotating: Option<&str>) -> Verifier {
        Verifier::new(
            keys(SECRET, rotating),
            Duration::from_secs(30),
            "10.0.0.1:9465".to_owned(),
        )
    }

    fn check(v: &Verifier, headers: &HeaderMap, now: SystemTime) -> Result<(), Refusal> {
        v.verify("GET", PATH, "test", "key", headers, now)
    }

    #[test]
    fn a_request_signed_with_the_secret_is_accepted_once() {
        let v = verifier(None);
        let now = SystemTime::now();
        let headers = signed(SECRET, "10.0.0.1:9465", now, &nonce());
        assert_eq!(check(&v, &headers, now), Ok(()));
        assert_eq!(
            check(&v, &headers, now + Duration::from_secs(1)),
            Err(Refusal::Replayed),
            "the same request again"
        );
    }

    #[test]
    fn a_wrong_secret_or_changed_field_is_refused() {
        let v = verifier(None);
        let now = SystemTime::now();
        let wrong = signed(OTHER, "10.0.0.1:9465", now, &nonce());
        assert_eq!(check(&v, &wrong, now), Err(Refusal::Signature));
        let elsewhere = signed(SECRET, "10.0.0.2:9465", now, &nonce());
        assert_eq!(
            check(&v, &elsewhere, now),
            Err(Refusal::Signature),
            "signed for another replica"
        );
        let headers = signed(SECRET, "10.0.0.1:9465", now, &nonce());
        assert_eq!(
            v.verify("GET", PATH, "test", "other-key", &headers, now),
            Err(Refusal::Signature),
            "another key"
        );
        assert_eq!(
            v.verify("HEAD", PATH, "test", "key", &headers, now),
            Err(Refusal::Signature),
            "another method"
        );
        assert_eq!(check(&v, &HeaderMap::new(), now), Err(Refusal::Malformed));
    }

    #[test]
    fn a_request_outside_the_window_is_refused() {
        let v = verifier(None);
        let now = SystemTime::now();
        let old = signed(
            SECRET,
            "10.0.0.1:9465",
            now - Duration::from_secs(31),
            &nonce(),
        );
        assert_eq!(check(&v, &old, now), Err(Refusal::Expired));
        let ahead = signed(
            SECRET,
            "10.0.0.1:9465",
            now + Duration::from_secs(31),
            &nonce(),
        );
        assert_eq!(check(&v, &ahead, now), Err(Refusal::Expired));
        let skewed = signed(
            SECRET,
            "10.0.0.1:9465",
            now - Duration::from_secs(29),
            &nonce(),
        );
        assert_eq!(check(&v, &skewed, now), Ok(()), "within the window");
    }

    #[test]
    fn both_secrets_are_accepted_while_rotating() {
        let v = verifier(Some(OTHER));
        let now = SystemTime::now();
        for secret in [SECRET, OTHER] {
            let headers = signed(secret, "10.0.0.1:9465", now, &nonce());
            assert_eq!(check(&v, &headers, now), Ok(()), "{secret}");
        }
        let third = signed(
            "ffffffffffffffffffffffffffffffff",
            "10.0.0.1:9465",
            now,
            &nonce(),
        );
        assert_eq!(check(&v, &third, now), Err(Refusal::Signature));
    }

    #[test]
    fn nonces_are_forgotten_after_twice_the_window() {
        let v = verifier(None);
        let now = SystemTime::now();
        let headers = signed(SECRET, "10.0.0.1:9465", now, &nonce());
        assert_eq!(check(&v, &headers, now), Ok(()));
        let later = now + Duration::from_secs(61);
        assert_eq!(
            check(&v, &headers, later),
            Err(Refusal::Expired),
            "forgotten, but refused by its time"
        );
        assert!(v.seen.lock().unwrap().nonces.is_empty());
    }

    #[test]
    fn hex_round_trips() {
        assert_eq!(hex(&[0, 1, 0xab, 0xff]), "0001abff");
        assert_eq!(unhex("0001ABff"), Some(vec![0, 1, 0xab, 0xff]));
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
        assert_eq!(nonce().len(), 32);
        assert_ne!(nonce(), nonce());
    }
}
