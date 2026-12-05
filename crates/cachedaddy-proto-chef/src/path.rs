//! What a request path names: the universe, a cookbook's document, one version's document or
//! one version's archive (the Supermarket API, `/api/v1`).

use cachedaddy_api::Error;

/// The Supermarket's API below its URL.
pub(crate) const API: &str = "/api/v1";

/// What a path names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target<'a> {
    /// `/universe`: every version of every cookbook, with its dependencies and where it is.
    Universe,
    /// `/api/v1/cookbooks/<name>`: a cookbook, with a link to each of its versions.
    Cookbook(&'a str),
    /// `/api/v1/cookbooks/<name>/versions/<version>`: one version's document, which links its
    /// archive.
    Version(Version<'a>),
    /// `/api/v1/cookbooks/<name>/versions/<version>/download`: one version's archive, which the
    /// Supermarket redirects to its storage.
    Download(Version<'a>),
}

/// One version of a cookbook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Version<'a> {
    /// The cookbook's name.
    pub name: &'a str,
    /// The version with dots (`7.5.22`), or `latest`. Berkshelf writes a version with
    /// underscores (`7_5_22`); both spellings name the same version.
    pub version: String,
}

impl Version<'_> {
    /// Whether this is the cookbook's newest version, whichever that is now.
    pub(crate) fn latest(&self) -> bool {
        self.version == "latest"
    }

    /// The version's document, below the cache or the Supermarket.
    pub(crate) fn document(&self) -> String {
        format!("{API}/cookbooks/{}/versions/{}", self.name, self.version)
    }
}

/// What `path` names; anything else is not found.
pub(crate) fn target(path: &str) -> Result<Target<'_>, Error> {
    if path == "/universe" {
        return Ok(Target::Universe);
    }
    let rest = path
        .strip_prefix(API)
        .and_then(|rest| rest.strip_prefix("/cookbooks/"))
        .ok_or(Error::NotFound)?;
    let mut parts = rest.split('/');
    let name = parts
        .next()
        .filter(|name| cookbook(name))
        .ok_or(Error::NotFound)?;
    let target = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (None, ..) => Target::Cookbook(name),
        (Some("versions"), Some(version), download, None) => {
            let version = Version {
                name,
                version: spelled(version).ok_or(Error::NotFound)?,
            };
            match download {
                None => Target::Version(version),
                Some("download") => Target::Download(version),
                Some(_) => return Err(Error::NotFound),
            }
        }
        _ => return Err(Error::NotFound),
    };
    Ok(target)
}

/// Whether `name` can be a cookbook's name: letters, digits, `_`, `-` and `.`, not starting
/// with `.` (so never `.` or `..`).
fn cookbook(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

/// A version as the cache keys it: groups of digits joined by `.` (Berkshelf joins them by
/// `_`), or `latest`.
fn spelled(version: &str) -> Option<String> {
    if version == "latest" {
        return Some(version.to_owned());
    }
    let groups = version.split(['.', '_']);
    let mut spelled = String::with_capacity(version.len());
    for (index, group) in groups.enumerate() {
        if group.is_empty() || group.len() > 10 || !group.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if index > 0 {
            spelled.push('.');
        }
        spelled.push_str(group);
    }
    Some(spelled)
}
