//! The cache's own URLs for files: what a rewritten link points at, and how a request for one is
//! read back.
//!
//! A file at `<scheme>://<authority><path>[?<query>]` is served at
//!
//! ```text
//! <base>/files/<scheme>/<authority>/<file sha256 | ->/<metadata sha256 | ->/<path>[?<query>]
//! ```
//!
//! The origin is in the path, so one cache serves files from every host its pages link (the
//! `PyTorch` index links `download-r2.pytorch.org`); only the index's own origin and the configured
//! `file_hosts` are ever fetched. The two digests are the ones the page published (the link's
//! `#sha256=` and its `data-core-metadata`), so a file is verified with no lookup: the protocol
//! does no I/O. The filename stays the last segment, as installers read it from there, and the
//! metadata file of PEP 658 is the same URL with `.metadata` appended, as clients build it.

use cachedaddy_api::{Digest, Error, Result};

use crate::url::Url;

/// The first segment of every file URL.
pub(crate) const PREFIX: &str = "/files/";

/// What stands for an unknown digest.
const NONE: &str = "-";

/// A request for a file, read back from its URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileRequest {
    /// The upstream URL.
    pub(crate) url: Url,
    /// The digest to verify against: the file's, or for a `.metadata` request the metadata's.
    pub(crate) expected: Option<Digest>,
    /// The filename, the last segment of the path.
    pub(crate) filename: String,
    /// The cache key: the request in one spelling (the authority and digests lowercase, a port's
    /// `:` unescaped), so the URL pip quotes and the one uv sends are one object.
    pub(crate) key: String,
}

/// The cache URL for a file at `url`, with the page's `fragment` kept as written; `None` if the
/// path holds something the cache would refuse to fetch (so the link is better left as it is).
pub(crate) fn link(
    base: &str,
    url: &Url,
    file: Option<Digest>,
    metadata: Option<Digest>,
    fragment: Option<&str>,
) -> Option<String> {
    check_path(&url.path).ok()?;
    if url.query.as_deref().is_some_and(|query| !query_text(query)) {
        return None;
    }
    let digest = |d: Option<Digest>| d.map_or_else(|| NONE.to_owned(), |d| d.to_string());
    let mut link = format!(
        "{base}/files/{}/{}/{}/{}{}",
        url.scheme,
        url.authority,
        digest(file),
        digest(metadata),
        url.target()
    );
    if let Some(fragment) = fragment {
        link.push('#');
        link.push_str(fragment);
    }
    Some(link)
}

/// The digest a link's fragment publishes: `sha256=<hex>`. Other hashes the spec allows (`md5`,
/// `sha512`...) give none, since every stored object is named by its SHA-256.
pub(crate) fn fragment_digest(fragment: Option<&str>) -> Option<Digest> {
    // uv reads the fragment percent-decoded; `sha256%3D<hex>` is the same hash.
    let fragment = fragment?.replace("%3D", "=").replace("%3d", "=");
    let (name, value) = fragment.split_once('=')?;
    if !name.eq_ignore_ascii_case("sha256") {
        return None;
    }
    value.parse().ok()
}

/// Reads a request path below [`PREFIX`] back into the file it names. `allowed` says whether an
/// origin (`scheme://authority`) may be fetched.
///
/// # Errors
///
/// [`Error::NotFound`] for a path of the wrong shape or an origin not allowed;
/// [`Error::Invalid`] for a path the cache will not send upstream (dot segments, encoded
/// separators).
pub(crate) fn parse(
    path: &str,
    query: Option<&str>,
    allowed: impl Fn(&str, &str) -> bool,
) -> Result<FileRequest> {
    let rest = path.strip_prefix(PREFIX).ok_or(Error::NotFound)?;
    let mut parts = rest.splitn(5, '/');
    let (Some(scheme), Some(authority), Some(file), Some(metadata), Some(tail)) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(Error::NotFound);
    };
    // pip quotes every path segment of a link before fetching it, so a port's `:` arrives as
    // `%3A`.
    let authority = authority.to_ascii_lowercase().replace("%3a", ":");
    if !matches!(scheme, "http" | "https") || !allowed(scheme, &authority) {
        return Err(Error::NotFound);
    }
    let digest = |text: &str| -> Result<Option<Digest>> {
        if text == NONE {
            Ok(None)
        } else {
            text.parse().map(Some).map_err(|_| Error::NotFound)
        }
    };
    let (file, metadata) = (digest(file)?, digest(metadata)?);
    let path = format!("/{tail}");
    check_path(&path)?;
    let filename = path.rsplit('/').next().unwrap_or_default().to_owned();
    if filename.is_empty() {
        return Err(Error::NotFound);
    }
    let query = query.filter(|query| !query.is_empty());
    if query.is_some_and(|query| !query_text(query)) {
        return Err(Error::Invalid(
            "the query has a character a URL may not hold".to_owned(),
        ));
    }
    // A PEP 658 metadata file is the file's URL with `.metadata` appended; a signature (the
    // `data-gpg-sig` of PEP 503) is the file's URL with `.asc`. Neither is the file itself.
    let expected = if filename.to_ascii_lowercase().ends_with(".metadata") {
        metadata
    } else if filename.to_ascii_lowercase().ends_with(".asc") {
        None
    } else {
        file
    };
    let text = |d: Option<Digest>| d.map_or_else(|| NONE.to_owned(), |d| d.to_string());
    let url = Url {
        scheme: scheme.to_owned(),
        authority,
        path,
        query: query.map(str::to_owned),
    };
    let key = format!(
        "{PREFIX}{}/{}/{}/{}{}",
        url.scheme,
        url.authority,
        text(file),
        text(metadata),
        url.target()
    );
    Ok(FileRequest {
        url,
        expected,
        filename,
        key,
    })
}

