//! Files in an old proxy's layout (`legacy_files`): planned from their project's page, as the
//! cache serves it, into the plan of the same file's `/files/` URL.

use cachedaddy_api::{Aged, Bytes, Class, Document, Error, Headers, Method, Protocol as _};

use super::{A, B, BASE, cache, plan, pypi_html, request, rewrite};
use crate::Pypi;

const BOTH: &str = "index_paths = ['/simple', '/index']\nlegacy_files = ['project', 'flat']";

/// six's page as the cache serves it under `/index/`.
fn served(pypi: &Pypi) -> Document {
    let (body, headers) = rewrite(pypi, "/index/six/", "text/html", &pypi_html());
    Document {
        headers,
        body: Bytes::from(body),
    }
}

/// The plan `target` is served by: classified, then resolved from six's page.
fn resolved(pypi: &Pypi, target: &str) -> Result<cachedaddy_api::Plan, Error> {
    let request = request(Method::Get, target, None);
    let dependent = pypi.classify(&request)?;
    assert_eq!(dependent.class, Class::Dependent, "{target}");
    assert_eq!(pypi.dependency(&request)?, "/index/six/", "{target}");
    pypi.resolve(&request, served(pypi))
}

#[test]
fn an_old_file_url_is_served_as_its_files_url() {
    let pypi = cache(BOTH);
    let link = format!(
        "/files/https/files.pythonhosted.org/{A}/{B}/packages/bf/78/six-1.1-py2.py3-none-any.whl"
    );
    let direct = plan(&pypi, &link, None).unwrap();
    for target in [
        "/index/six/six-1.1-py2.py3-none-any.whl",
        "/index/Six/six-1.1-py2.py3-none-any.whl",
        "/index/six-1.1-py2.py3-none-any.whl",
    ] {
        assert_eq!(resolved(&pypi, target).unwrap(), direct, "{target}");
    }
    let metadata = plan(&pypi, &format!("{link}.metadata"), None).unwrap();
    assert_eq!(metadata.expected_digest, Some(B.parse().unwrap()));
    for target in [
        "/index/six/six-1.1-py2.py3-none-any.whl.metadata",
        "/index/six-1.1-py2.py3-none-any.whl.metadata",
    ] {
        assert_eq!(resolved(&pypi, target).unwrap(), metadata, "{target}");
    }
    let sdist = resolved(&pypi, "/index/six/six-1.0.tar.gz").unwrap();
    assert_eq!(
        sdist.upstreams[0].url,
        "https://files.pythonhosted.org/packages/0e/f9/six-1.0.tar.gz"
    );
    assert_eq!(sdist.expected_digest, Some(A.parse().unwrap()));
}

#[test]
fn a_file_the_page_does_not_link_through_the_cache_is_not_found() {
    let pypi = cache(BOTH);
    for target in [
        "/index/six/six-9.9.tar.gz",
        "/index/six/SIX-1.0.tar.gz",
        "/index/six-9.9-py3-none-any.whl",
    ] {
        assert!(
            matches!(resolved(&pypi, target), Err(Error::NotFound)),
            "{target}"
        );
    }
    // A link left pointing upstream (a host the cache does not fetch from) is not served.
    let mut headers = Headers::new();
    headers.append("content-type", "text/html");
    let page = Document {
        headers,
        body: Bytes::from_static(
            b"<a href=\"https://elsewhere.example.org/six-1.0.tar.gz#sha256=00\">six-1.0.tar.gz</a>",
        ),
    };
    let request = request(Method::Get, "/index/six/six-1.0.tar.gz", None);
    assert!(matches!(pypi.resolve(&request, page), Err(Error::NotFound)));
}

