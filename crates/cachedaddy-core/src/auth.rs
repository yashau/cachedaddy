//! Client credentials (R42): reading them from a request the way every ecosystem's clients send
//! them, the challenge a refusal carries, and the limit on refused credentials per client
//! address.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Duration;

use cachedaddy_api::Credential;
use tokio::time::Instant;

use crate::settings::AuthFailures;

/// The most client addresses whose refused credentials are remembered at once. Under Miri, which
/// runs only the tests, a small bound: filling the real one took its test over four minutes of
/// interpretation, and the forgetting is the same at any size.
const TRACKED: usize = if cfg!(miri) { 64 } else { 4096 };

/// The credential in an `Authorization` value: `Basic` (user and password), `Bearer` (a token),
/// or a token with no scheme word, as cargo sends one. `None` for a value that is none of these:
/// a `Basic` value that is not base64 of `user:password` in UTF-8, an empty token, or another
/// scheme (`Digest`, `Negotiate`), which no cache takes.
pub(crate) fn credential(value: &str) -> Option<Credential> {
    let value = value.trim();
    let Some((scheme, rest)) = value.split_once([' ', '\t']) else {
        // One word: cargo's bare registry token, unless it is a scheme with nothing after it.
        let scheme = value.eq_ignore_ascii_case("basic") || value.eq_ignore_ascii_case("bearer");
        return (!value.is_empty() && !scheme).then(|| Credential::Token(value.to_owned()));
    };
    let rest = rest.trim();
    if scheme.eq_ignore_ascii_case("basic") {
        let decoded = String::from_utf8(base64(rest)?).ok()?;
        let (user, password) = decoded.split_once(':')?;
        Some(Credential::Password {
            user: user.to_owned(),
            password: password.to_owned(),
        })
    } else if scheme.eq_ignore_ascii_case("bearer") {
        (!rest.is_empty() && !rest.contains(char::is_whitespace))
            .then(|| Credential::Token(rest.to_owned()))
    } else {
        None
    }
}

/// Decodes standard base64 (RFC 4648 section 4), padding optional; `None` if it is not.
pub(crate) fn base64(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    let unpadded = match text {
        [rest @ .., b'=', b'='] | [rest @ .., b'='] => rest,
        _ => text,
    };
    if unpadded.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(unpadded.len() / 4 * 3 + 2);
    let mut bits = 0u32;
    let mut count = 0u8;
    for &byte in unpadded {
        let sextet = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(sextet);
        count += 1;
        if count == 4 {
            out.extend_from_slice(&bits.to_be_bytes()[1..]);
            (bits, count) = (0, 0);
        }
    }
    // What is left holds 12 or 18 bits: one or two bytes, the rest of the bits zero.
    let (shift, bytes) = match count {
        0 => return Some(out),
        2 => (4, 1),
        3 => (2, 2),
        _ => return None,
    };
    if bits & ((1 << shift) - 1) != 0 {
        return None;
    }
    out.extend_from_slice(&(bits >> shift).to_be_bytes()[4 - bytes..]);
    Some(out)
}

/// The `WWW-Authenticate` value a cache's 401 carries. Every standard client either answers a
/// `Basic` challenge with its configured credentials (Maven, Gradle, git, pip and uv with a
/// keyring or `.netrc`, OCI clients) or sends them unasked and needs none (npm, cargo, Composer,
/// Go, apt). A `Bearer` challenge is never sent: an OCI client would start a token flow against
/// its realm.
pub(crate) fn challenge(cache: &str) -> String {
    format!("Basic realm=\"{cache}\", charset=\"UTF-8\"")
}

/// Refused credentials per client address, limited by a token bucket per address: `max` refusals
/// at once, then one more every `per / max`. Past it, a request that carries a credential is
/// answered 429 without asking any scheme, so guessing is slow and a password hash costs at most
/// that much CPU per address. Requests without a credential never count: a client's first,
/// unauthenticated try is how it learns of the challenge.
#[derive(Debug, Default)]
pub(crate) struct Failures {
    buckets: Mutex<HashMap<IpAddr, Bucket>>,
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    /// Refusals still allowed, as of `at`.
    tokens: f64,
    at: Instant,
}

