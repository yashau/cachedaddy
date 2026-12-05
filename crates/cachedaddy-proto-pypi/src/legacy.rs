//! File URLs in another proxy's layout (`legacy_files`; the docs, *Moving from another proxy*):
//! what a request for one is, and the link on its project's page that names the same file.
//!
//! A lockfile records each file's full URL, so a site that moves to this cache from a proxy that
//! served files below its index path would have to lock everything again. With `legacy_files`,
//! the cache answers those URLs too, below each of its index paths:
//!
//! - `project`: `<index path>/<project>/<filename>`, the project in the path;
//! - `flat`: `<index path>/<filename>`, the project read out of the filename (a wheel's name is
//!   everything before its first `-`, an sdist's everything before its last).
//!
//! Either with `.metadata` (PEP 658) or `.asc` appended. Such a request is planned from its
//! project's page ([`cachedaddy_api::Class::Dependent`]), served to the cache as to any client:
//! the link with exactly that filename is the file's `/files/` URL, which is read back and served
//! as that URL would be: the same entry, verified against the page's digest. A filename the page
//! does not link, or links on a host the cache does not fetch from, is 404.
//!
//! The shapes never take a path a page answers: a project page is `<index path>/<name>/`, or
//! `<name>` without its `/`, one segment; `project` takes two segments only. `flat` takes one
//! segment without a trailing `/` that is a distribution's filename (a known suffix after a
//! `-<version>`), which no client asks for as a page.

use cachedaddy_api::{Document, Error, Result};

use crate::LegacyFiles;
use crate::aged::{is_json, link_filename, percent_decode};
use crate::{files, html, json, name, version};

/// A request for a file in an old proxy's layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Legacy {
    /// The index path it was asked under.
    pub(crate) index_path: String,
    /// The project whose page links the file, in normal form.
    pub(crate) project: String,
    /// The last segment as asked for: the filename, with any `.metadata` or `.asc`.
    pub(crate) segment: String,
}

impl Legacy {
    /// The project page the file is found on, below the index path it was asked under.
    pub(crate) fn page_path(&self) -> String {
        format!("{}/{}/", self.index_path, self.project)
    }

    /// The file's name, percent-decoded, and what follows it in the request: `.metadata`,
    /// `.asc` or nothing.
    pub(crate) fn file(&self) -> (String, &'static str) {
        let (filename, suffix) = split_suffix(&self.segment);
        (percent_decode(filename), suffix)
    }
}

/// `segment` without a trailing `.metadata` or `.asc`, and that suffix.
fn split_suffix(segment: &str) -> (&str, &'static str) {
    for suffix in [".metadata", ".asc"] {
        if let Some(filename) = segment.strip_suffix(suffix) {
            return (filename, suffix);
        }
    }
    (segment, "")
}

/// Reads `rest`, the path below `index_path` (empty or starting with `/`), as a file in one of
/// `shapes`. `None` when it is in none of them, so it is whatever it was without them.
///
/// # Errors
///
/// [`Error::NotFound`] for a path in a shape whose project cannot be: an invalid name in the
/// path, or a filename no project name can be read out of.
pub(crate) fn parse(
    shapes: &[LegacyFiles],
    index_path: &str,
    rest: &str,
) -> Result<Option<Legacy>> {
    let Some(rest) = rest.strip_prefix('/') else {
        return Ok(None);
    };
    let legacy = |project: Option<String>, segment: &str| {
        project
            .map(|project| {
                Some(Legacy {
                    index_path: index_path.to_owned(),
                    project,
                    segment: segment.to_owned(),
                })
            })
            .ok_or(Error::NotFound)
    };
    match rest.split_once('/') {
        Some((project, segment))
            if shapes.contains(&LegacyFiles::Project)
                && !project.is_empty()
                && !segment.is_empty()
                && !segment.contains('/') =>
        {
            legacy(name::normalise(project), segment)
        }
        None if shapes.contains(&LegacyFiles::Flat) && is_distribution(rest) => {
            legacy(files::project_of(&percent_decode(rest)), rest)
        }
        _ => Ok(None),
    }
}

/// Whether a segment is a distribution's filename (with any `.metadata` or `.asc`): a known
/// suffix after `-<version>`.
fn is_distribution(segment: &str) -> bool {
    version::of_file(&percent_decode(segment)).is_some()
}

