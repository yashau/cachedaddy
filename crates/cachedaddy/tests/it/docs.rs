//! The documents a deployment serves about itself, from a sample configuration through the
//! binary's own path (the configuration loaded with the compiled-in registry, every plugin
//! built): the generated `/llms.txt` and both `OpenAPI` documents against golden files, which
//! `mise run lint:openapi` also validates against the `OpenAPI` 3.1 schema; every protocol
//! describing itself; and every client setting agreeing with the README and the documentation's
//! pages (docs/src/content/docs), which stay the source of truth for their wording; and the quick
//! start's `/llms.txt` excerpt being what its own configuration serves; and every documentation
//! link the documents carry being a page on the documentation site.
//!
//! `CACHEDADDY_BLESS=1 cargo test -p cachedaddy --test it docs::` rewrites the golden files.
#![cfg(all(
    feature = "proto-actions",
    feature = "proto-apk",
    feature = "proto-apt",
    feature = "proto-arch",
    feature = "proto-chef",
    feature = "proto-composer",
    feature = "proto-conan",
    feature = "proto-conda",
    feature = "proto-cpan",
    feature = "proto-crates",
    feature = "proto-cran",
    feature = "proto-freebsd",
    feature = "proto-galaxy",
    feature = "proto-git",
    feature = "proto-go",
    feature = "proto-helm",
    feature = "proto-hex",
    feature = "proto-http",
    feature = "proto-huggingface",
    feature = "proto-maven",
    feature = "proto-npm",
    feature = "proto-nuget",
    feature = "proto-oci",
    feature = "proto-pub",
    feature = "proto-pypi",
    feature = "proto-rpm",
    feature = "proto-rubygems",
    feature = "proto-swift",
    feature = "proto-terraform",
    feature = "proto-tuf",
    feature = "auth-static",
    feature = "blob-fs",
    feature = "meta-redb",
))]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use cachedaddy::config;
use cachedaddy::registry::Registry;
use cachedaddy_api::ClientBase;
use cachedaddy_core::docs::{DOCS_SITE, View, admin_openapi, client_openapi, llms_txt, page};
use cachedaddy_core::{Authority, RouteTable};

/// One cache of every protocol, each where the README and the documentation's examples put it.
const SAMPLE: &str = r#"
[admin]
address = "127.0.0.1:0"

[[listener]]
address = "127.0.0.1:0"

