//! `classify` and `rewrite`, on pages shaped as pypi.org, the `PyTorch` index and the NVIDIA
//! index serve them (checked 2026-11-29).

use std::time::Duration;

use cachedaddy_api::{
    Bytes, Class, Digest, Document, Error, Headers, Method, Plan, Protocol as _, Request,
};

use crate::{Pypi, PypiConfig};

mod legacy;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BASE: &str = "https://cache.example.org/pypi";

const PIP_ACCEPT: &str = "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html; q=0.1, text/html; q=0.01";

fn cache(text: &str) -> Pypi {
    Pypi::new(toml::from_str::<PypiConfig>(text).unwrap())
}

fn request(method: Method, target: &str, accept: Option<&str>) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut headers = Headers::new();
    if let Some(accept) = accept {
        headers.append("accept", accept);
    }
    headers.append("authorization", "Basic dXNlcjpwYXNz");
    Request {
        method,
        path: path.to_owned(),
        query,
        headers,
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn plan(pypi: &Pypi, target: &str, accept: Option<&str>) -> Result<Plan, Error> {
    pypi.classify(&request(Method::Get, target, accept))
}

fn rewrite(pypi: &Pypi, target: &str, content_type: &str, body: &str) -> (String, Headers) {
    let mut headers = Headers::new();
    headers.append("content-type", content_type);
    let document = pypi
        .rewrite(
            &request(Method::Get, target, None),
            Document {
                headers,
                body: Bytes::from(body.to_owned()),
            },
        )
        .unwrap();
    (
        String::from_utf8(document.body.to_vec()).unwrap(),
        document.headers,
    )
}

#[test]
fn pages_are_compressible_and_files_never() {
    let pypi = cache("");
    let file = format!("/files/https/files.pythonhosted.org/{A}/{B}/packages/ab/cd/six-1.0.tar.gz");
    for (target, accept, compressible) in [
        ("/simple/six/", None, true),
        ("/simple/six/", Some(PIP_ACCEPT), true),
        ("/simple/", None, true),
        (file.as_str(), None, false),
        (&format!("{file}.metadata"), None, false),
    ] {
        let plan = plan(&pypi, target, accept).unwrap();
        assert_eq!(pypi.compressible(&plan), compressible, "{target}");
    }
}

#[test]
fn a_page_with_a_lower_serial_is_older() {
    let pypi = cache("");
    let page = plan(&pypi, "/simple/six/", None).unwrap();
    assert_eq!(pypi.kept_headers(&page), ["x-pypi-last-serial"]);
    let serial = |value: Option<&str>| {
        let mut headers = Headers::new();
        if let Some(value) = value {
            headers.append("X-PyPI-Last-Serial", value);
        }
        headers
    };
    for (stored, fetched, older) in [
        (Some("10"), Some("9"), true),
        (Some("10"), Some("10"), false),
        (Some("10"), Some("11"), false),
        (Some("10"), None, false),
        (None, Some("9"), false),
        (Some("10"), Some("nine"), false),
    ] {
        assert_eq!(
            pypi.older(&page, &serial(stored), &serial(fetched)),
            older,
            "{stored:?} then {fetched:?}"
        );
    }
    let file = plan(
        &pypi,
        &format!("/files/https/files.pythonhosted.org/{A}/{B}/packages/ab/cd/six-1.0.tar.gz"),
        None,
    )
    .unwrap();
    assert_eq!(pypi.kept_headers(&file), &[] as &[&str]);
    assert!(!pypi.older(&file, &serial(Some("10")), &serial(Some("9"))));
}

#[test]
fn project_pages_are_normalised_negotiated_and_mutable() {
    let pypi = cache("");
    let json = plan(&pypi, "/simple/Foo_Bar", Some(PIP_ACCEPT)).unwrap();
    assert_eq!(json.key.as_str(), "/simple/foo-bar/#json");
    assert_eq!(
        json.class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    assert!(json.rewrite);
    assert_eq!(json.expected_digest, None);
    assert_eq!(json.group.as_deref(), Some("foo-bar"));
    assert_eq!(json.upstreams.len(), 1);
    let upstream = &json.upstreams[0];
    assert_eq!(
        (upstream.method, upstream.url.as_str()),
        (Method::Get, "https://pypi.org/simple/foo-bar/")
    );
    // Only the Accept the cache chose goes upstream: never the client's credentials.
    let fields: Vec<_> = upstream.headers.iter().collect();
    assert_eq!(
        fields,
        [(
            "accept",
            "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.2, text/html;q=0.01"
        )]
    );
    for (target, accept) in [
        ("/simple/foo-bar/", Some(PIP_ACCEPT)),
        ("/simple/foo.bar", Some(PIP_ACCEPT)),
        ("/simple/FOO--bar/?x=1", Some(PIP_ACCEPT)),
        (
            "/simple/foo-bar/?format=application/vnd.pypi.simple.v1%2Bjson",
            Some("text/html"),
        ),
    ] {
        assert_eq!(
            plan(&pypi, target, accept).unwrap().key,
            json.key,
            "{target}"
        );
    }
    let html = plan(&pypi, "/simple/foo-bar/", Some("text/html")).unwrap();
    assert_eq!(html.key.as_str(), "/simple/foo-bar/#html");
    assert_eq!(html.upstreams[0].url, "https://pypi.org/simple/foo-bar/");
    assert_eq!(
        html.upstreams[0].headers.get("accept"),
        Some("text/html, application/vnd.pypi.simple.v1+html;q=0.1")
    );
    assert_eq!(plan(&pypi, "/simple/foo-bar/", None).unwrap().key, html.key);
    // A HEAD is fetched with GET, so it fills the cache.
    let head = pypi
        .classify(&request(Method::Head, "/simple/x/", None))
        .unwrap();
    assert_eq!(head.upstreams[0].method, Method::Get);
}

#[test]
fn the_project_list_is_cached_long_or_refused() {
    let pypi = cache("upstream = 'https://download.pytorch.org/whl/cpu/'\nproject_list_ttl = '6h'");
    for target in ["/simple", "/simple/"] {
        let list = plan(&pypi, target, None).unwrap();
        assert_eq!(list.key.as_str(), "/simple/#html");
        assert_eq!(
            list.class,
            Class::Mutable {
                ttl: Duration::from_hours(6)
            }
        );
        assert_eq!(
            list.upstreams[0].url,
            "https://download.pytorch.org/whl/cpu/"
        );
        assert_eq!(list.group, None);
        assert!(list.rewrite);
    }
    let refused = cache("project_list = 'refuse'");
    assert!(matches!(
        plan(&refused, "/simple/", None),
        Err(Error::NotFound)
    ));
    assert!(plan(&refused, "/simple/six/", None).is_ok());
}

#[test]
fn other_paths_and_methods_are_refused() {
    let pypi = cache("");
    for target in [
        "/",
        "/pypi/six/json",
        "/simplex",
        "/simple/a/b/",
        "/simple/-a/",
        "/simple/a%2Fb/",
        "/simple/caf%C3%A9/",
        "/files/https/evil.example.org/-/-/x.whl",
        "/files/http/files.pythonhosted.org/-/-/x.whl",
        "/files/https/files.pythonhosted.org/-/-/",
    ] {
        assert!(
            matches!(plan(&pypi, target, None), Err(Error::NotFound)),
            "{target} was served"
        );
    }
    for method in [Method::Post, Method::Put] {
        assert!(matches!(
            pypi.classify(&request(method, "/simple/six/", None)),
            Err(Error::Unsupported(_))
        ));
    }
    assert!(matches!(
        plan(
            &pypi,
            "/files/https/files.pythonhosted.org/-/-/a/../../x.whl",
            None
        ),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn files_are_immutable_verified_and_fetched_from_their_origin() {
    let pypi = cache("");
    let path = format!(
        "/files/https/files.pythonhosted.org/{A}/{B}/packages/ab/cd/Six-1.0-py3-none-any.whl"
    );
    let file = plan(&pypi, &path, None).unwrap();
    assert_eq!(file.key.as_str(), path);
    assert_eq!(file.class, Class::Immutable);
    assert_eq!(file.expected_digest, Some(A.parse().unwrap()));
    assert!(!file.rewrite);
    assert_eq!(file.group.as_deref(), Some("six"));
    assert_eq!(
        file.upstreams[0].url,
        "https://files.pythonhosted.org/packages/ab/cd/Six-1.0-py3-none-any.whl"
    );
    assert!(file.upstreams[0].headers.iter().next().is_none());
    let metadata = plan(&pypi, &format!("{path}.metadata"), None).unwrap();
    assert_eq!(metadata.expected_digest, Some(B.parse().unwrap()));
    assert_eq!(
        metadata.upstreams[0].url,
        "https://files.pythonhosted.org/packages/ab/cd/Six-1.0-py3-none-any.whl.metadata"
    );
    assert_eq!(metadata.group.as_deref(), Some("six"));
    // The index's own origin, any scheme it has; a query is kept in the key and sent.
    let devpi = cache("upstream = 'http://devpi.example.org:3141/root/pypi/+simple/'");
    let own = plan(
        &devpi,
        "/files/http/devpi.example.org:3141/-/-/root/pypi/+f/x-1.tar.gz?t=1",
        None,
    )
    .unwrap();
    assert_eq!(
        own.key.as_str(),
        "/files/http/devpi.example.org:3141/-/-/root/pypi/+f/x-1.tar.gz?t=1"
    );
    assert_eq!(
        own.upstreams[0].url,
        "http://devpi.example.org:3141/root/pypi/+f/x-1.tar.gz?t=1"
    );
    assert_eq!(own.expected_digest, None);
    assert!(matches!(
        plan(
            &devpi,
            "/files/https/files.pythonhosted.org/-/-/x-1.tar.gz",
            None
        ),
        Err(Error::NotFound)
    ));
}

/// A pypi.org project page, as it serves it (one line per file).
fn pypi_html() -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n  <head>\n    <meta name=\"pypi:repository-version\" content=\"1.4\">\n<meta name=\"pypi:project-status\" content=\"active\">    <title>Links for six</title>\n  </head>\n  <body>\n    <h1>Links for six</h1>\n\
<a href=\"https://files.pythonhosted.org/packages/0e/f9/six-1.0.tar.gz#sha256={A}\" data-requires-python=\"&gt;=2.7, !=3.0.*\" >six-1.0.tar.gz</a><br />\n\
<a href=\"https://files.pythonhosted.org/packages/bf/78/six-1.1-py2.py3-none-any.whl#sha256={A}\" data-dist-info-metadata=\"sha256={B}\" data-core-metadata=\"sha256={B}\" data-yanked=\"broken\">six-1.1-py2.py3-none-any.whl</a><br />\n\
</body>\n</html>\n"
    )
}

#[test]
fn html_file_links_point_at_the_cache_and_keep_everything_else() {
    let pypi = cache("");
    let page = pypi_html();
    let (out, headers) = rewrite(&pypi, "/simple/six/", "text/html", &page);
    let expected = page
        .replace(
            "https://files.pythonhosted.org/packages/0e/f9/six-1.0.tar.gz#",
            &format!(
                "{BASE}/files/https/files.pythonhosted.org/{A}/-/packages/0e/f9/six-1.0.tar.gz#"
            ),
        )
        .replace(
            "https://files.pythonhosted.org/packages/bf/78/",
            &format!("{BASE}/files/https/files.pythonhosted.org/{A}/{B}/packages/bf/78/"),
        );
    assert_eq!(out, expected);
    assert_eq!(headers.get("content-type"), Some("text/html"));
    assert_eq!(headers.get("vary"), Some("Accept"));
}

#[test]
fn json_file_urls_point_at_the_cache_and_keep_everything_else() {
    let pypi = cache("");
    let page = format!(
        r#"{{"files":[{{"core-metadata":{{"sha256":"{B}"}},"data-dist-info-metadata":{{"sha256":"{B}"}},"filename":"six-1.1-py2.py3-none-any.whl","hashes":{{"sha256":"{A}"}},"provenance":null,"requires-python":">=2.7","size":11,"upload-time":"2010-06-29T19:56:36.719942Z","url":"https://files.pythonhosted.org/packages/bf/78/six-1.1-py2.py3-none-any.whl","yanked":"broken"}}],"meta":{{"_last-serial":1,"api-version":"1.4"}},"name":"six","project-status":{{"status":"active"}},"versions":["1.1"]}}"#
    );
    let (out, headers) = rewrite(
        &pypi,
        "/simple/six/",
        "application/vnd.pypi.simple.v1+json",
        &page,
    );
    let expected = page.replace(
        "\"url\":\"https://files.pythonhosted.org/packages/",
        &format!("\"url\":\"{BASE}/files/https/files.pythonhosted.org/{A}/{B}/packages/"),
    );
    assert_eq!(out, expected);
    assert_eq!(
        headers.get("content-type"),
        Some("application/vnd.pypi.simple.v1+json")
    );
}

#[test]
fn links_to_other_hosts_are_rewritten_only_when_allowed() {
    // The PyTorch index links its files on another host, relative and absolute.
    let page = format!(
        "<a href=\"https://download-r2.pytorch.org/whl/cpu/torch-2.9.1%2Bcpu-cp312-cp312-manylinux_2_28_x86_64.whl#sha256={A}\" data-core-metadata=\"sha256={B}\" data-upload-time=\"2026-01-23T15:13:04Z\">torch</a>\n<a href=\"/whl/cpu/torch-1.0.whl#sha256={A}\">t</a>\n<a href=\"https://elsewhere.example.org/t.whl\">e</a>"
    );
    let allowed = cache(
        "upstream = 'https://download.pytorch.org/whl/cpu'\nfile_hosts = ['download-r2.pytorch.org']",
    );
    let (out, _) = rewrite(&allowed, "/simple/torch/", "text/html", &page);
    assert_eq!(
        out,
        format!(
            "<a href=\"{BASE}/files/https/download-r2.pytorch.org/{A}/{B}/whl/cpu/torch-2.9.1%2Bcpu-cp312-cp312-manylinux_2_28_x86_64.whl#sha256={A}\" data-core-metadata=\"sha256={B}\" data-upload-time=\"2026-01-23T15:13:04Z\">torch</a>\n<a href=\"{BASE}/files/https/download.pytorch.org/{A}/-/whl/cpu/torch-1.0.whl#sha256={A}\">t</a>\n<a href=\"https://elsewhere.example.org/t.whl\">e</a>"
        )
    );
    // Without the file host, its link stays upstream's; the relative one is on the index's origin.
    let strict = cache("upstream = 'https://download.pytorch.org/whl/cpu'");
    let (out, _) = rewrite(&strict, "/simple/torch/", "text/html", &page);
    assert!(
        out.starts_with("<a href=\"https://download-r2.pytorch.org/whl/cpu/torch-2.9.1"),
        "{out}"
    );
    assert!(out.contains(&format!(
        "{BASE}/files/https/download.pytorch.org/{A}/-/whl/cpu/torch-1.0.whl"
    )));
}

#[test]
fn relative_links_resolve_against_the_upstream_page() {
    // The NVIDIA index links files beside the page.
    let nvidia = cache("upstream = 'https://pypi.nvidia.com/'");
    let page = format!(
        "<a href=\"nvidia_cublas_cu12-12.9.3.13-py3-none-manylinux_2_27_x86_64.whl#sha256={A}\">x</a>"
    );
    let (out, _) = rewrite(&nvidia, "/simple/nvidia_cublas_cu12", "text/html", &page);
    assert_eq!(
        out,
        format!(
            "<a href=\"{BASE}/files/https/pypi.nvidia.com/{A}/-/nvidia-cublas-cu12/nvidia_cublas_cu12-12.9.3.13-py3-none-manylinux_2_27_x86_64.whl#sha256={A}\">x</a>"
        )
    );
    let json = r#"{"files":[{"url":"../../packages/x-1.tar.gz","hashes":{}}]}"#;
    let (out, _) = rewrite(
        &cache(""),
        "/simple/x/",
        "application/vnd.pypi.simple.v1+json",
        json,
    );
    assert_eq!(
        out,
        format!(
            r#"{{"files":[{{"url":"{BASE}/files/https/pypi.org/-/-/packages/x-1.tar.gz","hashes":{{}}}}]}}"#
        )
    );
}

#[test]
fn relative_links_follow_the_pages_base() {
    let (out, _) = rewrite(
        &cache(""),
        "/simple/x/",
        "text/html",
        "<head><base href=\"../../mirror/\"></head><a href=\"x-1.tar.gz\">x</a>",
    );
    assert_eq!(
        out,
        format!(
            "<head><base href=\"../../mirror/\"></head><a href=\"{BASE}/files/https/pypi.org/-/-/mirror/x-1.tar.gz\">x</a>"
        )
    );
}

#[test]
fn the_project_list_links_to_the_cache() {
    // pypi.org links projects by absolute path, the PyTorch index relatively.
    let (out, _) = rewrite(
        &cache(""),
        "/simple/",
        "text/html",
        "<a href=\"/simple/0/\">0</a><a href=\"/simple/a-b/\">a-b</a><a href=\"https://other.example.org/x/\">x</a>",
    );
    assert_eq!(
        out,
        format!(
            "<a href=\"{BASE}/simple/0/\">0</a><a href=\"{BASE}/simple/a-b/\">a-b</a><a href=\"https://other.example.org/x/\">x</a>"
        )
    );
    let (out, _) = rewrite(
        &cache("upstream = 'https://download.pytorch.org/whl/cpu/'"),
        "/simple",
        "text/html",
        "<a href=\"certifi/\">certifi</a>",
    );
    assert_eq!(
        out,
        format!("<a href=\"{BASE}/simple/certifi/\">certifi</a>")
    );
    let list = r#"{"meta":{"api-version":"1.4","_last-serial":9},"projects":[{"name":"0"}]}"#;
    let (out, headers) = rewrite(
        &cache(""),
        "/simple/",
        "application/vnd.pypi.simple.v1+json",
        list,
    );
    assert_eq!(out, list);
    assert_eq!(headers.get("vary"), Some("Accept"));
}

#[test]
fn a_json_answer_to_an_html_key_is_rewritten_as_json_and_bad_json_is_refused() {
    let pypi = cache("");
    // The serialisation is what upstream says it sent, whichever was asked for.
    let (out, _) = rewrite(
        &pypi,
        "/simple/x/",
        "application/vnd.pypi.simple.v1+json",
        r#"{"files":[]}"#,
    );
    assert_eq!(out, r#"{"files":[]}"#);
    let mut headers = Headers::new();
    headers.append("content-type", "application/vnd.pypi.simple.v1+json");
    let error = pypi
        .rewrite(
            &request(Method::Get, "/simple/x/", None),
            Document {
                headers,
                body: Bytes::from_static(b"{\"files\":["),
            },
        )
        .unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error:?}");
}

#[test]
fn every_link_on_a_page_reads_back_as_a_plan_for_its_file() {
    let pypi = cache("");
    let (out, _) = rewrite(&pypi, "/simple/six/", "text/html", &pypi_html());
    let mut links = 0;
    for href in out
        .split("href=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
    {
        let path = href.strip_prefix(BASE).unwrap().split('#').next().unwrap();
        let plan = plan(&pypi, path, None).unwrap();
        assert_eq!(plan.expected_digest, Some(A.parse::<Digest>().unwrap()));
        assert!(
            plan.upstreams[0]
                .url
                .starts_with("https://files.pythonhosted.org/packages/")
        );
        links += 1;
    }
    assert_eq!(links, 2);
}

#[test]
fn the_negative_ttl_is_configurable() {
    assert_eq!(cache("").negative_ttl(), Duration::from_mins(1));
    assert_eq!(
        cache("negative_ttl = '5s'").negative_ttl(),
        Duration::from_secs(5)
    );
}

#[test]
fn every_index_path_names_the_same_project_page() {
    let pypi = cache("index_paths = ['/simple', '/index/']");
    for accept in [None, Some(PIP_ACCEPT)] {
        let simple = plan(&pypi, "/simple/six/", accept).unwrap();
        for target in ["/index/six/", "/index/Six", "/index/six"] {
            let other = plan(&pypi, target, accept).unwrap();
            assert_eq!(other.key, simple.key, "{target}");
            assert_eq!(other.upstreams[0].url, simple.upstreams[0].url, "{target}");
        }
    }
    for target in ["/indexes/six/", "/index/-six/", "/other/six/"] {
        assert!(
            matches!(plan(&pypi, target, None), Err(Error::NotFound)),
            "{target}"
        );
    }
}

#[test]
fn the_default_serves_only_simple() {
    let pypi = cache("");
    assert_eq!(
        plan(&pypi, "/simple/six/", None).unwrap().key.as_str(),
        "/simple/six/#html"
    );
    assert_eq!(
        plan(&pypi, "/simple/", None).unwrap().key.as_str(),
        "/simple/#html"
    );
    for target in ["/index/six/", "/index/"] {
        assert!(
            matches!(plan(&pypi, target, None), Err(Error::NotFound)),
            "{target}"
        );
    }
}

#[test]
fn the_project_list_is_one_entry_per_index_path_and_links_below_it() {
    let pypi = cache("index_paths = ['/simple', '/index']");
    let simple = plan(&pypi, "/simple/", None).unwrap();
    let index = plan(&pypi, "/index", None).unwrap();
    assert_eq!(simple.key.as_str(), "/simple/#html");
    assert_eq!(index.key.as_str(), "/simple/#html#path=/index");
    assert_eq!(index.upstreams[0].url, simple.upstreams[0].url);
    let list = "<a href=\"/simple/six/\">six</a>";
    let (out, _) = rewrite(&pypi, "/index/", "text/html", list);
    assert_eq!(out, format!("<a href=\"{BASE}/index/six/\">six</a>"));
    let (out, _) = rewrite(&pypi, "/simple/", "text/html", list);
    assert_eq!(out, format!("<a href=\"{BASE}/simple/six/\">six</a>"));
    // A list at a path that looks like a project page is not that page's entry.
    let pypi = cache("index_paths = ['/simple/six']");
    assert_eq!(
        plan(&pypi, "/simple/six/", None).unwrap().key.as_str(),
        "/simple/#html#path=/simple/six"
    );
}

#[test]
fn a_project_page_links_the_same_files_under_every_index_path() {
    let pypi = cache("index_paths = ['/simple', '/index']");
    let (simple, _) = rewrite(&pypi, "/simple/six/", "text/html", &pypi_html());
    let (index, _) = rewrite(&pypi, "/index/six/", "text/html", &pypi_html());
    assert_eq!(index, simple);
    assert!(index.contains(&format!("\"{BASE}/files/")), "{index}");
}

#[test]
fn release_times_are_read_through_the_first_index_path() {
    let pypi = cache("index_paths = ['/index']");
    let file = format!("/files/https/files.pythonhosted.org/{A}/{B}/packages/ab/cd/six-1.0.tar.gz");
    let request = request(Method::Get, &file, None);
    let plan = pypi.classify(&request).unwrap();
    let Some(cachedaddy_api::Aged::Artefact(artefact)) = pypi.aged(&request, &plan) else {
        panic!("a file is an artefact");
    };
    assert_eq!(artefact.listing.path, "/index/six/");
    // The JSON page it names is served there, as the same entry.
    let listing = pypi
        .classify(&Request {
            path: artefact.listing.path.clone(),
            headers: artefact.listing.headers.clone(),
            ..request
        })
        .unwrap();
    assert_eq!(listing.key.as_str(), "/simple/six/#json");
}
