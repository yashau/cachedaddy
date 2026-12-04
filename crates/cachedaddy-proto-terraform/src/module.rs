//! A module version's download location (the module registry protocol's `X-Terraform-Get`, or
//! the `location` of a JSON answer), pointed at the cache where the cache can serve it.
//!
//! A location takes a module `source` argument's syntax: an optional forced getter
//! (`git::`), a URL, a `//subdirectory` inside what it fetches, and a query. Three kinds are
//! rewritten:
//! - **An archive over HTTP**: an `http` or `https` URL on the registry's API host or one of its
//!   `download_hosts`, or a location starting with `/`, `./` or `../`, which the clients resolve
//!   against the download step's URL. It becomes a link to the cache
//!   (`.../<version>/archive/<hash>/<file>`), keeping the URL's last segment (the clients tell an
//!   archive's format by its extension), its `//subdirectory` and its query (`archive=` names a
//!   format too). `<hash>` is that of the location the link was made from, so a location the
//!   registry changes is a new link.
//! - **A git repository over HTTP** (`git::https://<host>/...`, or GitHub's shorthand
//!   `github.com/<owner>/<repo>`) on a host the cache's `git` setting names: pointed at that git
//!   cache, the rest kept.
//! - Anything else (another git host, `git::ssh://`, `s3::`, `gcs::`, `hg::`, a host not
//!   allowed) is left as it is: the client fetches it where the registry said.

use sha2::{Digest as _, Sha256};

use crate::url::{Url, escaped};

/// What a location names when it is an archive the cache serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Archive {
    /// The URL the archive is fetched from: the location without its subdirectory and without
    /// the clients' own query arguments (`archive`, `checksum`).
    pub(crate) url: Url,
    /// The link's last segment: the URL's (`archive` for an empty one).
    pub(crate) file: String,
    /// `//<subdirectory>` as the location wrote it, or empty.
    pub(crate) subdir: String,
    /// The location's query as it wrote it, for the link.
    pub(crate) query: Option<String>,
    /// A SHA-256 the location's `checksum=sha256:<hex>` names, lowercase.
    pub(crate) sha256: Option<String>,
}

/// The first 16 hex digits of the SHA-256 of a location: the `<hash>` of its archive link.
pub(crate) fn hash(location: &str) -> String {
    use std::fmt::Write as _;
    let digest = Sha256::digest(location.as_bytes());
    digest.iter().take(8).fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

/// A location's forced getter (`git` of `git::https://...`) and the rest.
fn forced(location: &str) -> (Option<&str>, &str) {
    match location.split_once("::") {
        Some((getter, rest))
            if !getter.is_empty() && getter.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            (Some(getter), rest)
        }
        _ => (None, location),
    }
}

/// `source` split into the part before its `//subdirectory`, the `//subdirectory`, and its
/// query: the subdirectory is the first `//` after the scheme's `://`.
fn parts(source: &str) -> (&str, &str, Option<&str>) {
    let (main, query) = match source.split_once('?') {
        Some((main, query)) => (main, Some(query)),
        None => (source, None),
    };
    let after = main.find("://").map_or(0, |at| at + 3);
    match main[after..].find("//") {
        Some(at) => {
            let (url, subdir) = main.split_at(after + at);
            (url, subdir, query)
        }
        None => (main, "", query),
    }
}