[[auth]]
name = "local"
type = "static"
principals = [{ name = "ci", token_sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08" }]

[[cache]]
name = "oci"
type = "oci"
hosts = ["cache.example.org"]

[[cache]]
name = "pub"
type = "pub"
hosts = ["cache.example.org"]
path_prefix = "/pub"

[[cache]]
name = "pypi"
type = "pypi"
hosts = ["cache.example.org"]
path_prefix = "/pypi"

[[cache]]
name = "maven"
type = "maven"
hosts = ["cache.example.org"]
path_prefix = "/maven2"

[[cache]]
name = "go"
type = "go"
hosts = ["cache.example.org"]
path_prefix = "/go"

[[cache]]
name = "github"
type = "git"
hosts = ["cache.example.org"]
path_prefix = "/github"

[[cache]]
name = "nuget"
type = "nuget"
hosts = ["cache.example.org"]
path_prefix = "/nuget"

[[cache]]
name = "jetstack"
type = "helm"
hosts = ["cache.example.org"]
path_prefix = "/helm/jetstack"
upstream = "https://charts.jetstack.io"

[[cache]]
name = "conda"
type = "conda"
hosts = ["cache.example.org"]
path_prefix = "/conda"
upstream = "https://conda.anaconda.org"

[[cache]]
name = "anaconda"
type = "conda"
hosts = ["cache.example.org"]
path_prefix = "/anaconda"
upstream = "https://repo.anaconda.com"

[[cache]]
name = "hex"
type = "hex"
hosts = ["cache.example.org"]
path_prefix = "/hex"

[[cache]]
name = "chef"
type = "chef"
hosts = ["cache.example.org"]
path_prefix = "/chef"

[[cache]]
name = "cpan"
type = "cpan"
hosts = ["cache.example.org"]
path_prefix = "/cpan"

[[cache.repository]]
path = "/"
upstream = "https://www.cpan.org"

[[cache]]
name = "cran"
type = "cran"
hosts = ["cache.example.org"]
path_prefix = "/cran"

[[cache.repository]]
path = "/"
upstream = "https://cloud.r-project.org"

[[cache]]
name = "galaxy"
type = "galaxy"
hosts = ["cache.example.org"]
path_prefix = "/galaxy"

[[cache.repository]]
path = "/"
upstream = "https://galaxy.ansible.com"

[[cache]]
name = "terraform"
type = "terraform"
hosts = ["cache.example.org"]
path_prefix = "/terraform"

[[cache]]
name = "huggingface"
type = "huggingface"
hosts = ["cache.example.org"]
path_prefix = "/hf"

[[cache]]
name = "tuf"
type = "tuf"
hosts = ["cache.example.org"]
path_prefix = "/tuf"

[[cache]]
name = "rubygems"
type = "rubygems"
hosts = ["cache.example.org"]
path_prefix = "/rubygems"

[[cache]]
name = "arch"
type = "arch"
hosts = ["cache.example.org"]
path_prefix = "/arch"

[[cache.repository]]
path = "/archlinux"
upstream = "https://geo.mirror.pkgbuild.com"

[[cache]]
name = "conan"
type = "conan"
hosts = ["cache.example.org"]
path_prefix = "/conan"

[[cache]]
name = "swift"
type = "swift"
hosts = ["cache.example.org"]
path_prefix = "/swift"
upstream = "https://registry.example.org/api/registry/swift"

[[cache]]
name = "github-releases"
type = "http"
hosts = ["cache.example.org"]
path_prefix = "/github-releases"
preset = "github-releases"

[[cache]]
name = "npm"
type = "npm"
hosts = ["npm.cache.example.org", "registry.cache.example.org"]

[[cache]]
name = "crates"
type = "crates"
hosts = ["crates.cache.example.org"]
auth_required = true
auth = ["local"]
anonymous_from = ["10.20.0.0/16"]

[[cache]]
name = "composer"
type = "composer"
hosts = ["composer.cache.example.org"]

[[cache]]
name = "apt"
type = "apt"
hosts = ["apt.cache.example.org"]

[[cache.repository]]
path = "/ubuntu"
upstream = "http://archive.ubuntu.com/ubuntu"

[[cache]]
name = "rpm"
type = "rpm"
hosts = ["rpm.cache.example.org"]

[[cache.repository]]
path = "/fedora"
upstream = "https://mirror.example.org/fedora/linux"

[[cache]]
name = "apk"
type = "apk"
hosts = ["apk.cache.example.org"]

[[cache.repository]]
path = "/alpine"
upstream = "https://dl-cdn.alpinelinux.org/alpine"

[[cache]]
name = "freebsd"
type = "freebsd"
hosts = ["pkg.cache.example.org"]

[[cache.repository]]
path = "/freebsd"
upstream = "https://pkg.FreeBSD.org"

[[cache]]
name = "actions"
type = "actions"
hosts = ["actions-cache.example.org"]
signing_key = "0123456789abcdef0123456789abcdef"

[[cache]]
name = "github-api"
type = "http"
hosts = ["api.github.cache.example.org"]
preset = "github-api"

[[cache]]
name = "govulndb"
type = "http"
hosts = ["cache.example.org"]
path_prefix = "/govulndb"
preset = "go-vulndb"

[[cache]]
name = "julia"
type = "http"
hosts = ["cache.example.org"]
path_prefix = "/julia"
preset = "julia"

[[cache]]
name = "homebrew-api"
type = "http"
hosts = ["homebrew.cache.example.org"]
path_prefix = "/api"
preset = "homebrew-api"

[[cache]]
name = "homebrew"
type = "oci"
hosts = ["homebrew.cache.example.org"]
default_registry = "ghcr.io"

[blob]
type = "fs"
path = "{scratch}/blobs"

[metadata]
type = "redb"
path = "{scratch}/metadata.redb"
"#;

/// The sample's hosts.
const HOSTS: [&str; 11] = [
    "cache.example.org",
    "npm.cache.example.org",
    "crates.cache.example.org",
    "composer.cache.example.org",
    "apt.cache.example.org",
    "rpm.cache.example.org",
    "apk.cache.example.org",
    "pkg.cache.example.org",
    "actions-cache.example.org",
    "api.github.cache.example.org",
    "homebrew.cache.example.org",
];

/// Every protocol in the box, each of which the sample holds a cache of: the registry the
/// binary builds, so a protocol added there cannot be left out here.
fn protocols() -> Vec<&'static str> {
    Registry::compiled_in().protocol.types()
}

/// The sample's route table, as `serve` builds it.
async fn routes(scratch: &Path) -> RouteTable {
    let text = SAMPLE.replace("{scratch}", &scratch.display().to_string());
    let loaded = config::parse(
        &text,
        Vec::<(OsString, OsString)>::new(),
        &Registry::compiled_in(),
    )
    .unwrap();
    let instances = loaded.plugins.build().await.unwrap();
    cachedaddy::serve::spec_of(&loaded.config, &instances)
        .unwrap()
        .routes
}

fn golden(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

/// Compares `actual` with the golden file `name`, or rewrites it with `CACHEDADDY_BLESS=1`.
fn check_golden(name: &str, actual: &str) {
    let path = golden(name);
    if std::env::var_os("CACHEDADDY_BLESS").is_some() {
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert!(
        expected == actual,
        "{name} changed: check the new text, then rewrite it with CACHEDADDY_BLESS=1\n\
         --- expected\n{expected}\n--- actual\n{actual}"
    );
}

fn view(routes: &RouteTable, scheme: &str, host: &str) -> View {
    View::everything(routes, scheme, Authority::parse(host, scheme).unwrap())
}

#[tokio::test]
async fn the_documents_of_a_sample_configuration_match_their_golden_files() {
    let scratch = tempfile::tempdir().unwrap();
    let routes = routes(scratch.path()).await;
    let host = view(&routes, "https", "cache.example.org");
    check_golden("llms.txt", &llms_txt(&host));
    let mut spec = serde_json::to_string_pretty(&client_openapi(&host)).unwrap();
    spec.push('\n');
    check_golden("openapi.json", &spec);
    let mut admin = serde_json::to_string_pretty(&admin_openapi(true)).unwrap();
    admin.push('\n');
    check_golden("admin-openapi.json", &admin);
    // The page shows every operation of the document.
    let html = page(&client_openapi(&host));
    for path in client_openapi(&host)["paths"].as_object().unwrap().keys() {
        assert!(html.contains(&format!("<code>{path}</code>")), "{path}");
    }
    // A host with credentials: how to send them, and nothing secret.
    let crates = llms_txt(&view(&routes, "https", "crates.cache.example.org"));
    assert!(
        crates.contains("a token, or a user name and password"),
        "{crates}"
    );
    assert!(crates.contains("some networks need none"), "{crates}");
    assert!(
        crates.contains("CARGO_REGISTRIES_CACHE_TOKEN=$TOKEN"),
        "{crates}"
    );
    for secret in ["9f86d081", "10.20.", "local"] {
        assert!(!crates.contains(secret), "{secret}: {crates}");
    }
}

/// The page source in `pages` that the documentation site serves at `url`, as Astro maps them:
/// `<path>.mdx` at `<path>/`, `<dir>/index.mdx` at `<dir>/`, any `#anchor` dropped. `None` for
/// a URL that is not a page's directory URL on the site (no trailing `/`, or off the site).
fn page_source(pages: &Path, url: &str) -> Option<PathBuf> {
    let path = url.strip_prefix(DOCS_SITE)?;
    let path = path.split_once('#').map_or(path, |(path, _)| path);
    if path.is_empty() {
        return Some(pages.join("index.mdx"));
    }
    let path = path.strip_suffix('/')?;
    let page = pages.join(format!("{path}.mdx"));
    Some(if page.is_file() {
        page
    } else {
        pages.join(path).join("index.mdx")
    })
}

/// Every `http(s)://` URL in `text`, as far as the markup around it allows.
fn urls(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("https://").or_else(|| rest.find("http://")) {
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '<' | '>' | '\'' | '`'))
            .unwrap_or(tail.len());
        found.push(&tail[..end]);
        rest = &tail[end..];
    }
    found
}

#[tokio::test]
async fn every_docs_link_the_documents_carry_is_a_page_on_the_site() {
    let scratch = tempfile::tempdir().unwrap();
    let routes = routes(scratch.path()).await;
    let pages = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(PAGES);
    let mut documents = Vec::new();
    for host in HOSTS {
        let view = view(&routes, "https", host);
        documents.push(llms_txt(&view));
        documents.push(client_openapi(&view).to_string());
        documents.push(page(&client_openapi(&view)));
    }
    for auth in [true, false] {
        documents.push(admin_openapi(auth).to_string());
        documents.push(page(&admin_openapi(auth)));
    }
    let mut linked = Vec::new();
    for document in &documents {
        for url in urls(document) {
            assert!(
                !url.contains("/blob/main/docs/"),
                "{url}: a page's source, not the site"
            );
            if !url.starts_with(DOCS_SITE) {
                continue;
            }
            let source = page_source(&pages, url)
                .unwrap_or_else(|| panic!("{url}: not a page's URL on the site (a trailing /)"));
            assert!(
                source.is_file(),
                "{url}: no page {} for it",
                source.display()
            );
            linked.push(url.to_owned());
        }
    }
    linked.sort();
    linked.dedup();
    for page in [
        "https://docs.cachedaddy.dev/",
        "https://docs.cachedaddy.dev/security/client-authentication/",
        "https://docs.cachedaddy.dev/operations/observability/",
        "https://docs.cachedaddy.dev/ecosystems/npm/",
    ] {
        assert!(linked.iter().any(|url| url == page), "{page}: {linked:#?}");
    }
}

/// The fenced block of `lang` that follows `after` on `page`, without its fences.
fn block_after<'a>(page: &'a str, after: &str, lang: &str) -> &'a str {
    let rest = &page[page.find(after).unwrap_or_else(|| panic!("no {after:?}"))..];
    let fence = format!("```{lang}\n");
    let start = rest.find(&fence).unwrap_or_else(|| panic!("no {fence:?}")) + fence.len();
    let body = &rest[start..];
    let end = body.find("```").unwrap();
    &body[..end]
}

