//! Versions for a cache's denylist: the version a distribution's file name carries, and PEP
//! 440's normal form, so an entry matches however a release is spelt.
//!
//! - A wheel's name is `{name}-{version}(-{build})?-{python}-{abi}-{platform}.whl`, its version
//!   already normalised (the wheel specification, *File name convention*). A source
//!   distribution's is `{name}-{version}.tar.gz` (or `.zip`, and older suffixes), its name with
//!   `-` replaced, so the version follows the last `-`.
//! - PEP 440 (*Normalization*): lowercase; a leading `v` dropped; `alpha`, `beta`, `c`, `pre`
//!   and `preview` are `a`, `b`, `rc`, `rc` and `rc`; `rev` and `r` are `post`; separators
//!   between the parts and a missing number (`1.0a` is `1.0a0`) normalised; an implicit post
//!   release (`1.0-1`) is `1.0.post1`; a local version's separators are `.`. Comparison treats
//!   release segments padded with zeros as equal (`1.0` == `1.0.0`), so trailing zeros are
//!   dropped here; a zero epoch too.

use std::fmt::Write as _;

/// The suffixes of distribution files, longest first.
const SUFFIXES: [&str; 9] = [
    ".whl", ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.Z", ".tgz", ".tar", ".zip", ".egg",
];

/// The version a distribution file's name carries, if it is one: `None` for anything else, a
/// version written as a version included.
#[must_use]
pub(crate) fn of_file(filename: &str) -> Option<&str> {
    let filename = filename
        .strip_suffix(".metadata")
        .or_else(|| filename.strip_suffix(".asc"))
        .unwrap_or(filename);
    let (stem, suffix) = SUFFIXES
        .iter()
        .find_map(|suffix| Some((filename.strip_suffix(suffix)?, *suffix)))?;
    match suffix {
        // `{name}-{version}-...`: the name has no `-` in a wheel.
        ".whl" | ".egg" => stem.split('-').nth(1),
        _ => stem.rsplit_once('-').map(|(_, version)| version),
    }
    .filter(|version| !version.is_empty())
}

/// `version`, or the version of the file it names, in PEP 440's normal form, trailing zero
/// release segments dropped; a version PEP 440 cannot read, lowercased as it is.
#[must_use]
pub(crate) fn normal(version: &str) -> String {
    let version = of_file(version).unwrap_or(version).trim().to_lowercase();
    parse(&version).unwrap_or(version)
}

/// [`normal`] for a version PEP 440 reads.
fn parse(version: &str) -> Option<String> {
    let version = version.strip_prefix('v').unwrap_or(version);
    let (public, local) = match version.split_once('+') {
        Some((public, local)) => (public, Some(local)),
        None => (version, None),
    };
    let (epoch, rest) = match public.split_once('!') {
        Some((epoch, rest)) => (epoch.parse::<u64>().ok()?, rest),
        None => (0, public),
    };
    // The release segment: numbers separated by dots.
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    let (release, mut tail) = rest.split_at(end);
    let release = release.trim_end_matches('.');
    if release.is_empty() {
        return None;
    }
    // What the release consumed of a trailing separator belongs to the tail.
    if rest[..end].ends_with('.') {
        tail = &rest[release.len()..];
    }
    let mut numbers: Vec<u64> = release
        .split('.')
        .map(|n| n.parse().ok())
        .collect::<Option<_>>()?;
    while numbers.len() > 1 && numbers.last() == Some(&0) {
        numbers.pop();
    }
    let mut out = String::new();
    if epoch != 0 {
        let _ = write!(out, "{epoch}!");
    }
    out.push_str(
        &numbers
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join("."),
    );
    let (mut pre, mut post, mut dev) = (None, None, None);
    let mut rest = tail;
    while !rest.is_empty() {
        let separated = rest.starts_with(['.', '-', '_']);
        rest = rest.trim_start_matches(['.', '-', '_']);
        let word_end = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        let (word, after) = rest.split_at(word_end);
        let after = if word.is_empty() {
            after
        } else {
            after.trim_start_matches(['.', '-', '_'])
        };
        let number_end = after
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after.len());
        let (number, next) = after.split_at(number_end);
        let n: u64 = if number.is_empty() {
            0
        } else {
            number.parse().ok()?
        };
        // Each part at most once.
        let slot = match word {
            "a" | "alpha" => set(&mut pre, ("a", n)),
            "b" | "beta" => set(&mut pre, ("b", n)),
            "rc" | "c" | "pre" | "preview" => set(&mut pre, ("rc", n)),
            "post" | "rev" | "r" => set(&mut post, n),
            "dev" => set(&mut dev, n),
            // `1.0-1`: an implicit post release, which needs its `-` and a number.
            "" if separated && !number.is_empty() => set(&mut post, n),
            _ => false,
        };
        if !slot {
            return None;
        }
        rest = next;
    }
    if let Some((kind, n)) = pre {
        let _ = write!(out, "{kind}{n}");
    }
    if let Some(n) = post {
        let _ = write!(out, ".post{n}");
    }
    if let Some(n) = dev {
        let _ = write!(out, ".dev{n}");
    }
    if let Some(local) = local {
        out.push('+');
        out.push_str(&local.replace(['-', '_'], "."));
    }
    Some(out)
}

