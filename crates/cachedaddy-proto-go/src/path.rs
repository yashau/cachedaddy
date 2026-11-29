//! Request paths of the GOPROXY protocol and of a checksum database proxied below it.
//!
//! A module proxy answers `GET $base/$module/@v/list`, `$module/@latest`, and
//! `$module/@v/$version.info`, `.mod` and `.zip`, where `$module` and `$version` are in the
//! go command's case encoding: each uppercase letter is `!` and its lowercase (`module.EscapePath`
//! and `EscapeVersion` of `golang.org/x/mod`). A checksum database (`sum.golang.org`) is reached
//! through the proxy at `$base/sumdb/$name/supported`, `/latest`, `/lookup/$module@$version` and
//! `/tile/$H/$L/$N[.p/$W]` (the go command's `modfetch/sumdb.go`, `golang.org/x/mod/sumdb`).
//!
//! The go command percent-encodes a path as `url.PathEscape` does, keeping `/`: an escaped `!`
//! arrives as `%21`, a space in a branch name as `%20`. Paths are decoded once here, checked as
//! the go command checks them, and keyed in one form, so `%21` and `!` are one object.

use std::fmt::Write as _;

use cachedaddy_api::{Error, Result};

/// What a path asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// `$module/@v/list`: the module's versions.
    List(Module),
    /// `$module/@latest`: the latest version's info, for a module without tagged versions.
    Latest(Module),
    /// `$module/@v/$version.$ext`.
    File {
        module: Module,
        version: Version,
        ext: Ext,
    },
    /// A path below `sumdb/$name/`, for a configured checksum database `name`.
    SumDb { name: String, path: SumDbPath },
}

/// A file of a module version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ext {
    /// `.info`: `{"Version", "Time", "Origin"}` JSON.
    Info,
    /// `.mod`: the version's `go.mod`.
    Mod,
    /// `.zip`: the version's files.
    Zip,
}

impl Ext {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Mod => "mod",
            Self::Zip => "zip",
        }
    }
}

/// A path of a checksum database's protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SumDbPath {
    /// `supported`: whether the proxy proxies this database (any 200 says it does).
    Supported,
    /// `latest`: the latest signed tree head.
    Latest,
    /// `lookup/$module@$version`: the record of one version and a signed tree head.
    Lookup { module: Module, version: Version },
    /// `tile/...`: a tile of the log, in its one canonical spelling.
    Tile(String),
}

/// A module path: its case-encoded form (as sent upstream and keyed) and the path itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Module {
    pub(crate) escaped: String,
    pub(crate) path: String,
}

/// A version: its case-encoded form and the version itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Version {
    pub(crate) escaped: String,
    pub(crate) version: String,
}

impl Version {
    /// Whether this is a canonical semantic version, as `module.CanonicalVersion(v) == v`: a
    /// release, pre-release or pseudo-version, which names one fixed set of files.
    pub(crate) fn canonical(&self) -> bool {
        is_canonical(&self.version)
    }
}

/// Parses a request path (below the cache's prefix, percent-encoding kept). `sumdbs` are the
/// configured checksum database names. Anything that is not a path of the protocol, or names a
/// module or version the go command could not have asked for, is [`Error::NotFound`]: the go
/// command reads a 404 or 410 as "no such module here" (and goes on probing other module paths,
/// `go get`'s prefix search), anything else as a failure that stops it.
pub(crate) fn parse<'a>(raw: &str, sumdbs: impl IntoIterator<Item = &'a str>) -> Result<Target> {
    let rest = raw.strip_prefix('/').ok_or(Error::NotFound)?;
    if let Some(after) = rest.strip_prefix("sumdb/") {
        return sumdb(after, sumdbs);
    }
    if let Some(module) = rest.strip_suffix("/@latest") {
        return Ok(Target::Latest(module_path(module)?));
    }
    let (module, file) = rest.split_once("/@v/").ok_or(Error::NotFound)?;
    let module = module_path(module)?;
    if file == "list" {
        return Ok(Target::List(module));
    }
    let (version, ext) = file.rsplit_once('.').ok_or(Error::NotFound)?;
    let ext = match ext {
        "info" => Ext::Info,
        "mod" => Ext::Mod,
        "zip" => Ext::Zip,
        _ => return Err(Error::NotFound),
    };
    let version = version_of(&decode(version)?)?;
    Ok(Target::File {
        module,
        version,
        ext,
    })
}