/// The archive a location names, if it is one fetched over HTTP: resolved against `download`
/// (the download step's URL) when it starts with `/`, `./` or `../`. Whether its host may be
/// fetched from is the caller's to judge.
pub(crate) fn archive(location: &str, download: &Url) -> Option<Archive> {
    let location = location.trim();
    let (getter, source) = forced(location);
    if getter.is_some_and(|getter| getter != "http" && getter != "https") {
        return None;
    }
    let (main, subdir, query) = parts(source);
    let url = if main.starts_with("http://") || main.starts_with("https://") {
        Url::parse(main)?
    } else if getter.is_none()
        && (main.starts_with('/') || main.starts_with("./") || main.starts_with("../"))
    {
        download.resolve(main)?
    } else {
        return None;
    };
    let mut sha256 = None;
    let kept: Vec<&str> = query
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter(|argument| {
            let name = argument.split('=').next().unwrap_or_default();
            if name == "checksum" {
                sha256 = argument
                    .strip_prefix("checksum=sha256:")
                    .filter(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                    .map(str::to_ascii_lowercase);
            }
            !argument.is_empty() && name != "archive" && name != "checksum"
        })
        .collect();
    let file = url.path.rsplit('/').next().unwrap_or_default();
    let file = if file.is_empty() { "archive" } else { file };
    // The arguments kept are fetched with the archive, so they go as a request target holds them.
    let kept = if kept.is_empty() {
        None
    } else {
        Some(escaped(&kept.join("&"), true)?)
    };
    Some(Archive {
        url: Url {
            query: kept,
            ..url.clone()
        },
        file: file.to_owned(),
        subdir: subdir.to_owned(),
        query: query.map(str::to_owned),
        sha256,
    })
}

/// A location pointed at a git cache, if it names a repository over HTTP on a host `git_cache`
/// gives a cache's URL for (without a trailing `/`).
pub(crate) fn git(location: &str, git_cache: impl Fn(&str) -> Option<String>) -> Option<String> {
    let location = location.trim();
    let (getter, source) = forced(location);
    let (host, rest) = match getter {
        Some("git") => {
            let rest = source
                .strip_prefix("https://")
                .or_else(|| source.strip_prefix("http://"))?;
            let end = rest.find(['/', '?']).unwrap_or(rest.len());
            let (authority, rest) = rest.split_at(end);
            if authority.contains('@') || !rest.starts_with('/') || rest.len() < 2 {
                return None;
            }
            let host = authority.split(':').next().unwrap_or_default();
            (host.to_ascii_lowercase(), rest)
        }
        // GitHub's shorthand, `github.com/<owner>/<repo>`, a subdirectory and query after it.
        None => {
            let rest = source.strip_prefix("github.com/")?;
            let end = rest.find(['?']).unwrap_or(rest.len());
            let repository = rest[..end].split("//").next().unwrap_or_default();
            let mut segments = repository.split('/');
            let (Some(owner), Some(repo), None) =
                (segments.next(), segments.next(), segments.next())
            else {
                return None;
            };
            if owner.is_empty() || repo.is_empty() {
                return None;
            }
            ("github.com".to_owned(), &source["github.com".len()..])
        }
        Some(_) => return None,
    };
    if !rest.bytes().all(|b| b.is_ascii_graphic() && b != b'#') {
        return None;
    }
    let cache = git_cache(&host)?;
    Some(format!("git::{cache}{rest}"))
}

#[cfg(test)]
mod tests {
    use super::{Archive, archive, git, hash};
    use crate::url::Url;

    fn download() -> Url {
        Url::parse("https://registry.example.com/v1/modules/acme/net/aws/1.0.0/download").unwrap()
    }

    fn cache(host: &str) -> Option<String> {
        (host == "github.com").then(|| "https://cache.example.org/github".to_owned())
    }

    #[test]
    fn archives_keep_their_file_subdirectory_and_query() {
        let found = archive(
            "https://dl.example.com/acme/net/v1.0.0.tar.gz//modules/vpc?archive=tgz&token=x&checksum=sha256:ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
            &download(),
        )
        .unwrap();
        assert_eq!(
            found,
            Archive {
                url: Url::parse("https://dl.example.com/acme/net/v1.0.0.tar.gz?token=x").unwrap(),
                file: "v1.0.0.tar.gz".to_owned(),
                subdir: "//modules/vpc".to_owned(),
                query: Some("archive=tgz&token=x&checksum=sha256:ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789".to_owned()),
                sha256: Some(
                    "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789".to_owned()
                ),
            }
        );
        let relative = archive("./net.zip", &download()).unwrap();
        assert_eq!(
            relative.url.as_string(),
            "https://registry.example.com/v1/modules/acme/net/aws/1.0.0/net.zip"
        );
        let github = archive(
            "https://api.github.com/repos/acme/net/tarball/v0.0.1//*?archive=tar.gz",
            &download(),
        )
        .unwrap();
        assert_eq!(
            github.url.as_string(),
            "https://api.github.com/repos/acme/net/tarball/v0.0.1"
        );
        assert_eq!(github.file, "v0.0.1");
        assert_eq!(github.subdir, "//*");
        // The query it keeps is fetched, so it is sent percent-encoded too.
        let escaped = archive("https://dl.example.com/x.zip?token=a|b", &download()).unwrap();
        assert_eq!(
            escaped.url.as_string(),
            "https://dl.example.com/x.zip?token=a%7Cb"
        );
        let forced = archive("https::https://dl.example.com/x/", &download()).unwrap();
        assert_eq!(forced.file, "archive");
        for other in [
            "git::https://github.com/acme/net?ref=v1",
            "s3::https://s3.amazonaws.com/bucket/net.zip",
            "github.com/acme/net",
            "net.zip",
            "",
            "https://u:p@dl.example.com/x.zip",
        ] {
            assert_eq!(archive(other, &download()), None, "{other}");
        }
    }

    #[test]
    fn git_sources_on_a_cached_host_point_at_its_git_cache() {
        for (location, expected) in [
            (
                "git::https://github.com/terraform-aws-modules/terraform-aws-vpc?ref=26c38a66f12e7c6c93b6a2ba127ad68981a48671",
                "git::https://cache.example.org/github/terraform-aws-modules/terraform-aws-vpc?ref=26c38a66f12e7c6c93b6a2ba127ad68981a48671",
            ),
            (
                "git::https://GitHub.com/acme/net.git//modules/vpc?ref=v1.2.0&depth=1",
                "git::https://cache.example.org/github/acme/net.git//modules/vpc?ref=v1.2.0&depth=1",
            ),
            (
                "github.com/acme/net//modules/vpc?ref=v1",
                "git::https://cache.example.org/github/acme/net//modules/vpc?ref=v1",
            ),
        ] {
            assert_eq!(
                git(location, cache).as_deref(),
                Some(expected),
                "{location}"
            );
        }
        for other in [
            "git::https://gitlab.com/acme/net?ref=v1",
            "git::ssh://git@github.com/acme/net.git",
            "git@github.com:acme/net.git",
            "git::https://u@github.com/acme/net",
            "git::https://github.com",
            "github.com/acme/net/modules/vpc",
            "https://github.com/acme/net/archive/v1.tar.gz",
            "hg::https://github.com/acme/net",
        ] {
            assert_eq!(git(other, cache), None, "{other}");
        }
    }

    #[test]
    fn a_link_hash_is_the_location_s() {
        assert_eq!(hash("a").len(), 16);
        assert_eq!(hash("a"), "ca978112ca1bbdca");
        assert_ne!(hash("a"), hash("b"));
    }
}