/// Refuses a path the cache will not send upstream as given, since an upstream may read it as
/// another path: a `.` or `..` segment, plain or encoded; an encoded `/`, `\` or NUL; a raw `\`;
/// a `%` without two hex digits; anything but visible ASCII, or what a URL's path may not hold
/// unescaped (`<`, `>`, `` ` ``, `?`, `#`), so the upstream URL made of it always parses.
fn check_path(path: &str) -> Result<()> {
    let invalid = |why: &str| Err(Error::Invalid(format!("the file path {why}")));
    if !visible(path) || path.contains(['<', '>', '`', '?', '#']) {
        return invalid("has a character a URL may not hold");
    }
    if path.contains('\\') {
        return invalid("has a \\");
    }
    let bytes = path.as_bytes();
    for (i, _) in path.match_indices('%') {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match hex {
            None => return invalid("has a % not followed by two hex digits"),
            Some(b'/' | b'\\' | 0) => return invalid("has an encoded /, \\ or NUL"),
            Some(_) => {}
        }
    }
    for segment in path.split('/') {
        let decoded = segment.replace("%2e", ".").replace("%2E", ".");
        if decoded == "." || decoded == ".." {
            return invalid("has a . or .. segment");
        }
    }
    Ok(())
}

/// Visible ASCII: what a URL may hold unescaped.
fn visible(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_graphic())
}

/// What a URL's query may hold unescaped: visible ASCII but `"`, `#`, `<` and `>`.
fn query_text(text: &str) -> bool {
    visible(text) && !text.contains(['"', '#', '<', '>'])
}

