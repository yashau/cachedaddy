//! The minimum release age policy (`min_age`): which packages a cache holds back, for how long,
//! and which versions of a listing that holds. Pure: no clock (the caller passes `now`), no I/O,
//! so it runs under Miri. The fetcher applies it (`fetch::aged`); protocols read the times
//! ([`cachedaddy_api::Protocol::aged`] and the hooks after it).

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{HumanDuration, Released};
use serde::{Deserialize, Serialize};

/// What a policy does with a held version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Leaves it out of listings and refuses its artefacts.
    #[default]
    Enforce,
    /// Serves everything as without a policy, but logs and counts what it would hold: for
    /// trying a policy out before enforcing it.
    Report,
}

impl Mode {
    /// Its name, as configured and logged.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Enforce => "enforce",
            Self::Report => "report",
        }
    }
}

/// The top-level `[min_age]` section: the default of every cache whose protocol supports a
/// minimum release age.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Defaults {
    /// How long after its release a version is held; none (the default) holds nothing unless a
    /// cache sets its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age: Option<HumanDuration>,
    /// `enforce` (the default) or `report`.
    pub mode: Mode,
}

/// A cache's `min_age` table. Each key left out takes `[min_age]`'s.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// How long after its release a version is held; `0ms` holds nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age: Option<HumanDuration>,
    /// `enforce` or `report`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    /// Packages never held, as patterns of the protocol's package names: `*` any run of
    /// characters but `/`, `**` any run at all (`@myorg/*`, `github.com/myorg/**`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exempt: Vec<String>,
    /// Ages of their own for named packages, before the exemptions and the cache's age; `0ms`
    /// exempts one.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub packages: BTreeMap<String, HumanDuration>,
}

impl Settings {
    /// What is wrong with these settings, as (key within the table, message) pairs.
    #[must_use]
    pub fn problems(&self) -> Vec<(String, String)> {
        let mut problems = Vec::new();
        for (index, pattern) in self.exempt.iter().enumerate() {
            if pattern.is_empty() {
                problems.push((format!("exempt[{index}]"), "must not be empty".to_owned()));
            }
        }
        for name in self.packages.keys() {
            if name.is_empty() || name.contains('*') {
                problems.push((
                    format!("packages.{name}"),
                    "must name one package (patterns go in exempt)".to_owned(),
                ));
            }
        }
        problems
    }
}

/// One cache's policy, built from its settings and the defaults with the protocol's name
/// normalisation applied to every name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    mode: Mode,
    age: Duration,
    exempt: Vec<String>,
    packages: HashMap<String, Duration>,
}

impl Policy {
    /// The policy of a cache, or `None` when it holds nothing: no age anywhere and no package
    /// with one of its own.
    #[must_use]
    pub fn new(
        cache: Option<&Settings>,
        defaults: &Defaults,
        normalise: impl Fn(&str) -> String,
    ) -> Option<Self> {
        let empty = Settings::default();
        let cache = cache.unwrap_or(&empty);
        let age = cache
            .age
            .or(defaults.age)
            .map_or(Duration::ZERO, |age| age.0);
        let packages: HashMap<String, Duration> = cache
            .packages
            .iter()
            .map(|(name, age)| (normalise(name), age.0))
            .collect();
        if age.is_zero() && packages.values().all(Duration::is_zero) {
            return None;
        }
        Some(Self {
            mode: cache.mode.unwrap_or(defaults.mode),
            age,
            exempt: cache.exempt.iter().map(|p| normalise(p)).collect(),
            packages,
        })
    }

    /// Enforced or only reported.
    #[must_use]
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    /// How long `package`'s versions are held: its own age, else none when an exemption matches
    /// it, else the cache's. `None` holds nothing.
    #[must_use]
    pub fn age_for(&self, package: &str) -> Option<Duration> {
        let age = match self.packages.get(package) {
            Some(age) => *age,
            None if self.exempt.iter().any(|p| matches(p, package)) => Duration::ZERO,
            None => self.age,
        };
        (!age.is_zero()).then_some(age)
    }

    /// The longest age any package is held for: the cache's or a package's own. A listing of
    /// several packages' versions (a conda subdir's repodata) reads its times as far back as that
    /// (each version is then judged by its own package's age). `None` holds nothing.
    #[must_use]
    pub fn max_age(&self) -> Option<Duration> {
        let age = self
            .packages
            .values()
            .copied()
            .fold(self.age, Duration::max);
        (!age.is_zero()).then_some(age)
    }