/// Removes the indentation of a block's first line from each of its lines.
fn dedent(block: &str) -> String {
    let indent = block.len() - block.trim_start_matches(' ').len();
    let mut out = String::new();
    for line in block.lines() {
        out.push_str(line.get(indent..).unwrap_or_else(|| line.trim_start()));
        out.push('\n');
    }
    out
}

#[tokio::test]
async fn the_quick_start_shows_the_llms_txt_its_configuration_serves() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let page =
        std::fs::read_to_string(root.join(PAGES).join("getting-started/quick-start.mdx")).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let text = dedent(block_after(&page, "Write `config.toml`", "toml"))
        .replace("/var/lib/cachedaddy", &scratch.path().display().to_string());
    let loaded = config::parse(
        &text,
        Vec::<(OsString, OsString)>::new(),
        &Registry::compiled_in(),
    )
    .unwrap();
    let instances = loaded.plugins.build().await.unwrap();
    let routes = cachedaddy::serve::spec_of(&loaded.config, &instances)
        .unwrap()
        .routes;
    let served = llms_txt(&view(&routes, "http", "localhost:8080"));
    let shown = dedent(block_after(&page, "It begins:", "text"));
    assert!(
        served.starts_with(&shown),
        "the quick start's /llms.txt is not what its configuration serves\n\
         --- the page\n{shown}\n--- served\n{served}"
    );
}