/// The `href` (HTML) or `url` (JSON) of the first link on a project page, as the cache serves it,
/// whose filename (its last path segment, percent-decoded) is `filename`.
///
/// # Errors
///
/// [`Error::Invalid`] for a JSON page that cannot be read.
pub(crate) fn find(page: &Document, filename: &str) -> Result<Option<String>> {
    let named = |href: &str| link_filename(href) == filename;
    if is_json(page) {
        let mut found = None;
        json::rewrite(&page.body, |file| {
            if found.is_none() && named(&file.url) {
                found = Some(file.url.clone());
            }
            None
        })?;
        Ok(found)
    } else {
        Ok(html::find_href(&page.body, named))
    }
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::{Bytes, Document, Error, Headers};

    use super::{Legacy, find, parse};
    use crate::LegacyFiles::{Flat, Project};

    fn legacy(project: &str, segment: &str) -> Legacy {
        Legacy {
            index_path: "/index".to_owned(),
            project: project.to_owned(),
            segment: segment.to_owned(),
        }
    }

    #[test]
    fn the_project_shape_is_two_segments() {
        let read = |rest: &str| parse(&[Project], "/index", rest);
        assert_eq!(
            read("/Annotated_Doc/annotated_doc-0.0.7-py3-none-any.whl").unwrap(),
            Some(legacy(
                "annotated-doc",
                "annotated_doc-0.0.7-py3-none-any.whl"
            ))
        );
        assert_eq!(
            read("/six/six-1.0.tar.gz.metadata").unwrap(),
            Some(legacy("six", "six-1.0.tar.gz.metadata"))
        );
        // Pages, and what is no file, are left alone.
        for rest in [
            "",
            "/",
            "/six",
            "/six/",
            "/six-1.0.tar.gz",
            "/six/x/",
            "/six/a/b",
            "//x.whl",
        ] {
            assert_eq!(read(rest).unwrap(), None, "{rest:?}");
        }
        assert!(matches!(read("/-six/six-1.0.tar.gz"), Err(Error::NotFound)));
        assert!(matches!(
            read("/s%20x/six-1.0.tar.gz"),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn the_flat_shape_is_one_distribution_filename() {
        let read = |rest: &str| parse(&[Flat], "/index", rest);
        assert_eq!(
            read("/torch-2.15.0%2Bcpu-cp314-cp314-manylinux_2_28_x86_64.whl").unwrap(),
            Some(legacy(
                "torch",
                "torch-2.15.0%2Bcpu-cp314-cp314-manylinux_2_28_x86_64.whl"
            ))
        );
        assert_eq!(
            read("/Foo.Bar-1.0.tar.gz.metadata").unwrap(),
            Some(legacy("foo-bar", "Foo.Bar-1.0.tar.gz.metadata"))
        );
        assert_eq!(
            read("/my-pkg-2.0.zip").unwrap(),
            Some(legacy("my-pkg", "my-pkg-2.0.zip"))
        );
        // A page with or without its `/`, a name with a suffix but no version, two segments.
        for rest in [
            "/six",
            "/six/",
            "/zope.interface",
            "/six-1.0.tar.gz/",
            "/nodash.zip",
            "/six/six-1.0.tar.gz",
            "/six-1.0.exe",
        ] {
            assert_eq!(read(rest).unwrap(), None, "{rest:?}");
        }
        assert!(matches!(read("/-1.0.tar.gz"), Err(Error::NotFound)));
    }

    #[test]
    fn both_shapes_at_once_and_none() {
        let both = [Project, Flat];
        assert_eq!(
            parse(&both, "/index", "/six/six-1.0.tar.gz").unwrap(),
            Some(legacy("six", "six-1.0.tar.gz"))
        );
        assert_eq!(
            parse(&both, "/index", "/six-1.0.tar.gz").unwrap(),
            Some(legacy("six", "six-1.0.tar.gz"))
        );
        assert_eq!(parse(&[], "/index", "/six/six-1.0.tar.gz").unwrap(), None);
        assert_eq!(parse(&[], "/index", "/six-1.0.tar.gz").unwrap(), None);
    }

    #[test]
    fn the_file_and_its_suffix() {
        let request = legacy(
            "torch",
            "torch-2.0%2Bcpu-cp312-cp312-linux_x86_64.whl.metadata",
        );
        assert_eq!(request.page_path(), "/index/torch/");
        assert_eq!(
            request.file(),
            (
                "torch-2.0+cpu-cp312-cp312-linux_x86_64.whl".to_owned(),
                ".metadata"
            )
        );
        assert_eq!(
            legacy("six", "six-1.0.tar.gz.asc").file(),
            ("six-1.0.tar.gz".to_owned(), ".asc")
        );
    }

    fn page(content_type: &str, body: &str) -> Document {
        let mut headers = Headers::new();
        headers.append("content-type", content_type);
        Document {
            headers,
            body: Bytes::from(body.to_owned()),
        }
    }

    #[test]
    fn a_file_is_found_by_its_exact_decoded_name() {
        let html = page(
            "text/html",
            "<a href=\"https://c/files/x/six-1.0.tar.gz.old\">a</a>\
             <a href=\"https://c/files/x/six-1.0.tar.gz#sha256=00\">b</a>\
             <a href=\"https://c/files/y/six-1.0.tar.gz\">c</a>\
             <a href=\"https://c/files/x/t-1.0%2Bcpu-py3-none-any.whl?a=1&amp;b=2\">d</a>",
        );
        assert_eq!(
            find(&html, "six-1.0.tar.gz").unwrap().as_deref(),
            Some("https://c/files/x/six-1.0.tar.gz#sha256=00")
        );
        assert_eq!(
            find(&html, "t-1.0+cpu-py3-none-any.whl")
                .unwrap()
                .as_deref(),
            Some("https://c/files/x/t-1.0%2Bcpu-py3-none-any.whl?a=1&b=2")
        );
        assert_eq!(find(&html, "SIX-1.0.tar.gz").unwrap(), None);
        assert_eq!(find(&html, "six-1.0").unwrap(), None);
        let json = page(
            "application/vnd.pypi.simple.v1+json",
            r#"{"files":[{"filename":"six-1.0.tar.gz","url":"https://c/files/z/six-1.0.tar.gz","hashes":{}}]}"#,
        );
        assert_eq!(
            find(&json, "six-1.0.tar.gz").unwrap().as_deref(),
            Some("https://c/files/z/six-1.0.tar.gz")
        );
        assert!(matches!(
            find(&page("application/json", "{"), "x"),
            Err(Error::Invalid(_))
        ));
    }
}
