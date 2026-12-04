//! The Hub's paths, read: a file of a repository at a revision (`/<repo>/resolve/<rev>/<file>`)
//! and the read-only API documents the clients' downloads use (`/api/<kind>s/<repo>/...`).
//! Percent-encoding is kept as the client sent it: the same text goes upstream.

/// What kind of repository: models have no prefix in a file's path, the others do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Model,
    Dataset,
    Space,
    Kernel,
}

impl Kind {
    /// The prefix of a file's path for the kind (`hf_hub_url`'s `REPO_TYPES_URL_PREFIXES`).
    pub(crate) const fn prefix(self) -> &'static str {
        match self {
            Self::Model => "",
            Self::Dataset => "datasets/",
            Self::Space => "spaces/",
            Self::Kernel => "kernels/",
        }
    }

    /// The segment of the API's paths for the kind.
    pub(crate) const fn api(self) -> &'static str {
        match self {
            Self::Model => "models",
            Self::Dataset => "datasets",
            Self::Space => "spaces",
            Self::Kernel => "kernels",
        }
    }

    fn from_prefix(segment: &str) -> Option<Self> {
        match segment {
            "datasets" => Some(Self::Dataset),
            "spaces" => Some(Self::Space),
            "kernels" => Some(Self::Kernel),
            _ => None,
        }
    }

    fn from_api(segment: &str) -> Option<Self> {
        match segment {
            "models" => Some(Self::Model),
            other => Self::from_prefix(other),
        }
    }
}

/// A repository: its kind and its id (`<namespace>/<name>`, or a single name for the oldest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repo {
    pub(crate) kind: Kind,
    pub(crate) id: String,
}

impl Repo {
    /// Its name as a stats group and in a file's path: the id after its kind's prefix.
    pub(crate) fn group(&self) -> String {
        format!("{}{}", self.kind.prefix(), self.id)
    }
}

/// A file of a repository at a revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct File {
    pub(crate) repo: Repo,
    /// The revision as sent: a commit, or a branch or tag percent-encoded whole
    /// (`refs%2Fpr%2F1`).
    pub(crate) revision: String,
    /// The file's path in the repository, percent-encoding kept.
    pub(crate) path: String,
}

impl File {
    /// Its path below the cache, at `revision`.
    pub(crate) fn path_at(&self, revision: &str) -> String {
        format!("/{}/resolve/{revision}/{}", self.repo.group(), self.path)
    }

    /// The path of the API document naming the commit its revision is at.
    pub(crate) fn revision_document(&self) -> String {
        format!(
            "/api/{}/{}/revision/{}",
            self.repo.kind.api(),
            self.repo.id,
            self.revision
        )
    }
}

/// Which API document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Document {
    /// `/api/<kind>s/<repo>`: the repository at its default branch.
    Info,
    /// `/api/<kind>s/<repo>/revision/<rev>`: the repository at a revision, with its commit.
    Revision,
    /// `/api/<kind>s/<repo>/tree/<rev>[/<path>]`: a page of a file listing.
    Tree,
    /// `/api/<kind>s/<repo>/refs`: the branches and tags.
    Refs,
}

/// A request path the cache serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Path {
    File(File),
    Api { repo: Repo, document: Document },
}