/// The scheme each sample cache is reached by in the documentation's examples.
fn scheme_of(ecosystem: &str) -> &'static str {
    match ecosystem {
        "apt" | "rpm" | "apk" | "freebsd" => "http",
        _ => "https",
    }
}

/// The placeholders settings write for what the user fills in, as the documentation does.
const PLACEHOLDERS: [&str; 8] = [
    "<path>",
    "<repository>",
    "<tag>",
    "<owner>",
    "<repo>",
    "<branch>",
    "<package>",
    "<name>",
];

/// The parts of a setting that are not the cache's URL nor a placeholder.
fn fragments(setting: &str, base: &ClientBase) -> Vec<String> {
    let mut text = setting.to_owned();
    for name in [base.url(), base.host_path(), base.authority().to_owned()] {
        text = text.replace(&name, "\n");
    }
    for placeholder in PLACEHOLDERS.iter().chain(&["<the path below the tree>"]) {
        text = text.replace(placeholder, "\n");
    }
    text.lines()
        .map(str::to_owned)
        .collect::<Vec<_>>()
        .into_iter()
        .map(|part| part.trim().to_owned())
        .filter(|part| part.len() > 4)
        .collect()
}

/// Where the documentation's pages are, from the workspace's root.
const PAGES: &str = "docs/src/content/docs";

/// Every `.mdx` page below `dir`, in a stable order.
fn mdx_files(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    let mut files = Vec::new();
    for path in entries {
        if path.is_dir() {
            files.extend(mdx_files(&path));
        } else if path.extension().is_some_and(|ext| ext == "mdx") {
            files.push(path);
        }
    }
    files
}