impl Bucket {
    /// The tokens at `now`, refilled since `at`.
    fn tokens(&self, limit: AuthFailures, now: Instant) -> f64 {
        let max = f64::from(limit.max);
        let rate = max / limit.per.0.as_secs_f64().max(f64::MIN_POSITIVE);
        (self.tokens + now.saturating_duration_since(self.at).as_secs_f64() * rate).min(max)
    }
}

/// Addresses are counted per IPv4 address and per IPv6 `/64`, the block one host usually has,
/// so a host cannot step around the limit by changing its interface identifier.
fn key(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & !u128::from(u64::MAX)).into()),
        v4 @ IpAddr::V4(_) => v4,
    }
}

impl Failures {
    /// How long `address` must wait before its next credential is checked, or `None` if it may
    /// be checked now.
    pub(crate) fn retry_after(
        &self,
        limit: AuthFailures,
        address: IpAddr,
        now: Instant,
    ) -> Option<Duration> {
        let buckets = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tokens = buckets.get(&key(address))?.tokens(limit, now);
        (tokens < 1.0).then(|| {
            let per_token = limit.per.0.as_secs_f64() / f64::from(limit.max);
            Duration::from_secs_f64(((1.0 - tokens) * per_token).max(0.001))
        })
    }

    /// Counts one refused credential from `address`.
    pub(crate) fn refused(&self, limit: AuthFailures, address: IpAddr, now: Instant) {
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = key(address);
        if !buckets.contains_key(&key) && buckets.len() >= TRACKED {
            let max = f64::from(limit.max);
            // Forget the addresses whose buckets have refilled; failing that, the one with the
            // most refusals left, which matters least.
            buckets.retain(|_, bucket| bucket.tokens(limit, now) < max);
            if buckets.len() >= TRACKED
                && let Some(fullest) = buckets
                    .iter()
                    .max_by(|a, b| a.1.tokens(limit, now).total_cmp(&b.1.tokens(limit, now)))
                    .map(|(address, _)| *address)
            {
                buckets.remove(&fullest);
            }
        }
        let bucket = buckets.entry(key).or_insert(Bucket {
            tokens: f64::from(limit.max),
            at: now,
        });
        bucket.tokens = (bucket.tokens(limit, now) - 1.0).max(0.0);
        bucket.at = now;
    }

    /// The number of addresses remembered.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.buckets.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Duration;

    use cachedaddy_api::{Credential, HumanDuration};
    use tokio::time::Instant;

    use super::{Failures, TRACKED, base64, credential};
    use crate::settings::AuthFailures;

    fn password(user: &str, password: &str) -> Credential {
        Credential::Password {
            user: user.to_owned(),
            password: password.to_owned(),
        }
    }

    fn token(token: &str) -> Credential {
        Credential::Token(token.to_owned())
    }