/// Whether `revision` is a commit as the clients write one: 40 lowercase hex digits.
pub(crate) fn is_commit(revision: &str) -> bool {
    revision.len() == 40
        && revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether a segment of a repository id may be one: letters, digits, `-`, `_` and `.`, at most
/// 96 characters, not `.` or `..`.
fn name_ok(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 96
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// Whether a segment of a revision or a file's path may travel as it is: visible ASCII but `#`,
/// `?` and `\`, and no `.` or `..` however it is encoded.
fn segment_ok(segment: &str) -> bool {
    let dots = segment
        .to_ascii_lowercase()
        .replace("%2e", ".")
        .bytes()
        .all(|b| b == b'.');
    !segment.is_empty()
        && !dots
        && segment
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"#?\\".contains(&b))
}

/// Whether the text of a query may travel as it is: visible ASCII but `#`.
pub(crate) fn query_ok(query: &str) -> bool {
    query.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
}

/// Splits `segments` into a repository id and what follows its `marker` segment: an id of two
/// segments when `marker` is third, else of one when it is second (the oldest ids).
fn split_repo<'a>(segments: &'a [&'a str], marker: &str) -> Option<(String, &'a [&'a str])> {
    let at = if segments.get(2) == Some(&marker) && segments.len() > 2 {
        2
    } else if segments.get(1) == Some(&marker) {
        1
    } else {
        return None;
    };
    let id = &segments[..at];
    id.iter()
        .all(|segment| name_ok(segment))
        .then(|| (id.join("/"), &segments[at + 1..]))
}

/// Reads a request path below the cache (`/` and segments); `None` for one it does not serve.
pub(crate) fn parse(path: &str) -> Option<Path> {
    let segments: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
    if segments.first() == Some(&"api") {
        return api(&segments[1..]);
    }
    let (kind, rest) = match segments.first().and_then(|first| Kind::from_prefix(first)) {
        Some(kind) => (kind, &segments[1..]),
        None => (Kind::Model, &segments[..]),
    };
    let (id, rest) = split_repo(rest, "resolve")?;
    let [revision, file @ ..] = rest else {
        return None;
    };
    if file.is_empty() || !segment_ok(revision) || !file.iter().all(|s| segment_ok(s)) {
        return None;
    }
    Some(Path::File(File {
        repo: Repo { kind, id },
        revision: (*revision).to_owned(),
        path: file.join("/"),
    }))
}

/// Reads an API path after its `/api`.
fn api(segments: &[&str]) -> Option<Path> {
    let kind = Kind::from_api(segments.first()?)?;
    let segments = &segments[1..];
    let at = |id: String, document| {
        Some(Path::Api {
            repo: Repo { kind, id },
            document,
        })
    };
    for (marker, document) in [("revision", Document::Revision), ("tree", Document::Tree)] {
        if let Some((id, rest)) = split_repo(segments, marker) {
            let fits = match document {
                Document::Revision => rest.len() == 1,
                _ => !rest.is_empty(),
            };
            return (fits && rest.iter().all(|s| segment_ok(s)))
                .then_some(())
                .and_then(|()| at(id, document));
        }
    }
    match segments {
        [namespace, name, "refs"] if name_ok(namespace) && name_ok(name) => {
            at(format!("{namespace}/{name}"), Document::Refs)
        }
        [namespace, name] if name_ok(namespace) && name_ok(name) => {
            at(format!("{namespace}/{name}"), Document::Info)
        }
        [name, "refs"] if name_ok(name) => at((*name).to_owned(), Document::Refs),
        [name] if name_ok(name) => at((*name).to_owned(), Document::Info),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{Document, File, Kind, Path, Repo, is_commit, parse};

    fn file(kind: Kind, id: &str, revision: &str, path: &str) -> Path {
        Path::File(File {
            repo: Repo {
                kind,
                id: id.to_owned(),
            },
            revision: revision.to_owned(),
            path: path.to_owned(),
        })
    }

    fn api(kind: Kind, id: &str, document: Document) -> Path {
        Path::Api {
            repo: Repo {
                kind,
                id: id.to_owned(),
            },
            document,
        }
    }

    #[test]
    fn files_are_read_for_every_kind_and_both_id_forms() {
        assert_eq!(
            parse("/example-org/demo-model/resolve/main/config.json"),
            Some(file(
                Kind::Model,
                "example-org/demo-model",
                "main",
                "config.json"
            ))
        );
        assert_eq!(
            parse(
                "/datasets/example-org/demo/resolve/refs%2Fconvert%2Fparquet/data/train-00000.parquet"
            ),
            Some(file(
                Kind::Dataset,
                "example-org/demo",
                "refs%2Fconvert%2Fparquet",
                "data/train-00000.parquet"
            ))
        );
        assert_eq!(
            parse("/spaces/example-org/app/resolve/v1.0/app.py"),
            Some(file(Kind::Space, "example-org/app", "v1.0", "app.py"))
        );
        assert_eq!(
            parse("/kernels/example-org/kernel/resolve/main/build/a%20b.so"),
            Some(file(
                Kind::Kernel,
                "example-org/kernel",
                "main",
                "build/a%20b.so"
            ))
        );
        // The oldest models have one segment.
        assert_eq!(
            parse("/demo/resolve/main/config.json"),
            Some(file(Kind::Model, "demo", "main", "config.json"))
        );
        let File { repo, .. } = match parse("/datasets/o/n/resolve/main/x").unwrap() {
            Path::File(file) => file,
            Path::Api { .. } => unreachable!(),
        };
        assert_eq!(repo.group(), "datasets/o/n");
    }

    #[test]
    fn api_documents_are_read() {
        assert_eq!(
            parse("/api/models/example-org/demo-model"),
            Some(api(Kind::Model, "example-org/demo-model", Document::Info))
        );
        assert_eq!(
            parse("/api/models/demo/revision/main"),
            Some(api(Kind::Model, "demo", Document::Revision))
        );
        assert_eq!(
            parse("/api/datasets/o/n/revision/refs%2Fpr%2F1"),
            Some(api(Kind::Dataset, "o/n", Document::Revision))
        );
        assert_eq!(
            parse("/api/spaces/o/n/tree/main"),
            Some(api(Kind::Space, "o/n", Document::Tree))
        );
        assert_eq!(
            parse("/api/kernels/o/n/tree/main/sub%2Fdir"),
            Some(api(Kind::Kernel, "o/n", Document::Tree))
        );
        assert_eq!(
            parse("/api/models/o/n/refs"),
            Some(api(Kind::Model, "o/n", Document::Refs))
        );
        assert_eq!(
            parse("/api/models/demo"),
            Some(api(Kind::Model, "demo", Document::Info))
        );
    }

    #[test]
    fn anything_else_is_refused() {
        for path in [
            "",
            "/",
            "/o/n",
            "/o/n/resolve/main",
            "/o/n/resolve/main/",
            "/o/n/resolve//x",
            "/o/n/blob/main/config.json",
            "/o/n/resolve/main/../secret",
            "/o/n/resolve/%2e%2E/x",
            "/o/n/resolve/main/a/./b",
            "/o/n/resolve/main/a\\b",
            "/o/n/resolve/main/a#b",
            "/o/../resolve/main/x",
            "/o/n m/resolve/main/x",
            "/a/b/c/resolve/main/x",
            "/api",
            "/api/models",
            "/api/users/o/n",
            "/api/models/o/n/revision",
            "/api/models/o/n/revision/main/x",
            "/api/models/o/n/tree",
            "/api/models/o/n/xet-read-token/main",
            "/api/models/o/n/paths-info/main",
            "/api/models/o/n/commits/main",
            "/api/models/o/n/m",
        ] {
            assert_eq!(parse(path), None, "{path}");
        }
        assert!(is_commit("1110a243fdf4706b3f48f1d95db1a4f5529b4d41"));
        for revision in [
            "main",
            "1110A243FDF4706B3F48F1D95DB1A4F5529B4D41",
            "1110a243fdf4706b3f48f1d95db1a4f5529b4d4",
            "1110a243fdf4706b3f48f1d95db1a4f5529b4d41a",
        ] {
            assert!(!is_commit(revision), "{revision}");
        }
    }
}