fn sumdb<'a>(after: &str, sumdbs: impl IntoIterator<Item = &'a str>) -> Result<Target> {
    // Names are `host[/path]`: the longest one the path starts with, followed by `/`.
    let name = sumdbs
        .into_iter()
        .filter(|name| {
            after
                .strip_prefix(name)
                .is_some_and(|tail| tail.starts_with('/'))
        })
        .max_by_key(|name| name.len())
        .ok_or(Error::NotFound)?;
    let tail = &after[name.len() + 1..];
    let path = match tail {
        "supported" => SumDbPath::Supported,
        "latest" => SumDbPath::Latest,
        _ => {
            if let Some(lookup) = tail.strip_prefix("lookup/") {
                // The module path holds no `@`; the version follows the first.
                let decoded = decode_path(lookup)?;
                let (module, version) = decoded.split_once('@').ok_or(Error::NotFound)?;
                let module = module_of(module)?;
                let version = version_of(version)?;
                SumDbPath::Lookup { module, version }
            } else if tail.starts_with("tile/") && is_tile(tail) {
                SumDbPath::Tile(tail.to_owned())
            } else {
                return Err(Error::NotFound);
            }
        }
    };
    Ok(Target::SumDb {
        name: name.to_owned(),
        path,
    })
}

/// A module path as it appears in a request: percent-decoded, then case-decoded and checked.
fn module_path(raw: &str) -> Result<Module> {
    module_of(&decode_path(raw)?)
}

fn module_of(escaped: &str) -> Result<Module> {
    let path = unescape(escaped).ok_or(Error::NotFound)?;
    if !module_path_ok(&path) {
        return Err(Error::NotFound);
    }
    Ok(Module {
        escaped: escaped.to_owned(),
        path,
    })
}

fn version_of(escaped: &str) -> Result<Version> {
    let version = unescape(escaped).ok_or(Error::NotFound)?;
    if !version_ok(&version) {
        return Err(Error::NotFound);
    }
    Ok(Version {
        escaped: escaped.to_owned(),
        version,
    })
}

/// Percent-decodes a path of `/`-separated segments, keeping the separators; an encoded `/`
/// (which would make one segment two) is refused, like any byte the protocol never holds.
fn decode_path(raw: &str) -> Result<String> {
    let mut out = String::new();
    for (i, segment) in raw.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(&decode(segment)?);
    }
    Ok(out)
}

/// Percent-decodes one segment. Only printable ASCII other than `/` and `\` may result: module
/// paths and versions are ASCII (`module.EscapePath` refuses anything else), and a `%` without
/// two hex digits is malformed.
fn decode(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        let byte = if bytes[i] == b'%' {
            let hex = raw.get(i + 1..i + 3).ok_or(Error::NotFound)?;
            i += 3;
            u8::from_str_radix(hex, 16).map_err(|_| Error::NotFound)?
        } else {
            i += 1;
            bytes[i - 1]
        };
        if !(b' '..=b'~').contains(&byte) || byte == b'/' || byte == b'\\' {
            return Err(Error::NotFound);
        }
        out.push(char::from(byte));
    }
    Ok(out)
}

/// Undoes the go command's case encoding: `!x` is `X`; a raw uppercase letter, or a `!` not
/// followed by a lowercase letter, is malformed (`module.unescapeString`).
fn unescape(escaped: &str) -> Option<String> {
    let mut out = String::with_capacity(escaped.len());
    let mut bang = false;
    for c in escaped.chars() {
        if bang {
            if !c.is_ascii_lowercase() {
                return None;
            }
            out.push(c.to_ascii_uppercase());
            bang = false;
        } else if c == '!' {
            bang = true;
        } else if c.is_ascii_uppercase() || !c.is_ascii() {
            return None;
        } else {
            out.push(c);
        }
    }
    (!bang).then_some(out)
}

