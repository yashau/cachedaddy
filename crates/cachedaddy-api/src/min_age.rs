//! What a protocol tells the core so it can apply a minimum release age (`min_age`): versions
//! published less than a cache's `min_age` ago are left out of the documents that list them, so
//! resolvers pick an older one, and their artefacts are refused, so an install from a lockfile
//! that reads no metadata cannot fetch them either.
//!
//! The core decides what is held (from the times the protocol reads and the cache's policy); the
//! protocol only reads documents and writes them back without the held versions. Both steps are
//! pure, like the rest of [`Protocol`](crate::Protocol).

use std::cmp::Ordering;
use std::time::{Duration, SystemTime};

use crate::{Document, Headers};

/// What a request is to a minimum release age policy ([`Protocol::aged`](crate::Protocol::aged)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Aged {
    /// A document listing versions of one package: served without the versions still held.
    Listing(Listing),
    /// One version's artefact (a tarball, a wheel, a crate, a module zip): refused while that
    /// version is held.
    Artefact(Artefact),
}

/// A document that lists versions ([`Aged::Listing`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// The package, named as the protocol normalises names
    /// ([`Protocol::package_name`](crate::Protocol::package_name)): what the policy's exemptions
    /// and per-package ages match. Empty for a listing of several packages' versions (a conda
    /// subdir's repodata), each judged by its own package's age
    /// ([`Protocol::version_package`](crate::Protocol::version_package)); the denylist, which
    /// names one package's versions, does not filter it.
    pub package: String,
    /// The document the times are read from and that is filtered, when it is not the request's
    /// own: npm's full packument for a request for the abbreviated one, which has no times.
    /// `None` filters the document the request's plan fetches.
    pub source: Option<Source>,
    /// What the request is served from that document, when one document serves several shapes
    /// (npm's abbreviated and full packuments from the full one): part of the filtered entry's
    /// key, so each shape is its own entry. Empty for one shape.
    pub view: String,
}

/// One version's artefact ([`Aged::Artefact`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artefact {
    /// The package, as for [`Listing::package`].
    pub package: String,
    /// The version, as the listing names it in [`Releases::versions`].
    pub version: String,
    /// The release time, when the request itself says it (a Go pseudo-version carries its
    /// commit time): then no listing is read.
    pub released: Option<SystemTime>,
    /// The document whose [`Protocol::release_times`](crate::Protocol::release_times) date the
    /// version: its package's packument, index file or project page. Besides a cached document
    /// it may be one classified [`Class::Dependent`](crate::Class::Dependent), whose own path is
    /// in another document (a conda package's shard, by the hash its subdir's shard index
    /// gives): planned from that one first, and a listing it does not name dates nothing.
    pub listing: Source,
}

/// Another document of the same cache, as a path below the cache's prefix and the fields it is
/// classified with. The core classifies a `GET` of it with the request's `base_url` and serves
/// it to itself as to a client (looked up, coalesced, revalidated, stale on upstream failure), so
/// it is the entry clients' own requests for it read. Its plan must be
/// [`Class::Immutable`](crate::Class::Immutable) or [`Class::Mutable`](crate::Class::Mutable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The path below the cache's prefix.
    pub path: String,
    /// The fields it is classified with, such as an `Accept`.
    pub headers: Headers,
}

impl Source {
    /// The document at `path`, classified without fields.
    #[must_use]
    pub fn path(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            headers: Headers::new(),
        }
    }
}

/// A [`Source`] and what the core found there: the whole document (decoded), or `None` when
/// upstream does not have it (404 or 410).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sourced {
    /// The source asked for.
    pub source: Source,
    /// Its document, if upstream has it.
    pub document: Option<Document>,
}

/// When a version was released, as a document says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Released {
    /// At this time.
    At(SystemTime),
    /// The document names the version but no time the protocol can read: held, since a policy
    /// that cannot tell must not let it through.
    Unknown,
}

