//! Where a request lands in a Galaxy server's API: the paths `ansible-galaxy collection install`
//! reads, and nothing else.
//!
//! Below a server's root (the directory a client's `--server` names):
//!
//! ```text
//! <api>/                                          the API root: {"available_versions": {...}}
//! <api>/v3/collections/                           every collection (a page of them)
//! <api>/v3/collections/<ns>/<name>/               one collection
//! <api>/v3/collections/<ns>/<name>/versions/      its versions (a page of them)
//! <api>/v3/collections/<ns>/<name>/versions/<v>/  one version: its artefact's file and sha256
//! ```
//!
//! `<api>` is `api` on galaxy.ansible.com, `api/galaxy` on a private Galaxy NG, and either
//! scoped to one distribution (`api/content/<distribution>`, `api/galaxy/content/<distribution>`).
//! Galaxy NG answers the `v3/collections/...` paths with a redirect to the same document of a
//! distribution (the scoped one, else its default, `published`),
//! `v3/plugin/ansible/content/<distribution>/collections/index/...`, whose paging links name
//! that longer form; both spellings are one entry. The artefacts are
//! `<api>/v3/plugin/ansible/content/<distribution>/collections/artifacts/<ns>-<name>-<v>.tar.gz`.
//! Every API path ends in `/`; Galaxy answers one without it with a redirect to it, and
//! ansible-galaxy asks for the API root so (`<server>/api`), so the cache takes either spelling
//! of a document as the one with `/`. An artefact's path has none.

/// What a request is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The API root, naming the API versions the server offers.
    Root,
    /// A page of collections or of one collection's versions; the query (`limit`, `offset`)
    /// picks the page.
    Listing,
    /// One collection.
    Collection,
    /// One version of a collection: its artefact's name and sha256, its dependencies.
    Version,
    /// A collection's artefact, the `.tar.gz` a client installs.
    Artifact,
}

/// A request's place in the layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Located {
    pub(crate) kind: Kind,
    /// The segments its entry is keyed by: the request's own, with the short form of a
    /// collection's path spelt as its default distribution's.
    pub(crate) key: Vec<String>,
    /// The collection it is about, `<namespace>.<name>`.
    pub(crate) collection: Option<String>,
    /// For an artefact: its file name and the segments of the version document naming its
    /// sha256 (a directory).
    pub(crate) artifact: Option<(String, Vec<String>)>,
}

/// The distribution Galaxy NG answers the short `v3/collections/...` paths of an unscoped API
/// root from.
const DEFAULT_DISTRIBUTION: &str = "published";

/// How many segments an API root ending in `api` may have below the server.
const ROOT_DEPTH: usize = 4;

/// Where `rest` (the segments below a server's root; `directory` if the path ended in `/`) is.
pub(crate) fn locate(rest: &[String], directory: bool) -> Option<Located> {
    let Some(v3) = rest.iter().position(|s| s == "v3") else {
        return root(rest).then(|| Located {
            kind: Kind::Root,
            key: rest.to_vec(),
            collection: None,
            artifact: None,
        });
    };
    // The API root above `v3`; none when the upstream's own path ends in it.
    let prefix = &rest[..v3];
    if !(prefix.is_empty() || root(prefix)) {
        return None;
    }
    // A root scoped to a distribution answers the short paths from that one.
    let default = match prefix {
        [.., content, scoped] if content == "content" => scoped.as_str(),
        _ => DEFAULT_DISTRIBUTION,
    };
    let tail: Vec<&str> = rest[v3 + 1..].iter().map(String::as_str).collect();
    let (served_from, index) = match tail.as_slice() {
        [
            "plugin",
            "ansible",
            "content",
            from,
            "collections",
            "index",
            index @ ..,
        ] if distribution(from) => (*from, index),
        [
            "plugin",
            "ansible",
            "content",
            from,
            "collections",
            "artifacts",
            file,
        ] if distribution(from) && !directory => {
            return artifact(rest, prefix, from, file);
        }
        ["collections", index @ ..] => (default, index),
        _ => return None,
    };
    let (kind, collection) = match index {
        [] => (Kind::Listing, None),
        [namespace, collection] => (Kind::Collection, Some((namespace, collection))),
        [namespace, collection, "versions"] => (Kind::Listing, Some((namespace, collection))),
        [namespace, collection, "versions", v] if version(v) => {
            (Kind::Version, Some((namespace, collection)))
        }
        _ => return None,
    };
    if let Some((namespace, collection)) = collection
        && !(name(namespace) && name(collection))
    {
        return None;
    }
    let mut key = canonical(prefix, served_from);
    key.extend(index.iter().map(|&s| s.to_owned()));
    Some(Located {
        kind,
        key,
        collection: collection.map(|(namespace, collection)| format!("{namespace}.{collection}")),
        artifact: None,
    })
}

/// `<prefix>/v3/plugin/ansible/content/<distribution>/collections/index`.
fn canonical(prefix: &[String], from: &str) -> Vec<String> {
    let mut key = prefix.to_vec();
    key.extend(
        [
            "v3",
            "plugin",
            "ansible",
            "content",
            from,
            "collections",
            "index",
        ]
        .map(str::to_owned),
    );
    key
}

fn artifact(rest: &[String], prefix: &[String], from: &str, file: &str) -> Option<Located> {
    let (namespace, collection, v) = artifact_name(file)?;
    let mut detail = canonical(prefix, from);
    detail.extend([namespace, collection, "versions", v].map(str::to_owned));
    Some(Located {
        kind: Kind::Artifact,
        key: rest.to_vec(),
        collection: Some(format!("{namespace}.{collection}")),
        artifact: Some((file.to_owned(), detail)),
    })
}

/// The namespace, name and version of an artefact's file, `<ns>-<name>-<version>.tar.gz`:
/// namespaces and names hold no `-`, so the first two split them off.
pub(crate) fn artifact_name(file: &str) -> Option<(&str, &str, &str)> {
    let stem = file.strip_suffix(".tar.gz")?;
    let (namespace, rest) = stem.split_once('-')?;
    let (collection, v) = rest.split_once('-')?;
    (name(namespace) && name(collection) && version(v)).then_some((namespace, collection, v))
}

/// Whether `rest` is an API root: `api/`, a private server's `api/<name>/`
/// (`api/galaxy/`), either one scoped to a distribution (`api/content/<distribution>/`,
/// `api/galaxy/content/<distribution>/`), or a server's below its own path (`<...>/api/`).
fn root(rest: &[String]) -> bool {
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    if rest.iter().any(|s| is_api_version(s)) {
        return false;
    }
    match rest.as_slice() {
        ["api"] => true,
        ["api", "content", d] | ["api", _, "content", d] => distribution(d),
        ["api", _] => true,
        [above @ .., "api"] => above.len() < ROOT_DEPTH,
        _ => false,
    }
}

/// `v1`, `v2`, `v3`...: an API version's segment.
fn is_api_version(segment: &str) -> bool {
    segment
        .strip_prefix('v')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// A namespace or a collection's name: Galaxy's are lowercase letters, digits and `_`, never
/// `-` (which [`artifact_name`] splits by). Letters of either case are taken.
fn name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A distribution's name (its base path): `published`, or a private server's `rh-certified`.
fn distribution(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && text != "."
        && text != ".."
}

/// A collection's version: semantic versioning's characters, starting with a digit.
fn version(text: &str) -> bool {
    text.len() <= 128
        && text.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}