#[test]
fn old_file_urls_are_answered_only_in_the_shapes_configured() {
    let off = cache("index_paths = ['/simple', '/index']");
    for target in ["/index/six/six-1.0.tar.gz", "/simple/six/six-1.0.tar.gz"] {
        assert!(
            matches!(plan(&off, target, None), Err(Error::NotFound)),
            "{target}"
        );
    }
    // Without `flat`, a filename is read as a project name, as it always was.
    assert_eq!(
        plan(&off, "/index/six-1.0.tar.gz", None)
            .unwrap()
            .key
            .as_str(),
        "/simple/six-1-0-tar-gz/#html"
    );
    let project = cache("legacy_files = ['project']");
    assert_eq!(
        plan(&project, "/simple/six/six-1.0.tar.gz", None)
            .unwrap()
            .class,
        Class::Dependent
    );
    assert_eq!(
        plan(&project, "/simple/six-1.0.tar.gz", None)
            .unwrap()
            .key
            .as_str(),
        "/simple/six-1-0-tar-gz/#html"
    );
    let flat = cache("legacy_files = ['flat']");
    assert_eq!(
        plan(&flat, "/simple/six-1.0.tar.gz", None).unwrap().class,
        Class::Dependent
    );
    assert!(matches!(
        plan(&flat, "/simple/six/six-1.0.tar.gz", None),
        Err(Error::NotFound)
    ));
}

#[test]
fn pages_keep_their_paths_beside_old_file_urls() {
    let pypi = cache(BOTH);
    for (target, key) in [
        ("/index/", "/simple/#html#path=/index"),
        ("/index", "/simple/#html#path=/index"),
        ("/index/six/", "/simple/six/#html"),
        ("/index/six", "/simple/six/#html"),
        ("/index/zope.interface", "/simple/zope-interface/#html"),
        ("/index/six-1.0.tar.gz/", "/simple/six-1-0-tar-gz/#html"),
        ("/index/nodash.zip", "/simple/nodash-zip/#html"),
    ] {
        let plan = plan(&pypi, target, None).unwrap();
        assert_eq!((plan.key.as_str(), plan.rewrite), (key, true), "{target}");
    }
    for target in [
        "/index/six/six-1.0.tar.gz/",
        "/index/six/a/six-1.0.tar.gz",
        "/index/-six/six-1.0.tar.gz",
        "/index/-1.0.tar.gz",
        "/indexes/six-1.0.tar.gz",
    ] {
        assert!(
            matches!(plan(&pypi, target, None), Err(Error::NotFound)),
            "{target}"
        );
    }
    // The cache's own file URLs are untouched.
    let link = format!("/files/https/files.pythonhosted.org/{A}/-/packages/six-1.0.tar.gz");
    assert_eq!(plan(&pypi, &link, None).unwrap().class, Class::Immutable);
}

#[test]
fn an_old_file_url_is_judged_as_its_projects_file() {
    let pypi = cache("index_paths = ['/index', '/simple']\nlegacy_files = ['project', 'flat']");
    for target in [
        "/simple/six/six-1.1-py2.py3-none-any.whl.metadata",
        "/simple/six-1.1-py2.py3-none-any.whl",
    ] {
        let request = request(Method::Get, target, None);
        let plan = pypi.classify(&request).unwrap();
        assert_eq!(plan.group.as_deref(), Some("six"), "{target}");
        let Some(Aged::Artefact(artefact)) = pypi.aged(&request, &plan) else {
            panic!("{target} is an artefact");
        };
        assert_eq!(artefact.package, "six");
        assert_eq!(artefact.version, "six-1.1-py2.py3-none-any.whl");
        assert_eq!(artefact.listing.path, "/index/six/");
        assert_eq!(
            pypi.artefact_version(&request, &plan),
            Some(("six".to_owned(), "six-1.1-py2.py3-none-any.whl".to_owned()))
        );
    }
}

