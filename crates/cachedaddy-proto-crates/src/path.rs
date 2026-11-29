//! The paths a `crates` cache serves.

use cachedaddy_api::{Digest, Error, Result};

/// The longest crate name taken. crates.io allows 64; cargo itself sets no limit, so another
/// registry may allow more, but a name this long is no crate's.
const MAX_NAME: usize = 256;

/// The longest version taken (`SemVer` sets no limit; build metadata can be long).
const MAX_VERSION: usize = 128;

/// What a request below the cache's prefix names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target<'a> {
    /// The index's `config.json`.
    Config,
    /// An index file: its path below the index (`se/rd/serde`) and the crate's name, lowercase
    /// as cargo asks for it.
    Index(&'a str, &'a str),
    /// A crate file, with the SHA-256 the request names, if it names one.
    Crate {
        /// The name, as the index writes it (case kept: static.crates.io's paths are
        /// case-sensitive).
        name: &'a str,
        /// The version, `+` decoded.
        version: String,
        /// The `cksum` of the index entry, from the cache's own `dl` template.
        checksum: Option<Digest>,
    },
    /// Below `/api/`: the registry's web API.
    Api(&'a str),
}

/// What `path` names.
///
/// # Errors
///
/// [`Error::NotFound`] for a path of no shape the cache serves.
pub fn target(path: &str) -> Result<Target<'_>> {
    if let Some(below) = path.strip_prefix("/crates/") {
        return crate_file(below);
    }
    if path.starts_with("/api/") {
        return Ok(Target::Api(path));
    }
    // The index lives under `/index/` (R7) and, so that `sparse+https://<cache>/` works too, at
    // the root: an index file's first directory is `1`, `2`, `3` or two characters, so it never
    // meets `crates`, `api` or `index`.
    let below = path.strip_prefix("/index").unwrap_or(path);
    let below = below.strip_prefix('/').ok_or(Error::NotFound)?;
    if below == "config.json" {
        return Ok(Target::Config);
    }
    let name = below.rsplit('/').next().unwrap_or_default();
    if valid_name(name) && prefix(name) + "/" + name == below {
        return Ok(Target::Index(below, name));
    }
    Err(Error::NotFound)
}

/// `<name>/<version>/download` or `<name>/<version>/<sha256>/download`.
fn crate_file(below: &str) -> Result<Target<'_>> {
    let segments: Vec<&str> = below.split('/').collect();
    let (name, version, checksum) = match segments[..] {
        [name, version, "download"] => (name, version, None),
        [name, version, sha, "download"] => {
            let valid = sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit());
            if !valid {
                return Err(Error::NotFound);
            }
            (name, version, Some(sha.parse::<Digest>()?))
        }
        _ => return Err(Error::NotFound),
    };
    // Cargo writes the version as is (`0.14.2+1.5.1`); a client that encodes the `+` gets the
    // same entry.
    let version = version.replace("%2B", "+").replace("%2b", "+");
    if !valid_name(name) || !valid_version(&version) {
        return Err(Error::NotFound);
    }
    Ok(Target::Crate {
        name,
        version,
        checksum,
    })
}

/// A name cargo can depend on, in ASCII: letters, digits, `-` and `_`.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A `SemVer` version's characters: digits, letters, `.`, `-` and `+`.
fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= MAX_VERSION
        && version.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// The directories of a name's index file, as cargo-util's `make_dep_path` computes them: `1`,
/// `2`, `3/<first>` or `<first two>/<next two>`, case as given. Takes an ASCII name.
#[must_use]
pub fn prefix(name: &str) -> String {
    match name.len() {
        1 => "1".to_owned(),
        2 => "2".to_owned(),
        3 => format!("3/{}", &name[..1]),
        _ => format!("{}/{}", &name[..2], &name[2..4]),
    }
}