    /// How long the versions of a listing of `package` are held: its age, or for a listing of
    /// several packages' versions (`package` empty) the longest. `None` holds nothing.
    #[must_use]
    pub fn listing_age(&self, package: &str) -> Option<Duration> {
        if package.is_empty() {
            self.max_age()
        } else {
            self.age_for(package)
        }
    }

    /// Judges the versions of a listing of `package`: each by its age, or for a listing of
    /// several packages' versions (`package` empty) each by its own package's, as `package_of`
    /// names it (a version it cannot place by the longest age).
    #[must_use]
    pub fn judge(
        &self,
        versions: &[(String, Released)],
        package: &str,
        package_of: impl Fn(&str) -> Option<String>,
        now: SystemTime,
    ) -> Judgement {
        let Some(age) = self.listing_age(package) else {
            return Judgement::default();
        };
        if !package.is_empty() {
            return judge(versions, age, now);
        }
        let age_of = |version: &str| package_of(version).map_or(Some(age), |p| self.age_for(&p));
        judge_by(versions, age_of, now)
    }
}

/// How long ago `at` was, in whole hours, for a message.
#[must_use]
pub fn hours_ago(at: SystemTime, now: SystemTime) -> u64 {
    now.duration_since(at).map_or(0, |ago| ago.as_secs() / 3600)
}

/// Whether `name` matches `pattern`: `**` any run of characters, `*` any run without `/`,
/// everything else itself.
#[must_use]
pub fn matches(pattern: &str, name: &str) -> bool {
    glob(pattern.as_bytes(), name.as_bytes(), 0)
}

/// [`matches`], backtracking: patterns come from configuration and names are short; the depth
/// bound keeps a pattern of many stars from recursing without end.
fn glob(pattern: &[u8], name: &[u8], depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    match pattern {
        [] => name.is_empty(),
        [b'*', b'*', rest @ ..] => (0..=name.len()).any(|i| glob(rest, &name[i..], depth + 1)),
        [b'*', rest @ ..] => {
            let run = name.iter().position(|&b| b == b'/').unwrap_or(name.len());
            (0..=run).any(|i| glob(rest, &name[i..], depth + 1))
        }
        [first, rest @ ..] => name
            .split_first()
            .is_some_and(|(n, tail)| n == first && glob(rest, tail, depth)),
    }
}

/// What a policy makes of a listing's release times.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Judgement {
    /// The versions held, in the listing's order.
    pub held: Vec<String>,
    /// When the first held version with a known time matures, and the listing changes: the
    /// filtered document is good until then. `None` when nothing held will mature (none held,
    /// or only versions of unknown time).
    pub until: Option<SystemTime>,
}

/// Judges each version: held when released less than `age` before `now`, or at an unknown time.
#[must_use]
pub fn judge(versions: &[(String, Released)], age: Duration, now: SystemTime) -> Judgement {
    judge_by(versions, |_| Some(age), now)
}

/// Judges each version by the age `age_of` gives it (`None`: never held): held when released
/// less than that before `now`, or at an unknown time.
#[must_use]
pub fn judge_by(
    versions: &[(String, Released)],
    age_of: impl Fn(&str) -> Option<Duration>,
    now: SystemTime,
) -> Judgement {
    let mut judgement = Judgement::default();
    for (version, released) in versions {
        let Some(age) = age_of(version) else {
            continue;
        };
        match released {
            Released::At(at) => {
                let matures = at.checked_add(age).unwrap_or(SystemTime::UNIX_EPOCH);
                if matures > now {
                    judgement.held.push(version.clone());
                    judgement.until = Some(judgement.until.map_or(matures, |u| u.min(matures)));
                }
            }
            Released::Unknown => judgement.held.push(version.clone()),
        }
    }
    judgement
}

/// An age for a message: whole days, else hours, else minutes.
#[derive(Debug, Clone, Copy)]
pub struct HumanAge(pub Duration);

impl std::fmt::Display for HumanAge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seconds = self.0.as_secs();
        if seconds >= 86_400 && seconds.is_multiple_of(86_400) {
            write!(f, "{}d", seconds / 86_400)
        } else if seconds >= 3600 && seconds.is_multiple_of(3600) {
            write!(f, "{}h", seconds / 3600)
        } else {
            write!(f, "{}m", seconds / 60)
        }
    }
}