#[test]
fn a_plus_in_a_local_version_matches_however_it_is_quoted() {
    let pypi = cache(
        "index_paths = ['/whl/cpu']\nlegacy_files = ['flat']\nupstream = 'https://download.example.org/whl/cpu'\nfile_hosts = ['files.example.org']",
    );
    let html = format!(
        "<a href=\"https://files.example.org/whl/cpu/torch-2.15.0%2Bcpu-cp314-cp314-manylinux_2_28_x86_64.whl#sha256={A}\">torch-2.15.0+cpu-cp314-cp314-manylinux_2_28_x86_64.whl</a>"
    );
    let (body, headers) = rewrite(&pypi, "/whl/cpu/torch/", "text/html", &html);
    for target in [
        "/whl/cpu/torch-2.15.0%2Bcpu-cp314-cp314-manylinux_2_28_x86_64.whl",
        "/whl/cpu/torch-2.15.0%2bcpu-cp314-cp314-manylinux_2_28_x86_64.whl",
        "/whl/cpu/torch-2.15.0+cpu-cp314-cp314-manylinux_2_28_x86_64.whl",
    ] {
        let request = request(Method::Get, target, None);
        assert_eq!(pypi.dependency(&request).unwrap(), "/whl/cpu/torch/");
        let plan = pypi
            .resolve(
                &request,
                Document {
                    headers: headers.clone(),
                    body: Bytes::from(body.clone()),
                },
            )
            .unwrap();
        assert_eq!(
            plan.upstreams[0].url,
            "https://files.example.org/whl/cpu/torch-2.15.0%2Bcpu-cp314-cp314-manylinux_2_28_x86_64.whl",
            "{target}"
        );
        assert_eq!(plan.expected_digest, Some(A.parse().unwrap()));
    }
    assert!(
        body.starts_with(&format!("<a href=\"{BASE}/files/")),
        "{body}"
    );
}

#[test]
fn a_file_url_that_would_not_parse_is_never_planned() {
    // The `proto_pypi` fuzz target's crash: a page linking a `/files/` URL whose path holds a
    // `<`, which a URL's path may not hold unescaped, was planned as that upstream URL.
    let pypi = cache(BOTH);
    let mut headers = Headers::new();
    headers.append("content-type", "application/vnd.pypi.simple.v1+json");
    let page = format!(
        "{{\"meta\":{{\"api-version\":\"1.1\"}},\"name\":\"torch\",\"files\":[{{\"filename\":\"torch-2.15.0+cpu-cp314-cp314-manylinux_2_28_x86_64.whl\",\"url\":\"{BASE}/files/https/files.pythonhosted.org/{A}/-/w<jtmhl/cpu/torch-2.15.0%2Bcpu-cp314-cp314-manylinux_2_28_x86_64.whl\",\"hashes\":{{\"sha256\":\"{A}\"}}}}]}}"
    );
    let asked = request(
        Method::Get,
        "/simple/torch-2.15.0%2Bcpu-cp314-cp314-manylinux_2_28_x86_64.whl",
        None,
    );
    let planned = pypi.resolve(
        &asked,
        Document {
            headers,
            body: Bytes::from(page),
        },
    );
    assert!(matches!(planned, Err(Error::Invalid(_))), "{planned:?}");

    // Each character a URL's path refuses, in a `/files/` URL asked for directly and in an
    // upstream link: the request is refused, and the link is left pointing upstream, so no
    // old file URL finds it either.
    for c in ['<', '>', '`'] {
        let link = format!("/files/https/files.pythonhosted.org/{A}/-/a{c}b/six-1.0.tar.gz");
        assert!(
            matches!(plan(&pypi, &link, None), Err(Error::Invalid(_))),
            "{link}"
        );
        let upstream = format!("https://files.pythonhosted.org/a{c}b/six-1.0.tar.gz");
        let html = format!("<a href=\"{upstream}#sha256={A}\">six-1.0.tar.gz</a>");
        let (body, headers) = rewrite(&pypi, "/index/six/", "text/html", &html);
        assert!(body.contains(&format!("href=\"{upstream}#")), "{body}");
        let asked = request(Method::Get, "/index/six/six-1.0.tar.gz", None);
        let page = Document {
            headers,
            body: Bytes::from(body),
        };
        assert!(matches!(pypi.resolve(&asked, page), Err(Error::NotFound)));
    }
    // The same for a query: `"`, `<` and `>` are refused there.
    for c in ['"', '<', '>'] {
        let link = format!("/files/https/files.pythonhosted.org/{A}/-/six-1.0.tar.gz?a{c}b");
        assert!(
            matches!(plan(&pypi, &link, None), Err(Error::Invalid(_))),
            "{link}"
        );
    }
}