/// Percent-encodes a case-encoded path for an upstream URL as the go command does
/// (`url.PathEscape`, keeping `/`): letters, digits, `-._~` and `$&+=:@` as they are, every
/// other byte (`!` among them) as `%XX`.
pub(crate) fn encode(escaped: &str) -> String {
    let mut out = String::with_capacity(escaped.len());
    for byte in escaped.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~$&+=:@/".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Whether `path` is a module path as `module.CheckPath` has it, in the parts that decide
/// whether it could be one: `/`-separated elements of letters, digits and `-._~`, none empty,
/// all dots, or starting or ending with a dot; the first a lowercase domain name with a dot,
/// not starting with `-`. (A path that passes this and still fails the go command's rules is
/// asked upstream, which answers 404.)
fn module_path_ok(path: &str) -> bool {
    let first = path.split('/').next().unwrap_or_default();
    path.split('/').all(|element| {
        !element.is_empty()
            && !element.bytes().all(|b| b == b'.')
            && !element.starts_with('.')
            && !element.ends_with('.')
            && element
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    }) && first.contains('.')
        && !first.starts_with('-')
        && first
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

/// Whether `version` is a version element as `module.UnescapeVersion` has it: one file name
/// (letters, digits, space and `#$%&()+,-.=@[]^_{}~`), not empty, not all dots, not ending in
/// a dot. A query such as a branch name is one too; `!` is not.
fn version_ok(version: &str) -> bool {
    !version.is_empty()
        && !version.bytes().all(|b| b == b'.')
        && !version.ends_with('.')
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" #$%&()+,-.=@[]^_{}~".contains(&b))
}

/// Whether `v` is canonical, as `module.CanonicalVersion(v) == v` in `golang.org/x/mod`: `v`,
/// then `MAJOR.MINOR.PATCH` (no part left out, no leading zero), an optional pre-release (`-`
/// and dot-separated identifiers of letters, digits and `-`, numeric ones without a leading
/// zero), and no build metadata but `+incompatible`.
pub(crate) fn is_canonical(v: &str) -> bool {
    let Some(rest) = v.strip_prefix('v') else {
        return false;
    };
    let (rest, build) = match rest.split_once('+') {
        Some((rest, build)) => (rest, Some(build)),
        None => (rest, None),
    };
    if build.is_some_and(|build| build != "incompatible") {
        return false;
    }
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (rest, None),
    };
    let numbers: Vec<&str> = core.split('.').collect();
    numbers.len() == 3
        && numbers.iter().all(|n| numeric(n))
        && pre.is_none_or(|pre| {
            pre.split('.').all(|id| {
                !id.is_empty()
                    && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    && (!id.bytes().all(|b| b.is_ascii_digit()) || numeric(id))
            })
        })
}

/// A number without a leading zero.
fn numeric(n: &str) -> bool {
    !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && (n == "0" || !n.starts_with('0'))
}

/// Whether `path` is a tile path in its one spelling, as `tlog.ParseTilePath` accepts and
/// `Tile.Path` writes it: `tile/$H/$L/$N[.p/$W]`, `H` from 1 to 30, `L` a level up to 63 or
/// `data`, `N` in groups of three digits each but the last prefixed `x`, `W` from 1 to `2^H - 1`.
fn is_tile(path: &str) -> bool {
    let mut parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 4 || parts[0] != "tile" {
        return false;
    }
    let Some(height) = small(parts[1]).filter(|h| (1..=30).contains(h)) else {
        return false;
    };
    if parts[2] != "data" && small(parts[2]).is_none_or(|level| level > 63) {
        return false;
    }
    let last = parts.len() - 1;
    if let Some(index) = parts[last - 1].strip_suffix(".p") {
        let full = 1u64 << height;
        if small(parts[last]).is_none_or(|width| width == 0 || width >= full) {
            return false;
        }
        parts[last - 1] = index;
        parts.pop();
    }
    let groups = &parts[3..];
    groups.iter().enumerate().all(|(i, group)| {
        let digits = if i + 1 == groups.len() {
            Some(*group)
        } else {
            group.strip_prefix('x')
        };
        digits.is_some_and(|d| d.len() == 3 && d.bytes().all(|b| b.is_ascii_digit()))
    }) && (groups.len() == 1 || groups[0] != "x000")
}

/// A decimal number without a leading zero (or `0`), small enough for a tile coordinate.
fn small(n: &str) -> Option<u64> {
    if numeric(n) && n.len() <= 9 {
        n.parse().ok()
    } else {
        None
    }
}
