//! The paths a gem server answers (the `RubyGems` guides: *Compact Index API*, *RubyGems.org
//! API*), and how a gem's file name splits into its name and its version.

use cachedaddy_api::{Error, Result};

/// What a request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target<'a> {
    /// `/versions`: every gem's versions and the MD5 of its info file; appended to.
    Versions,
    /// `/names`: every gem's name.
    Names,
    /// `/info/<gem>`: one gem's versions, dependencies and checksums.
    Info(&'a str),
    /// `/gems/<file>.gem`: a gem, by its file name without `.gem`.
    Gem(&'a str),
    /// `/quick/Marshal.4.8/<file>.gemspec.rz`: a gem's specification, deflated Marshal, by the
    /// gem's file name without `.gem`.
    Gemspec(&'a str),
    /// `/specs.4.8.gz`, `/latest_specs.4.8.gz`, `/prerelease_specs.4.8.gz`: the gzipped Marshal
    /// indexes clients without the compact index read (`gem sources --add` checks one).
    Specs(&'a str),
}

/// The Marshal indexes, by their path.
pub(crate) const SPECS: [&str; 3] = [
    "/specs.4.8.gz",
    "/latest_specs.4.8.gz",
    "/prerelease_specs.4.8.gz",
];

/// Whether `name` is a gem name, or a gem's file name without `.gem`: `RubyGems`' own pattern for
/// names (`Gem::Specification`'s `VALID_NAME_PATTERN`, `[a-zA-Z0-9.\-_]+`), which file names
/// keep, since a version and a platform use the same characters. Never `.` or `..`, so it is
/// always one path segment.
fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// The target of a path below the cache's prefix.
///
/// # Errors
///
/// [`Error::NotFound`] for anything a gem server does not serve here.
pub(crate) fn target(path: &str) -> Result<Target<'_>> {
    let named = |name: &'_ str| valid(name).then_some(()).ok_or(Error::NotFound);
    Ok(match path {
        "/versions" => Target::Versions,
        "/names" => Target::Names,
        specs if SPECS.contains(&specs) => Target::Specs(specs),
        _ => {
            if let Some(name) = path.strip_prefix("/info/") {
                named(name)?;
                Target::Info(name)
            } else if let Some(file) = path
                .strip_prefix("/gems/")
                .and_then(|file| file.strip_suffix(".gem"))
            {
                named(file)?;
                Target::Gem(file)
            } else if let Some(file) = path
                .strip_prefix("/quick/Marshal.4.8/")
                .and_then(|file| file.strip_suffix(".gemspec.rz"))
            {
                named(file)?;
                Target::Gemspec(file)
            } else {
                return Err(Error::NotFound);
            }
        }
    })
}

/// A gem file's name split into the gem and the version as its info file names it,
/// `VERSION[-SUFFIX]` (the compact index guide's *info File Format*).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Split<'a> {
    /// The gem.
    pub name: &'a str,
    /// The version, with its platform or content address after the first `-` when it has one.
    pub version: &'a str,
}

/// The first segment of the platforms gems are published for (`x86_64-linux-gnu`,
/// `arm64-darwin`, `x64-mingw-ucrt`, `java`, `universal-java-11`...): a CPU, or an OS or runtime
/// standing alone. A suffix starting with one of these is surely a platform.
const PLATFORM_HEADS: [&str; 46] = [
    "aarch64",
    "alpha",
    "amd64",
    "arm",
    "arm64",
    "armv5",
    "armv6",
    "armv7",
    "armv7l",
    "armv8",
    "cygwin",
    "dalvik",
    "darwin",
    "dotnet",
    "hppa",
    "i386",
    "i486",
    "i586",
    "i686",
    "ia64",
    "java",
    "jruby",
    "linux",
    "loongarch64",
    "mingw32",
    "mips",
    "mips64",
    "mipsel",
    "mswin32",
    "mswin64",
    "powerpc",
    "powerpc64",
    "powerpc64le",
    "ppc",
    "ppc64",
    "ppc64le",
    "riscv64",
    "s390",
    "s390x",
    "sparc",
    "sparc64",
    "universal",
    "wasm32",
    "x64",
    "x86",
    "x86_64",
];

/// Whether `version` is a release's version as the compact index writes it: digits, then
/// dot-separated alphanumeric segments (`1.0`, `7.1.3.2`, `2.0.0.rc1`, `1.0.0.pre`). The index
/// splits `VERSION[-SUFFIX]` at its first `-`, so a version has none.
fn version(version: &str) -> bool {
    let mut segments = version.split('.');
    segments
        .next()
        .is_some_and(|first| !first.is_empty() && first.bytes().all(|b| b.is_ascii_digit()))
        && segments.all(|segment| {
            !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

/// A content address: the first 8 to 64 lowercase hex digits of the gem's SHA-256, which a
/// content-addressable gem has in place of a platform (the guides' glossary).
fn content_address(suffix: &str) -> bool {
    (8..=64).contains(&suffix.len())
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// How likely a suffix is: 0 none, or surely a content address or a platform; 1 a platform of
/// a shape no gem is known to use; `None` no suffix at all.
fn rank(suffix: Option<&str>) -> Option<u8> {
    let Some(suffix) = suffix else {
        return Some(0);
    };
    let head = suffix.split('-').next().unwrap_or_default();
    if content_address(suffix) || PLATFORM_HEADS.contains(&head) {
        Some(0)
    } else if suffix.starts_with(|c: char| c.is_ascii_alphabetic()) {
        Some(1)
    } else {
        None
    }
}

/// The ways a gem's file name (`<name>-<version>[-<suffix>].gem`, without `.gem`) splits, the
/// likeliest first. A name may hold `-` and digits, so `a-1-2.0` could be gem `a` at `1` for
/// platform `2.0`, or gem `a-1` at `2.0`: each `-` before a digit is a candidate whose rest is a
/// version followed by nothing, a content address or a platform. Those with a suffix surely a
/// platform or none at all come first, then the shortest name: `bootstrap-4-rails-4.0.0` is gem
/// `bootstrap-4-rails` (`rails-4.0.0` is no platform), `foo-1.0-arm64-darwin-23` is gem `foo`.
pub(crate) fn splits(file: &str) -> Vec<Split<'_>> {
    let mut found: Vec<(u8, Split<'_>)> = file
        .match_indices('-')
        .filter(|(at, _)| *at > 0)
        .filter_map(|(at, _)| {
            let (name, rest) = (&file[..at], &file[at + 1..]);
            if !rest.starts_with(|c: char| c.is_ascii_digit()) {
                return None;
            }
            let (number, suffix) = match rest.split_once('-') {
                Some((number, suffix)) => (number, Some(suffix)),
                None => (rest, None),
            };
            if !version(number) || suffix.is_some_and(str::is_empty) {
                return None;
            }
            Some((
                rank(suffix)?,
                Split {
                    name,
                    version: rest,
                },
            ))
        })
        .collect();
    found.sort_by_key(|(rank, split)| (*rank, split.name.len()));
    found.into_iter().map(|(_, split)| split).collect()
}