/// What [`Protocol::release_times`](crate::Protocol::release_times) read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Releases {
    /// Each version the policy judges, with its release time. A version the document lists but
    /// this leaves out is served as listed and never judged here (its artefacts still are).
    pub versions: Vec<(String, Released)>,
    /// Further documents needed before the times are complete (Go's `.info` of each listed
    /// version): the core fetches them and asks again with them added to the sources. Empty
    /// when `versions` is final.
    pub more: Vec<Source>,
}

/// The time an RFC 3339 timestamp names (`2026-11-30T09:41:00Z`, `2014-12-05T20:20:39.123456Z`,
/// `2024-01-15T10:22:33+00:00`): a date, `T` (or `t`, or a space), a time with optional fractional
/// seconds, and `Z` or an offset. `None` for anything else, or a time before 1970.
#[must_use]
pub fn rfc3339(text: &str) -> Option<SystemTime> {
    let bytes = text.as_bytes();
    let number = |range: std::ops::Range<usize>| -> Option<u64> {
        let digits = bytes.get(range)?;
        digits.iter().try_fold(0u64, |value, &byte| {
            byte.is_ascii_digit()
                .then(|| value * 10 + u64::from(byte - b'0'))
        })
    };
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut at = 19;
    let mut nanos = 0u32;
    if bytes[at] == b'.' {
        at += 1;
        let start = at;
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            if at - start < 9 {
                nanos = nanos * 10 + u32::from(bytes[at] - b'0');
            }
            at += 1;
        }
        if at == start {
            return None;
        }
        for _ in (at - start)..9 {
            nanos *= 10;
        }
    }
    let offset: i64 = match bytes.get(at..)? {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let hours = number(at + 1..at + 3)?;
            let minutes = number(at + 4..at + 6)?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let seconds = i64::try_from(hours * 3600 + minutes * 60).ok()?;
            if *sign == b'+' { seconds } else { -seconds }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    let local = days * 86_400 + i64::try_from(hour * 3600 + minute * 60 + second).ok()?;
    let utc = u64::try_from(local - offset).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(utc, nanos))
}

fn leap(year: u64) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn days_in_month(year: u64, month: u64) -> u64 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to a date of the proleptic Gregorian calendar.
fn days_from_civil(year: u64, month: u64, day: u64) -> i64 {
    let before: u64 = (1..month).map(|m| days_in_month(year, m)).sum();
    let years = i64::try_from(year).unwrap_or(0) - 1970;
    // Leap days between 1970 and the start of `year`.
    let leaps = |y: i64| y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400);
    let leap_days = leaps(i64::try_from(year).unwrap_or(0) - 1) - leaps(1969);
    years * 365 + leap_days + i64::try_from(before + day - 1).unwrap_or(0)
}

/// A version as Semantic Versioning 2.0.0 reads it (`1.2.3`, `1.2.3-rc.1+build`), for ordering
/// and for telling pre-releases apart. A leading `v` (Go's) is the caller's to strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer<'a> {
    /// Major, minor and patch.
    pub core: [u64; 3],
    /// The pre-release identifiers, empty for a release.
    pub pre: Vec<&'a str>,
}

impl<'a> SemVer<'a> {
    /// Parses `text`; build metadata (`+...`) is dropped, as it plays no part in precedence.
    /// `None` when it is not `MAJOR.MINOR.PATCH`, each a number without a leading zero, with an
    /// optional pre-release of non-empty identifiers.
    #[must_use]
    pub fn parse(text: &'a str) -> Option<Self> {
        let text = text.split_once('+').map_or(text, |(version, _)| version);
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut parts = core.split('.');
        let mut numbers = [0u64; 3];
        for number in &mut numbers {
            let part = parts.next()?;
            if part.is_empty()
                || !part.bytes().all(|b| b.is_ascii_digit())
                || (part.len() > 1 && part.starts_with('0'))
            {
                return None;
            }
            *number = part.parse().ok()?;
        }
        if parts.next().is_some() {
            return None;
        }
        let pre = match pre {
            Some(pre) => {
                let identifiers: Vec<&str> = pre.split('.').collect();
                if identifiers.iter().any(|identifier| {
                    identifier.is_empty()
                        || !identifier
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }) {
                    return None;
                }
                identifiers
            }
            None => Vec::new(),
        };
        Some(Self { core: numbers, pre })
    }