/// Fills `slot` with `value` unless it holds one already; whether it did.
fn set<T>(slot: &mut Option<T>, value: T) -> bool {
    if slot.is_some() {
        return false;
    }
    *slot = Some(value);
    true
}

#[cfg(test)]
mod tests {
    use super::{normal, of_file};

    #[test]
    fn files_name_their_versions() {
        assert_eq!(of_file("six-1.17.0-py2.py3-none-any.whl"), Some("1.17.0"));
        assert_eq!(
            of_file("numpy-2.1.3-cp312-cp312-manylinux_2_17_x86_64.whl.metadata"),
            Some("2.1.3")
        );
        assert_eq!(of_file("my_project-1.0.post1.tar.gz"), Some("1.0.post1"));
        assert_eq!(of_file("zope.interface-7.2.zip"), Some("7.2"));
        assert_eq!(of_file("requests-2.32.3.tar.gz.asc"), Some("2.32.3"));
        assert_eq!(of_file("1.0.0"), None);
        assert_eq!(of_file("noversion.tar.gz"), None);
    }

    #[test]
    fn spellings_of_one_version_share_a_normal_form() {
        for (spelling, form) in [
            ("1.0", "1"),
            ("1.0.0", "1"),
            ("v1.0", "1"),
            ("1.17.0", "1.17"),
            ("0!1.0", "1"),
            ("2!1.0", "2!1"),
            ("1.0a1", "1a1"),
            ("1.0-alpha.1", "1a1"),
            ("1.0.0ALPHA1", "1a1"),
            ("1.0a", "1a0"),
            ("1.0b2", "1b2"),
            ("1.0c1", "1rc1"),
            ("1.0-preview-1", "1rc1"),
            ("1.0rc1", "1rc1"),
            ("1.0.post1", "1.post1"),
            ("1.0-1", "1.post1"),
            ("1.0-r1", "1.post1"),
            ("1.0rev", "1.post0"),
            ("1.0.dev3", "1.dev3"),
            ("1.0-dev", "1.dev0"),
            ("1.0a1.post2.dev3", "1a1.post2.dev3"),
            ("1.0+Ubuntu-1", "1+ubuntu.1"),
            ("2.10.0", "2.10"),
            ("2.1", "2.1"),
            ("10", "10"),
            ("0.0", "0"),
        ] {
            assert_eq!(normal(spelling), form, "{spelling}");
        }
        // A file's version, normalised.
        assert_eq!(normal("six-1.17.0-py2.py3-none-any.whl"), "1.17");
        // Not PEP 440: kept as written, lowercased.
        assert_eq!(normal("Not.A.Version!"), "not.a.version!");
        assert_eq!(normal("1.0-1-1"), "1.0-1-1");
    }
}
