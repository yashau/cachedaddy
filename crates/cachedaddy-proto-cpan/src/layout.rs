//! What a path below a CPAN tree is: an index, an author directory's `CHECKSUMS`, a
//! documentation file an author may upload again, or a distribution's file.

/// What a path below a repository is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A file of `modules/` or of `authors/` itself (`02packages.details.txt.gz`,
    /// `01mailrc.txt.gz`, `03modlist.data.gz`, `06perms.txt.gz`): mutable.
    Index,
    /// An author directory's `CHECKSUMS`: mutable, and the digests of the files beside it.
    Checksums,
    /// A file below `authors/id/` that PAUSE lets an author upload again under the same name
    /// (a README, a `.txt`, `.json`, `.yml`, `.html`, `.pod`...): mutable, with its
    /// distribution's name.
    Document(String),
    /// Any other file below `authors/id/` (a distribution's archive, its `.meta`): immutable,
    /// with its distribution's name.
    Distribution(String),
}

/// The name of an author directory's checksum file.
pub(crate) const CHECKSUMS: &str = "CHECKSUMS";

/// The kind of `rest`, the segments below the repository (at least one); `None` for a path
/// outside CPAN's layout.
pub(crate) fn kind(rest: &[String]) -> Option<Kind> {
    let file = rest.last()?.as_str();
    match rest {
        [top, _] if top == "modules" => Some(Kind::Index),
        [top, name] if top == "authors" && name != "id" => Some(Kind::Index),
        // authors/id/<directory>.../<file>: every author's files are in a directory of their
        // own (`M/MI/MIYAGAWA`), so a file right below `id` is none of them.
        [top, id, _, .., _] if top == "authors" && id == "id" => Some(if file == CHECKSUMS {
            Kind::Checksums
        } else if reuploadable(file) {
            Kind::Document(distribution(file))
        } else {
            Kind::Distribution(distribution(file))
        }),
        _ => None,
    }
}

/// Whether PAUSE lets an author upload a file of this name again: its documentation files,
/// matched by `(readme|\.html|\.txt|\.[xy]ml|\.json|\.[pr]df|\.pod)(\.gz|\.bz2)?$`, case
/// insensitively (PAUSE's *About*). Every other name is uploaded once, ever.
pub(crate) fn reuploadable(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".gz")
        .or_else(|| lower.strip_suffix(".bz2"))
        .unwrap_or(&lower);
    [
        "readme", ".html", ".txt", ".xml", ".yml", ".json", ".pdf", ".rdf", ".pod",
    ]
    .iter()
    .any(|end| stem.ends_with(end))
}

/// The file name endings of a distribution's archive and the files PAUSE writes beside it.
const ENDINGS: [&str; 11] = [
    ".tar.gz", ".tgz", ".tar.bz2", ".tbz", ".tar.xz", ".txz", ".tar.zst", ".zip", ".tar", ".meta",
    ".readme",
];

/// A distribution's name from one of its file names, for stats: `Plack-1.0051.tar.gz` is
/// `Plack`. The name ends at the last `-` followed by a digit or by `v` and a digit, as CPAN
/// names a distribution's version; a file without one is its own name (without its ending).
pub(crate) fn distribution(file: &str) -> String {
    let stem = ENDINGS
        .iter()
        .find_map(|end| file.strip_suffix(end))
        .unwrap_or(file);
    let versioned = |at: usize| {
        let rest = stem[at + 1..].strip_prefix('v').unwrap_or(&stem[at + 1..]);
        rest.starts_with(|c: char| c.is_ascii_digit())
    };
    match stem
        .rmatch_indices('-')
        .map(|(at, _)| at)
        .find(|&at| versioned(at))
    {
        Some(at) if at > 0 => stem[..at].to_owned(),
        _ => stem.to_owned(),
    }
}