/// A page's text as a reader sees it: MDX's escapes outside code (`&lt;`, `\{`, `\}`) undone.
fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("\\{", "{")
        .replace("\\}", "}")
}

#[tokio::test]
async fn every_setting_reads_as_the_readme_and_the_docs_word_it() {
    let scratch = tempfile::tempdir().unwrap();
    let routes = routes(scratch.path()).await;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let pages = root.join(PAGES);
    let mut docs = std::fs::read_to_string(root.join("README.md")).unwrap();
    for page in mdx_files(&pages) {
        docs.push_str(&unescape(&std::fs::read_to_string(page).unwrap()));
    }
    let mut seen = Vec::new();
    let mut unworded = Vec::new();
    for host in HOSTS {
        for route in routes.on_host(host) {
            let ecosystem = route.ecosystem.as_str();
            seen.push(ecosystem.to_owned());
            let base = ClientBase::new(scheme_of(ecosystem), host, route.path_prefix.as_str());
            let description = route.protocol.describe(&base);
            let name = route.name.as_str();
            assert!(!description.title.is_empty(), "{name}");
            assert!(
                pages
                    .join(format!("{}.mdx", description.reference))
                    .is_file(),
                "{name}: no page {PAGES}/{}.mdx",
                description.reference
            );
            assert!(
                !description.clients.is_empty(),
                "{name}: no client settings"
            );
            assert!(!description.paths.is_empty(), "{name}: no paths");
            let mut operations = Vec::new();
            for path in &description.paths {
                assert!(path.path.starts_with('/'), "{name}: {}", path.path);
                assert_eq!(
                    path.path.matches('{').count(),
                    path.path.matches('}').count(),
                    "{name}: {}",
                    path.path
                );
                let mut names = path.parameters();
                names.sort_unstable();
                names.dedup();
                assert_eq!(
                    names.len(),
                    path.parameters().len(),
                    "{name}: {}",
                    path.path
                );
                for method in path.methods {
                    let operation = (path.path.clone(), format!("{method:?}"));
                    assert!(
                        !operations.contains(&operation),
                        "{name}: {operation:?} twice"
                    );
                    operations.push(operation);
                }
            }
            for setting in description.clients.iter().chain(&description.credentials) {
                for fragment in fragments(&setting.setting, &base) {
                    if !docs.contains(&fragment) {
                        unworded.push(format!("{name}: {fragment:?} of {:?}", setting.setting));
                    }
                }
            }
        }
    }
    assert!(
        unworded.is_empty(),
        "in neither README.md nor the pages in {PAGES}:\n{}",
        unworded.join("\n")
    );
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(
        seen,
        protocols(),
        "every protocol in the box has a cache in the sample and describes itself here"
    );
}

/// Every protocol crate in the workspace is in the default build's registry, under the type its
/// directory names, so the list above covers them all.
#[test]
fn every_protocol_crate_is_registered() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut names: Vec<String> = std::fs::read_dir(&crates)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter_map(|name| name.strip_prefix("cachedaddy-proto-").map(str::to_owned))
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        protocols(),
        "every crates/cachedaddy-proto-<type> is registered as <type>"
    );
}

/// Which protocols would answer the documents' paths themselves, were they at a host's root:
/// only those the documents give way to (the docs, *Self-description*).
#[tokio::test]
async fn a_cache_keeps_the_paths_its_protocol_serves() {
    let scratch = tempfile::tempdir().unwrap();
    let routes = routes(scratch.path()).await;
    let mut owners = Vec::new();
    for host in HOSTS {
        for route in routes.on_host(host) {
            for path in ["/llms.txt", "/openapi.json", "/openapi"] {
                let request = cachedaddy_api::Request {
                    method: cachedaddy_api::Method::Get,
                    path: path.to_owned(),
                    query: None,
                    headers: cachedaddy_api::Headers::default(),
                    base_url: format!("https://{host}"),
                    body: cachedaddy_api::Bytes::new(),
                };
                if route.protocol.classify(&request).is_ok() {
                    owners.push(format!("{} {path}", route.ecosystem));
                }
            }
        }
    }
    assert_eq!(
        owners,
        [
            "tuf /openapi.json",
            "npm /llms.txt",
            "npm /openapi.json",
            "npm /openapi"
        ],
        "a protocol that serves these paths keeps them: say so in the docs"
    );
}