    /// Whether it is a pre-release.
    #[must_use]
    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl Ord for SemVer<'_> {
    /// Semantic Versioning's precedence (section 11): the numbers, then a release above its
    /// pre-releases, then the pre-release identifiers in turn, numeric ones numerically and
    /// below alphanumeric ones, a longer list above its prefix.
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let numeric = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
                        let order = match (numeric(a), numeric(b)) {
                            (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
                            (true, false) => Ordering::Less,
                            (false, true) => Ordering::Greater,
                            (false, false) => a.cmp(b),
                        };
                        if order != Ordering::Equal {
                            return order;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

impl PartialOrd for SemVer<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::{SemVer, rfc3339};

    fn at(seconds: u64, nanos: u32) -> Option<SystemTime> {
        SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, nanos))
    }

    #[test]
    fn rfc3339_reads_the_forms_registries_write() {
        // crates.io's `pubtime`.
        assert_eq!(rfc3339("2014-12-05T20:20:39Z"), at(1_417_810_839, 0));
        // npm's `time`, PyPI's `upload-time`, with fractions.
        assert_eq!(
            rfc3339("2026-08-08T20:00:55.803Z"),
            at(1_786_219_255, 803_000_000)
        );
        assert_eq!(
            rfc3339("2010-06-29T19:56:36.719942Z"),
            at(1_277_841_396, 719_942_000)
        );
        // Composer's `time`, with an offset.
        assert_eq!(rfc3339("2026-11-16T10:43:05+00:00"), at(1_794_825_785, 0));
        assert_eq!(rfc3339("2026-11-16T12:43:05+02:00"), at(1_794_825_785, 0));
        assert_eq!(rfc3339("2026-11-16T08:13:05-02:30"), at(1_794_825_785, 0));
        // Leap years: 2024-02-29 exists, 2100-02-29 does not, 2000-02-29 does.
        assert_eq!(rfc3339("2024-02-29T00:00:00Z"), at(1_709_164_800, 0));
        assert_eq!(rfc3339("2000-02-29T00:00:00Z"), at(951_782_400, 0));
        assert_eq!(rfc3339("2100-02-29T00:00:00Z"), None);
        assert_eq!(rfc3339("1970-01-01T00:00:00Z"), at(0, 0));
        // More than nine digits of fraction are cut, not rounded.
        assert_eq!(
            rfc3339("1970-01-01T00:00:00.1234567891Z"),
            at(0, 123_456_789)
        );
    }

    #[test]
    fn rfc3339_refuses_anything_else() {
        for text in [
            "",
            "2026-11-30",
            "2026-11-30T09:41:00",
            "2026-11-30T09:41Z",
            "2026-13-01T00:00:00Z",
            "2026-11-31T00:00:00Z",
            "2026-11-30T24:00:00Z",
            "2026-11-30T09:41:00.Z",
            "2026-11-30T09:41:00+0100",
            "2026-11-30T09:41:00Zjunk",
            "1969-12-31T23:59:59Z",
            "２026-11-30T09:41:00Z",
        ] {
            assert_eq!(rfc3339(text), None, "{text}");
        }
    }

    #[test]
    fn semver_orders_as_the_specification_says() {
        // Section 11's own example, in order.
        let ordered = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.1",
            "1.10.0",
            "2.0.0",
        ];
        for pair in ordered.windows(2) {
            let (a, b) = (
                SemVer::parse(pair[0]).unwrap(),
                SemVer::parse(pair[1]).unwrap(),
            );
            assert!(a < b, "{} < {}", pair[0], pair[1]);
        }
        assert_eq!(SemVer::parse("1.2.3+build.5"), SemVer::parse("1.2.3"));
        assert!(SemVer::parse("1.0.0-rc.1").unwrap().is_prerelease());
        assert!(!SemVer::parse("1.0.0").unwrap().is_prerelease());
        for bad in [
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.2.3-",
            "1.2.3-a..b",
            "v1.2.3",
            "1.x.3",
        ] {
            assert_eq!(SemVer::parse(bad), None, "{bad}");
        }
    }
}