/// The project a distribution's filename names, normalised, for the stats group: a wheel's or an
/// egg's name is everything before its first `-` (PEP 427 escapes `-` in it), an sdist's
/// everything before its last (`<name>-<version>.tar.gz`).
pub(crate) fn project_of(filename: &str) -> Option<String> {
    let name = filename
        .strip_suffix(".metadata")
        .or_else(|| filename.strip_suffix(".asc"))
        .unwrap_or(filename);
    let project = if let Some(wheel) = name
        .strip_suffix(".whl")
        .or_else(|| name.strip_suffix(".egg"))
    {
        wheel.split('-').next()?
    } else {
        name.rsplit_once('-')?.0
    };
    crate::name::normalise(project)
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::{Digest, Error};

    use super::{fragment_digest, link, parse, project_of};
    use crate::url::Url;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn digest(hex: &str) -> Digest {
        hex.parse().unwrap()
    }

    fn any(_: &str, authority: &str) -> bool {
        authority == "files.example.org"
    }

    #[test]
    fn a_link_reads_back_as_the_file_and_its_metadata() {
        let url =
            Url::parse("https://files.example.org/packages/ab/cd/t-1.0%2Bcpu-py3-none-any.whl")
                .unwrap();
        let fragment = format!("sha256={}", A.to_uppercase());
        let file = fragment_digest(Some(&fragment));
        assert_eq!(file, Some(digest(A)));
        let link = link(
            "https://c.example/pypi",
            &url,
            file,
            Some(digest(B)),
            Some(&fragment),
        )
        .unwrap();
        assert_eq!(
            link,
            format!(
                "https://c.example/pypi/files/https/files.example.org/{A}/{B}/packages/ab/cd/t-1.0%2Bcpu-py3-none-any.whl#{fragment}"
            )
        );
        let path = link
            .strip_prefix("https://c.example/pypi")
            .unwrap()
            .split('#')
            .next()
            .unwrap();
        let back = parse(path, None, any).unwrap();
        assert_eq!(back.url, url);
        assert_eq!(back.expected, Some(digest(A)));
        assert_eq!(back.filename, "t-1.0%2Bcpu-py3-none-any.whl");
        let metadata = parse(&format!("{path}.metadata"), None, any).unwrap();
        assert_eq!(metadata.url.path, format!("{}.metadata", url.path));
        assert_eq!(metadata.expected, Some(digest(B)));
        assert_eq!(
            parse(&format!("{path}.asc"), None, any).unwrap().expected,
            None
        );
    }

    #[test]
    fn pips_quoted_port_and_an_encoded_fragment_read_the_same() {
        let allowed = |_: &str, authority: &str| authority == "devpi.example.org:3141";
        let plain = parse(
            &format!("/files/http/devpi.example.org:3141/{A}/-/f/x-1.whl"),
            None,
            allowed,
        )
        .unwrap();
        let quoted = parse(
            &format!(
                "/files/http/Devpi.example.org%3A3141/{}/-/f/x-1.whl",
                A.to_uppercase()
            ),
            None,
            allowed,
        )
        .unwrap();
        assert_eq!(plain, quoted);
        assert_eq!(
            plain.key,
            format!("/files/http/devpi.example.org:3141/{A}/-/f/x-1.whl")
        );
        assert_eq!(
            plain.url.as_string(),
            "http://devpi.example.org:3141/f/x-1.whl"
        );
        assert_eq!(
            fragment_digest(Some(&format!("sha256%3D{A}"))),
            Some(digest(A))
        );
    }

    #[test]
    fn unknown_digests_and_queries_are_kept() {
        let url = Url::parse("http://files.example.org/f/x-1.tar.gz?token=1&b=2").unwrap();
        let link = link("http://c", &url, None, None, Some("md5=00")).unwrap();
        assert_eq!(
            link,
            "http://c/files/http/files.example.org/-/-/f/x-1.tar.gz?token=1&b=2#md5=00"
        );
        assert_eq!(fragment_digest(Some("md5=00")), None);
        assert_eq!(fragment_digest(Some("sha256=12")), None);
        let back = parse(
            "/files/http/files.example.org/-/-/f/x-1.tar.gz",
            Some("token=1&b=2"),
            any,
        )
        .unwrap();
        assert_eq!(back.url, url);
        assert_eq!(back.expected, None);
    }

    #[test]
    fn only_allowed_origins_and_well_formed_paths_are_read_back() {
        for path in [
            "/files/https/other.example.org/-/-/x.whl",
            "/files/ftp/files.example.org/-/-/x.whl",
            "/files/https/files.example.org/-/-/",
            "/files/https/files.example.org/-/x.whl",
            "/files/https/files.example.org/zz/-/x.whl",
            "/files/https/files.example.org",
            "/other",
        ] {
            assert!(
                matches!(parse(path, None, any), Err(Error::NotFound)),
                "{path}"
            );
        }
        for path in [
            "/files/https/files.example.org/-/-/a/../x.whl",
            "/files/https/files.example.org/-/-/a/%2e%2E/x.whl",
            "/files/https/files.example.org/-/-/a%2Fb/x.whl",
            "/files/https/files.example.org/-/-/a%5cb/x.whl",
            "/files/https/files.example.org/-/-/a\\b/x.whl",
            "/files/https/files.example.org/-/-/a%00/x.whl",
            "/files/https/files.example.org/-/-/a%4/x.whl",
            "/files/https/files.example.org/-/-/a b/x.whl",
        ] {
            assert!(
                matches!(parse(path, None, any), Err(Error::Invalid(_))),
                "{path}"
            );
        }
        // The cache never links what it would refuse.
        let url = Url::parse("https://files.example.org/a%2Fb/x.whl").unwrap();
        assert_eq!(link("http://c", &url, None, None, None), None);
    }

    #[test]
    fn the_project_comes_from_the_filename() {
        assert_eq!(
            project_of("Foo_Bar-1.0-py3-none-any.whl").as_deref(),
            Some("foo-bar")
        );
        assert_eq!(project_of("foo.bar-1.0.tar.gz").as_deref(), Some("foo-bar"));
        assert_eq!(project_of("my-pkg-2.0.tar.gz").as_deref(), Some("my-pkg"));
        assert_eq!(
            project_of("torch-2.5.1%2Bcpu-cp312-cp312-linux_x86_64.whl.metadata").as_deref(),
            Some("torch")
        );
        assert_eq!(
            project_of("my_pkg-2.0-py3.12.egg").as_deref(),
            Some("my-pkg")
        );
        assert_eq!(project_of("nodash.zip"), None);
    }
}