/// `versions` for a log line: the first 32, then how many more.
#[must_use]
pub fn some_of(versions: &[String]) -> String {
    let mut text = versions
        .iter()
        .take(32)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    if versions.len() > 32 {
        let _ = std::fmt::Write::write_fmt(
            &mut text,
            format_args!(" and {} more", versions.len() - 32),
        );
    }
    text
}

/// Whether a version released at `released` is held at `now`.
#[must_use]
pub fn held(released: Released, age: Duration, now: SystemTime) -> bool {
    match released {
        Released::At(at) => at.checked_add(age).is_none_or(|matures| matures > now),
        Released::Unknown => true,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, SystemTime};

    use cachedaddy_api::{HumanDuration, Released};

    use super::{
        Defaults, HumanAge, Judgement, Mode, Policy, Settings, hours_ago, judge, matches, some_of,
    };

    const DAY: Duration = Duration::from_hours(24);

    fn days(n: u64) -> HumanDuration {
        HumanDuration(DAY * u32::try_from(n).unwrap())
    }

    #[test]
    fn patterns_match_within_or_across_segments() {
        assert!(matches("@myorg/*", "@myorg/tool"));
        assert!(!matches("@myorg/*", "@myorg/tool/extra"));
        assert!(!matches("@myorg/*", "@other/tool"));
        assert!(matches("github.com/myorg/**", "github.com/myorg/a/b/v2"));
        assert!(!matches("github.com/myorg/**", "github.com/myorgx/a"));
        assert!(matches("django-*", "django-rest-framework"));
        assert!(matches("left-pad", "left-pad"));
        assert!(!matches("left-pad", "left-pads"));
        assert!(matches("*", "anything"));
        assert!(!matches("*", "vendor/name"));
        assert!(matches("**", "vendor/name"));
        assert!(matches("a*b*c", "aXbYc"));
        assert!(!matches("a*b*c", "aXbY"));
    }

    #[test]
    fn a_package_takes_its_own_age_then_an_exemption_then_the_caches_then_the_default() {
        let mut packages = BTreeMap::new();
        packages.insert("Slow_Pkg".to_owned(), days(7));
        packages.insert("@myorg/pinned".to_owned(), days(1));
        packages.insert("fast".to_owned(), HumanDuration(Duration::ZERO));
        let settings = Settings {
            age: None,
            mode: None,
            exempt: vec!["@myorg/*".to_owned()],
            packages,
        };
        let defaults = Defaults {
            age: Some(days(3)),
            mode: Mode::Report,
        };
        let policy = Policy::new(Some(&settings), &defaults, str::to_lowercase).unwrap();
        assert_eq!(policy.mode(), Mode::Report);
        assert_eq!(policy.age_for("left-pad"), Some(DAY * 3));
        // Names normalised as the protocol does.
        assert_eq!(policy.age_for("slow_pkg"), Some(DAY * 7));
        assert_eq!(policy.age_for("@myorg/tool"), None);
        // Its own age wins over the exemption that would match it.
        assert_eq!(policy.age_for("@myorg/pinned"), Some(DAY));
        assert_eq!(policy.age_for("fast"), None);
    }

    #[test]
    fn a_cache_without_an_age_anywhere_has_no_policy() {
        assert_eq!(Policy::new(None, &Defaults::default(), str::to_owned), None);
        let off = Settings {
            age: Some(HumanDuration(Duration::ZERO)),
            ..Settings::default()
        };
        let defaults = Defaults {
            age: Some(days(3)),
            mode: Mode::Enforce,
        };
        // `0ms` on the cache overrides the default.
        assert_eq!(Policy::new(Some(&off), &defaults, str::to_owned), None);
        // The default alone applies.
        assert_eq!(
            Policy::new(None, &defaults, str::to_owned)
                .unwrap()
                .age_for("x"),
            Some(DAY * 3)
        );
        // One package with an age is a policy, for it alone.
        let mut packages = BTreeMap::new();
        packages.insert("risky".to_owned(), days(2));
        let one = Settings {
            packages,
            ..Settings::default()
        };
        let policy = Policy::new(Some(&one), &Defaults::default(), str::to_owned).unwrap();
        assert_eq!(policy.age_for("risky"), Some(DAY * 2));
        assert_eq!(policy.age_for("other"), None);
    }

    #[test]
    fn versions_younger_than_the_age_or_of_unknown_time_are_held_until_the_first_matures() {
        let now = SystemTime::UNIX_EPOCH + DAY * 100;
        let versions = vec![
            ("1.0.0".to_owned(), Released::At(now - DAY * 30)),
            ("1.1.0".to_owned(), Released::At(now - DAY * 2)),
            ("1.2.0".to_owned(), Released::Unknown),
            (
                "1.3.0".to_owned(),
                Released::At(now - Duration::from_hours(1)),
            ),
            // Exactly the age: matured.
            ("0.9.0".to_owned(), Released::At(now - DAY * 3)),
        ];
        assert_eq!(
            judge(&versions, DAY * 3, now),
            Judgement {
                held: vec!["1.1.0".to_owned(), "1.2.0".to_owned(), "1.3.0".to_owned()],
                until: Some(now + DAY),
            }
        );
        assert_eq!(judge(&versions[..1], DAY * 3, now), Judgement::default());
        let unknown = judge(&versions[2..3], DAY * 3, now);
        assert_eq!(unknown.held, vec!["1.2.0".to_owned()]);
        assert_eq!(unknown.until, None);
        assert!(super::held(Released::At(now - DAY), DAY * 3, now));
        assert!(!super::held(Released::At(now - DAY * 4), DAY * 3, now));
        assert!(super::held(Released::Unknown, DAY * 3, now));
    }

    #[test]
    fn a_listing_of_several_packages_judges_each_version_by_its_own_package() {
        let mut packages = BTreeMap::new();
        packages.insert("slow".to_owned(), days(7));
        packages.insert("fast".to_owned(), HumanDuration(Duration::ZERO));
        let settings = Settings {
            age: Some(days(3)),
            packages,
            ..Settings::default()
        };
        let policy = Policy::new(Some(&settings), &Defaults::default(), str::to_owned).unwrap();
        // Read as far back as the longest age; one package's listing at its own.
        assert_eq!(policy.max_age(), Some(DAY * 7));
        assert_eq!(policy.listing_age(""), Some(DAY * 7));
        assert_eq!(policy.listing_age("other"), Some(DAY * 3));
        assert_eq!(policy.listing_age("fast"), None);
        let now = SystemTime::UNIX_EPOCH + DAY * 100;
        let five_days = Released::At(now - DAY * 5);
        let versions = vec![
            ("slow-1-0".to_owned(), five_days),
            ("other-1-0".to_owned(), five_days),
            ("fast-1-0".to_owned(), Released::Unknown),
            ("unplaced".to_owned(), five_days),
        ];
        let package_of = |version: &str| {
            version
                .rsplit_once("-1-")
                .map(|(package, _)| package.to_owned())
        };
        let judgement = policy.judge(&versions, "", package_of, now);
        // slow's 7 days hold it; other's 3 have passed; fast is never held; a version whose
        // package is unknown is held for the longest age.
        assert_eq!(judgement.held, ["slow-1-0", "unplaced"]);
        assert_eq!(judgement.until, Some(now + DAY * 2));
        // One package's listing: every version at that package's age.
        let judgement = policy.judge(&versions, "other", package_of, now);
        assert_eq!(judgement.held, ["fast-1-0"]);
        assert_eq!(hours_ago(now - DAY, now), 24);
        assert_eq!(hours_ago(now + DAY, now), 0);
        assert_eq!(some_of(&["a".to_owned(), "b".to_owned()]), "a b");
        let many: Vec<String> = (0..40).map(|i| i.to_string()).collect();
        assert!(some_of(&many).ends_with("31 and 8 more"));
        assert_eq!(HumanAge(DAY * 3).to_string(), "3d");
    }

    #[test]
    fn settings_name_bad_patterns_and_packages() {
        let mut packages = BTreeMap::new();
        packages.insert("@org/*".to_owned(), days(1));
        let settings = Settings {
            exempt: vec![String::new()],
            packages,
            ..Settings::default()
        };
        let problems: Vec<String> = settings.problems().into_iter().map(|(k, _)| k).collect();
        assert_eq!(problems, ["exempt[0]", "packages.@org/*"]);
    }
}
