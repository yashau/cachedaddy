//! The paths of a Conan remote's REST API, as the Conan 2 client builds them (its `RestRoutes`
//! and `ClientV2Router`): `/v1/ping`, then everything else below `/v2/`, a recipe named by its
//! reference's four parts (`/v2/conans/<name>/<version>/<user>/<channel>`, `_` for no user or
//! channel).

use cachedaddy_api::{Error, Result};

/// A recipe reference's four parts, as the path spells them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reference<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub user: &'a str,
    pub channel: &'a str,
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target<'a> {
    /// `/v1/ping`: the server's capabilities, in its answer's fields.
    Ping,
    /// `/v2/users/authenticate`: a token for the client's user name and password.
    Authenticate,
    /// `/v2/users/check_credentials`: whether the client's token is good.
    CheckCredentials,
    /// `/v2/conans/search`: the references matching a pattern (`q`).
    Search,
    /// `<recipe>/latest`: the recipe's latest revision.
    RecipeLatest(Reference<'a>),
    /// `<recipe>/revisions`: every revision of the recipe.
    RecipeRevisions(Reference<'a>),
    /// `<recipe>[/revisions/<rrev>]/search`: the binaries of the recipe (or of one revision),
    /// with their settings and options.
    Packages(Reference<'a>, Option<&'a str>),
    /// `<recipe>/revisions/<rrev>/files[/<file>]`: a recipe revision's file list, or one file.
    RecipeFiles(Reference<'a>, &'a str, Option<&'a str>),
    /// `<recipe>/revisions/<rrev>/packages/<id>/latest`.
    PackageLatest(Reference<'a>, &'a str, &'a str),
    /// `<recipe>/revisions/<rrev>/packages/<id>/revisions`.
    PackageRevisions(Reference<'a>, &'a str, &'a str),
    /// `<recipe>/revisions/<rrev>/packages/<id>/revisions/<prev>/files[/<file>]`.
    PackageFiles(Reference<'a>, &'a str, &'a str, &'a str, Option<&'a str>),
}

impl Target<'_> {
    /// The recipe the request is about, if any.
    pub fn reference(&self) -> Option<&Reference<'_>> {
        match self {
            Self::Ping | Self::Authenticate | Self::CheckCredentials | Self::Search => None,
            Self::RecipeLatest(reference)
            | Self::RecipeRevisions(reference)
            | Self::Packages(reference, _)
            | Self::RecipeFiles(reference, ..)
            | Self::PackageLatest(reference, ..)
            | Self::PackageRevisions(reference, ..)
            | Self::PackageFiles(reference, ..) => Some(reference),
        }
    }

    /// For one file of a revision: the revision it belongs to (the recipe's or the package's)
    /// and its name.
    pub fn file(&self) -> Option<(&str, &str)> {
        match *self {
            Self::RecipeFiles(_, revision, Some(file))
            | Self::PackageFiles(_, _, _, revision, Some(file)) => Some((revision, file)),
            _ => None,
        }
    }
}

/// One segment of a reference, a revision or a package id: letters, digits and `_ . + -` (the
/// characters Conan allows in names, versions, users and channels), never `.` or `..` alone.
fn segment(text: &str) -> Result<&str> {
    let good = !text.is_empty()
        && text.len() <= 128
        && text != "."
        && text != ".."
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'));
    if good { Ok(text) } else { Err(Error::NotFound) }
}

/// A file's name below a revision's `files/`: one or more segments (`metadata/sign/...` has
/// several), each of the characters a path segment may carry unescaped or `%`-escaped, never
/// `.` or `..`.
fn file(text: &str) -> Result<&str> {
    let good = !text.is_empty()
        && text.len() <= 1024
        && text.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(
                            b,
                            b'_' | b'.' | b'+' | b'-' | b'~' | b'%' | b'@' | b'=' | b','
                        )
                })
        });
    if good { Ok(text) } else { Err(Error::NotFound) }
}

/// The target of `path` (below the cache's prefix); [`Error::NotFound`] for any other path.
pub(crate) fn target(path: &str) -> Result<Target<'_>> {
    match path {
        "/v1/ping" => return Ok(Target::Ping),
        "/v2/users/authenticate" => return Ok(Target::Authenticate),
        "/v2/users/check_credentials" => return Ok(Target::CheckCredentials),
        "/v2/conans/search" => return Ok(Target::Search),
        _ => {}
    }
    let rest = path.strip_prefix("/v2/conans/").ok_or(Error::NotFound)?;
    let mut parts = rest.splitn(5, '/');
    let mut next = || parts.next().ok_or(Error::NotFound).and_then(segment);
    let reference = Reference {
        name: next()?,
        version: next()?,
        user: next()?,
        channel: next()?,
    };
    let rest = parts.next().ok_or(Error::NotFound)?;
    match rest {
        "latest" => return Ok(Target::RecipeLatest(reference)),
        "revisions" => return Ok(Target::RecipeRevisions(reference)),
        "search" => return Ok(Target::Packages(reference, None)),
        _ => {}
    }
    let rest = rest.strip_prefix("revisions/").ok_or(Error::NotFound)?;
    let (rrev, rest) = rest.split_once('/').ok_or(Error::NotFound)?;
    let rrev = segment(rrev)?;
    if rest == "search" {
        return Ok(Target::Packages(reference, Some(rrev)));
    }
    if rest == "files" {
        return Ok(Target::RecipeFiles(reference, rrev, None));
    }
    if let Some(name) = rest.strip_prefix("files/") {
        return Ok(Target::RecipeFiles(reference, rrev, Some(file(name)?)));
    }
    let rest = rest.strip_prefix("packages/").ok_or(Error::NotFound)?;
    let (id, rest) = rest.split_once('/').ok_or(Error::NotFound)?;
    let id = segment(id)?;
    match rest {
        "latest" => return Ok(Target::PackageLatest(reference, rrev, id)),
        "revisions" => return Ok(Target::PackageRevisions(reference, rrev, id)),
        _ => {}
    }
    let rest = rest.strip_prefix("revisions/").ok_or(Error::NotFound)?;
    let (prev, rest) = rest.split_once('/').ok_or(Error::NotFound)?;
    let prev = segment(prev)?;
    if rest == "files" {
        return Ok(Target::PackageFiles(reference, rrev, id, prev, None));
    }
    let name = rest.strip_prefix("files/").ok_or(Error::NotFound)?;
    Ok(Target::PackageFiles(
        reference,
        rrev,
        id,
        prev,
        Some(file(name)?),
    ))
}