    #[test]
    fn credentials_are_read_as_each_ecosystem_sends_them() {
        // "ci:s3cret:with:colons", as curl -u and every Basic client encode it.
        assert_eq!(
            credential("Basic Y2k6czNjcmV0OndpdGg6Y29sb25z"),
            Some(password("ci", "s3cret:with:colons"))
        );
        assert_eq!(credential("basic   Y2k6"), Some(password("ci", "")));
        // A token as the user name with no password, as pip writes `https://TOKEN@host/`.
        assert_eq!(credential("Basic dG9rOg=="), Some(password("tok", "")));
        assert_eq!(credential("Bearer npm_abc.def"), Some(token("npm_abc.def")));
        assert_eq!(credential("BEARER  npm_abc  "), Some(token("npm_abc")));
        // cargo sends its registry token with no scheme word.
        assert_eq!(credential("cio_abcdef"), Some(token("cio_abcdef")));
        assert_eq!(credential("  cio_abcdef "), Some(token("cio_abcdef")));
        for refused in [
            "",
            "Basic",
            "Basic !!!!",
            // "ci" with no colon.
            "Basic Y2k=",
            // Not UTF-8 (0xff 0x3a).
            "Basic /zo=",
            "Bearer",
            "Bearer two words",
            "Digest username=\"ci\"",
            "Negotiate YIIB",
        ] {
            assert_eq!(credential(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn base64_is_strict() {
        assert_eq!(base64("").unwrap(), b"");
        assert_eq!(base64("Zg==").unwrap(), b"f");
        assert_eq!(base64("Zg").unwrap(), b"f");
        assert_eq!(base64("Zm8=").unwrap(), b"fo");
        assert_eq!(base64("Zm9v").unwrap(), b"foo");
        assert_eq!(base64("Zm9vYg==").unwrap(), b"foob");
        assert_eq!(base64("+/+/").unwrap(), [0xfb, 0xff, 0xbf]);
        // Non-zero trailing bits, a lone sextet, a URL-safe letter, inner padding.
        for bad in ["Zh==", "Zm9=", "Z", "Zm9vY", "Zm9-", "Zg==Zg==", "Z=g="] {
            assert_eq!(base64(bad), None, "{bad:?}");
        }
    }

    const LIMIT: AuthFailures = AuthFailures {
        max: 3,
        per: HumanDuration(Duration::from_hours(1)),
    };

    #[test]
    fn refusals_are_limited_per_address_and_refill() {
        let failures = Failures::default();
        let start = Instant::now();
        let client = IpAddr::from([192, 0, 2, 1]);
        let other = IpAddr::from([192, 0, 2, 2]);
        for _ in 0..3 {
            assert_eq!(failures.retry_after(LIMIT, client, start), None);
            failures.refused(LIMIT, client, start);
        }
        // Three refusals an hour: the next comes in 20 minutes.
        assert_eq!(
            failures.retry_after(LIMIT, client, start),
            Some(Duration::from_mins(20))
        );
        assert_eq!(failures.retry_after(LIMIT, other, start), None);
        // The same address through a dual-stack socket is the same client.
        let mapped = IpAddr::from(Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped());
        assert!(failures.retry_after(LIMIT, mapped, start).is_some());
        let later = start + Duration::from_mins(15);
        assert_eq!(
            failures.retry_after(LIMIT, client, later),
            Some(Duration::from_mins(5))
        );
        let refilled = start + Duration::from_mins(20);
        assert_eq!(failures.retry_after(LIMIT, client, refilled), None);
        failures.refused(LIMIT, client, refilled);
        assert!(failures.retry_after(LIMIT, client, refilled).is_some());
    }

    #[test]
    fn an_ipv6_host_counts_as_its_slash_64() {
        let failures = Failures::default();
        let now = Instant::now();
        let first: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let same: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        let next: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        for _ in 0..3 {
            failures.refused(LIMIT, first, now);
        }
        assert!(failures.retry_after(LIMIT, same, now).is_some());
        assert_eq!(failures.retry_after(LIMIT, next, now), None);
    }

    #[test]
    fn the_addresses_remembered_are_bounded() {
        let failures = Failures::default();
        let now = Instant::now();
        let limited = IpAddr::from([198, 51, 100, 1]);
        for _ in 0..3 {
            failures.refused(LIMIT, limited, now);
        }
        for i in 0..u32::try_from(TRACKED).unwrap() + 10 {
            failures.refused(LIMIT, IpAddr::from((10u32 << 24 | i).to_be_bytes()), now);
        }
        assert_eq!(failures.len(), TRACKED);
        // The address out of refusals is the last to be forgotten.
        assert!(failures.retry_after(LIMIT, limited, now).is_some());
    }
}
