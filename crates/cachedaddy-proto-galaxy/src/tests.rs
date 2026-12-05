use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Algorithm, Artefact, Bytes, Checksum, ChecksumDocument, Class, ClientBase, Document,
    Error, Headers, Listing, Method, Plan, Protocol, Released, Request, Source, UpstreamRequest,
};
use serde_json::{Value, json};

use crate::layout::{Kind, artifact_name, locate};
use crate::{Galaxy, GalaxyConfig};

const CONFIG: &str = r#"
    [[repository]]
    path = "/galaxy"
    upstream = ["https://galaxy.ansible.com", "https://galaxy-mirror.example.org/"]

    [[repository]]
    path = "/hub"
    upstream = "https://hub.example.org"
    index_ttl = "30s"
"#;

/// The protocol of every test, built once (Miri runs these too).
fn galaxy() -> &'static Galaxy {
    static GALAXY: std::sync::LazyLock<Galaxy> =
        std::sync::LazyLock::new(|| Galaxy::new(toml::from_str::<GalaxyConfig>(CONFIG).unwrap()));
    &GALAXY
}

const BASE: &str = "https://cache.example.org/prefix";

fn request(method: Method, base: &str, target: &str) -> Request {
    let (path, query) = target
        .split_once('?')
        .map_or((target, None), |(p, q)| (p, Some(q.to_owned())));
    Request {
        method,
        path: path.to_owned(),
        query,
        headers: Headers::new(),
        base_url: base.to_owned(),
        body: Bytes::new(),
    }
}

fn get(target: &str) -> Request {
    request(Method::Get, BASE, target)
}

fn plan(target: &str) -> Plan {
    galaxy()
        .classify(&get(target))
        .unwrap_or_else(|e| panic!("{target}: {e}"))
}

fn urls(plan: &Plan) -> Vec<&str> {
    plan.upstreams.iter().map(|u| u.url.as_str()).collect()
}

fn rewritten(target: &str, body: &Value) -> Value {
    let document = Document {
        headers: Headers::new(),
        body: Bytes::from(serde_json::to_vec(body).unwrap()),
    };
    let out = galaxy()
        .rewrite(&get(target), document)
        .unwrap_or_else(|e| panic!("{target}: {e}"));
    serde_json::from_slice(&out.body).unwrap()
}

const FIVE_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(5),
};

const PUBLISHED: &str = "/api/v3/plugin/ansible/content/published/collections";
const PUBLISHED_TAIL: &str = "/plugin/ansible/content/published/collections";
const ARTIFACT: &str = "/galaxy/api/v3/plugin/ansible/content/published/collections/artifacts/community-general-10.0.0.tar.gz";
const SHA256: &str = "d3499cab538137d9c5a6e612fae7afd3c0f92b839e4a086b536791fd5d51399e";

/// A version's document as galaxy.ansible.com writes it (metadata cut short).
fn version_document() -> Value {
    json!({
        "version": "10.0.0",
        "href": "/api/content/published/v3/plugin/ansible/content/published/collections/index/community/general/versions/10.0.0/",
        "created_at": "2024-11-04T18:54:05.403615Z",
        "requires_ansible": ">=2.15.0",
        "marks": [],
        "artifact": {
            "filename": "community-general-10.0.0.tar.gz",
            "sha256": SHA256,
            "size": 2_656_136
        },
        "collection": {
            "id": "f90d6d7f-32c9-4b04-a9a2-c5e97853ce3f",
            "name": "general",
            "href": "/api/content/published/v3/plugin/ansible/content/published/collections/index/community/general/"
        },
        "download_url": "https://galaxy.ansible.com/api/v3/plugin/ansible/content/published/collections/artifacts/community-general-10.0.0.tar.gz",
        "name": "general",
        "namespace": {"name": "community", "metadata_sha256": "7fb0"},
        "signatures": [],
        "metadata": {
            "dependencies": {},
            "repository": "https://github.com/ansible-collections/community.general",
            "documentation": "https://galaxy.ansible.com/api/v3/collections/community/general/"
        }
    })
}

#[test]
fn the_api_root_is_mutable_and_offers_v3_alone() {
    let root = plan("/galaxy/api/");
    assert_eq!(root.class, FIVE_MINUTES);
    assert_eq!(root.key.as_str(), "/galaxy/api/");
    assert!(root.rewrite);
    assert_eq!(
        urls(&root),
        [
            "https://galaxy.ansible.com/api/",
            "https://galaxy-mirror.example.org/api/"
        ]
    );
    assert_eq!(root.group, None);
    let body = json!({"available_versions": {"v3": "v3/", "v1": "v1/", "pulp-v3": "pulp/api/v3/"}});
    assert_eq!(
        rewritten("/galaxy/api/", &body),
        json!({"available_versions": {"v3": "v3/"}})
    );
    // A private Galaxy NG's root, below the server's own path.
    let hub = plan("/hub/api/galaxy/");
    assert_eq!(
        hub.class,
        Class::Mutable {
            ttl: Duration::from_secs(30)
        }
    );
    assert_eq!(urls(&hub), ["https://hub.example.org/api/galaxy/"]);
    assert_eq!(
        plan("/hub/api/galaxy/content/rh-certified/").key.as_str(),
        "/hub/api/galaxy/content/rh-certified/"
    );
    assert_eq!(plan("/galaxy/api/content/published/").class, FIVE_MINUTES);
}

/// ansible-galaxy asks for the API root as `<server>/api` (its URL join drops the `/`), and
/// Galaxy answers a document's path without its `/` with a redirect to it: one document.
#[test]
fn a_documents_path_without_its_trailing_slash_is_the_same_document() {
    for (bare, document) in [
        ("/galaxy/api", "/galaxy/api/"),
        ("/hub/api/galaxy", "/hub/api/galaxy/"),
        (
            "/galaxy/api/v3/collections/community/general/versions/10.0.0",
            "/galaxy/api/v3/collections/community/general/versions/10.0.0/",
        ),
        (
            "/galaxy/api/v3/collections/community/general/versions?limit=100",
            "/galaxy/api/v3/collections/community/general/versions/?limit=100",
        ),
    ] {
        let bare_plan = plan(bare);
        let document_plan = plan(document);
        assert_eq!(bare_plan, document_plan, "{bare}");
        assert!(
            urls(&bare_plan)[0].ends_with(
                document
                    .trim_start_matches("/hub")
                    .trim_start_matches("/galaxy")
            )
        );
    }
}

#[test]
fn a_root_scoped_to_a_distribution_answers_the_short_paths_from_it() {
    assert_eq!(
        plan("/hub/api/galaxy/content/rh-certified/v3/collections/ns/coll/versions/1.0.0/")
            .key
            .as_str(),
        "/hub/api/galaxy/content/rh-certified/v3/plugin/ansible/content/rh-certified/collections/index/ns/coll/versions/1.0.0/"
    );
    assert_eq!(
        plan("/galaxy/api/content/published/v3/collections/community/general/").key,
        plan(&format!(
            "/galaxy/api/content/published/v3{PUBLISHED_TAIL}/index/community/general/"
        ))
        .key
    );
}

#[test]
fn the_short_and_the_distribution_spellings_of_a_collection_are_one_entry() {
    for (short, long, kind) in [
        ("collections/", "collections/index/", Kind::Listing),
        (
            "collections/community/general/",
            "collections/index/community/general/",
            Kind::Collection,
        ),
        (
            "collections/community/general/versions/",
            "collections/index/community/general/versions/",
            Kind::Listing,
        ),
        (
            "collections/community/general/versions/10.0.0/",
            "collections/index/community/general/versions/10.0.0/",
            Kind::Version,
        ),
    ] {
        let short_plan = plan(&format!("/galaxy/api/v3/{short}"));
        let long_plan = plan(&format!(
            "/galaxy/api/v3/plugin/ansible/content/published/{long}"
        ));
        assert_eq!(short_plan.key, long_plan.key, "{short}");
        assert_eq!(
            short_plan.key.as_str(),
            format!(
                "/galaxy{PUBLISHED}/{}",
                long.trim_start_matches("collections/")
            )
        );
        // Each is fetched as the client asked: a server without the longer form answers too.
        assert_eq!(
            urls(&short_plan)[0],
            format!("https://galaxy.ansible.com/api/v3/{short}")
        );
        let class = if kind == Kind::Version {
            Class::Immutable
        } else {
            FIVE_MINUTES
        };
        assert_eq!(short_plan.class, class, "{short}");
        assert!(short_plan.rewrite);
        assert_eq!(short_plan.expected_digest, None);
    }
    assert_eq!(
        plan("/galaxy/api/v3/collections/community/general/versions/")
            .group
            .as_deref(),
        Some("galaxy/community.general")
    );
}

#[test]
fn a_page_is_keyed_and_fetched_by_its_query_and_other_documents_drop_it() {
    let first = plan("/galaxy/api/v3/collections/community/general/versions/?limit=100");
    let next = plan(&format!(
        "/galaxy{PUBLISHED}/index/community/general/versions/?limit=100&offset=100"
    ));
    assert_eq!(
        first.key.as_str(),
        format!("/galaxy{PUBLISHED}/index/community/general/versions/?limit=100")
    );
    assert_eq!(
        urls(&next)[0],
        format!(
            "https://galaxy.ansible.com{PUBLISHED}/index/community/general/versions/?limit=100&offset=100"
        )
    );
    assert_ne!(first.key, next.key);
    let version = plan("/galaxy/api/v3/collections/community/general/versions/1.0.0/?x=1");
    assert_eq!(
        version.key,
        plan("/galaxy/api/v3/collections/community/general/versions/1.0.0/").key
    );
    assert!(!urls(&version)[0].contains('?'));
}

#[test]
fn an_artefact_is_immutable_and_checked_against_its_version_document() {
    let artefact = plan(ARTIFACT);
    assert_eq!(artefact.class, Class::Immutable);
    assert!(!artefact.rewrite);
    assert_eq!(artefact.key.as_str(), ARTIFACT);
    assert_eq!(
        urls(&artefact)[0],
        format!("https://galaxy.ansible.com{PUBLISHED}/artifacts/community-general-10.0.0.tar.gz")
    );
    assert_eq!(artefact.group.as_deref(), Some("galaxy/community.general"));
    assert!(!galaxy().compressible(&artefact));
    assert!(galaxy().fetch_in_parts(&artefact));
    let version = plan("/galaxy/api/v3/collections/community/general/versions/10.0.0/");
    assert!(galaxy().compressible(&version));
    assert!(!galaxy().fetch_in_parts(&version));

    let wanted = get(ARTIFACT);
    let documents = galaxy().checksum_documents(&wanted, &artefact);
    let source = ChecksumDocument {
        path: format!("/galaxy{PUBLISHED}/index/community/general/versions/10.0.0/"),
        headers: Headers::new(),
        fetch: true,
    };
    assert_eq!(documents, std::slice::from_ref(&source));
    // The document's own plan is the one the client's request for it makes.
    assert_eq!(plan(&documents[0].path).key, version.key);
    let read = |body: Value| {
        galaxy().document_checksums(
            &wanted,
            &source,
            Document {
                headers: Headers::new(),
                body: Bytes::from(serde_json::to_vec(&body).unwrap()),
            },
        )
    };
    let expected = Checksum::from_hex(SHA256).unwrap();
    assert_eq!(expected.algorithm, Algorithm::Sha256);
    assert_eq!(read(version_document()), std::slice::from_ref(&expected));
    // The rewritten document, as stored, names it too.
    assert_eq!(
        read(rewritten(
            "/galaxy/api/v3/collections/community/general/versions/10.0.0/",
            &version_document()
        )),
        [expected]
    );
    // Another file's document, a digest that is not a SHA-256, another shape: nothing.
    let mut other = version_document();
    other["artifact"]["filename"] = json!("community-general-9.0.0.tar.gz");
    assert_eq!(read(other), []);
    let mut short = version_document();
    short["artifact"]["sha256"] = json!(&SHA256[..40]);
    assert_eq!(read(short), []);
    assert_eq!(read(json!({"data": []})), []);
    // Requests that are not for an artefact name no document.
    assert_eq!(
        galaxy().checksum_documents(&get("/galaxy/api/"), &version),
        []
    );
    assert_eq!(
        galaxy().checksum_documents(&request(Method::Post, BASE, ARTIFACT), &artefact),
        []
    );
}

#[test]
fn a_version_document_links_its_artefact_and_itself_through_the_cache() {
    let out = rewritten(
        "/galaxy/api/v3/collections/community/general/versions/10.0.0/",
        &version_document(),
    );
    assert_eq!(
        out["download_url"],
        format!("{BASE}/galaxy{PUBLISHED}/artifacts/community-general-10.0.0.tar.gz")
    );
    // `href`s name the same documents below the root scoped to the distribution.
    let scoped = format!("{BASE}/galaxy/api/content/published/v3{PUBLISHED_TAIL}");
    assert_eq!(
        out["href"],
        format!("{scoped}/index/community/general/versions/10.0.0/")
    );
    assert_eq!(
        out["collection"]["href"],
        format!("{scoped}/index/community/general/")
    );
    // Everything else is kept, links in the metadata among it.
    assert_eq!(out["metadata"], version_document()["metadata"]);
    assert_eq!(out["artifact"], version_document()["artifact"]);
    // The same document from the second mirror is pointed at the cache too.
    let mut mirrored = version_document();
    mirrored["download_url"] = json!(format!(
        "https://galaxy-mirror.example.org{PUBLISHED}/artifacts/community-general-10.0.0.tar.gz"
    ));
    let out = rewritten(
        "/galaxy/api/v3/collections/community/general/versions/10.0.0/",
        &mirrored,
    );
    assert_eq!(
        out["download_url"],
        format!("{BASE}/galaxy{PUBLISHED}/artifacts/community-general-10.0.0.tar.gz")
    );
}

#[test]
fn a_document_keeps_every_byte_but_its_links_and_a_default_port_is_the_servers() {
    let document = format!(
        "{{\n  \"version\" : \"10.0.0\",\n  \"size\": 2.50e3,\n  \"download_url\": \
         \"https://galaxy.ansible.com:443{PUBLISHED}/artifacts/community-general-10.0.0.tar.gz\",\n  \
         \"urls\": [\"https://galaxy.ansible.com{PUBLISHED}/\"]\n}}\n"
    );
    let out = galaxy()
        .rewrite(
            &get("/galaxy/api/v3/collections/community/general/versions/10.0.0/"),
            Document {
                headers: Headers::new(),
                body: Bytes::from(document),
            },
        )
        .unwrap();
    assert_eq!(
        String::from_utf8(out.body.to_vec()).unwrap(),
        format!(
            "{{\n  \"version\" : \"10.0.0\",\n  \"size\": 2.50e3,\n  \"download_url\": \
             \"{BASE}/galaxy{PUBLISHED}/artifacts/community-general-10.0.0.tar.gz\",\n  \
             \"urls\": [\"https://galaxy.ansible.com{PUBLISHED}/\"]\n}}\n"
        )
    );
}

#[test]
fn paging_links_on_the_servers_host_are_pointed_at_the_cache() {
    let page = json!({
        "meta": {"count": 251},
        "links": {
            "first": format!("{PUBLISHED}/index/community/general/versions/?limit=2&offset=0"),
            "previous": null,
            "next": format!("{PUBLISHED}/index/community/general/versions/?limit=2&offset=2"),
            "last": format!("https://galaxy.ansible.com{PUBLISHED}/index/community/general/versions/?limit=2&offset=249")
        },
        "data": [{
            "version": "14.1.0",
            "href": format!("{PUBLISHED}/index/community/general/versions/14.1.0/"),
            "created_at": "2026-11-30T18:27:03.854189Z",
            "requires_ansible": ">=2.19.0",
            "marks": []
        }, {
            "version": "13.5.2",
            "href": "https://elsewhere.example.org/api/v3/collections/community/general/versions/13.5.2/"
        }]
    });
    let out = rewritten(
        "/galaxy/api/v3/collections/community/general/versions/?limit=2",
        &page,
    );
    let cache = format!("{BASE}/galaxy{PUBLISHED}/index/community/general/versions/");
    assert_eq!(out["links"]["first"], format!("{cache}?limit=2&offset=0"));
    assert_eq!(out["links"]["next"], format!("{cache}?limit=2&offset=2"));
    assert_eq!(out["links"]["last"], format!("{cache}?limit=2&offset=249"));
    assert_eq!(out["links"]["previous"], Value::Null);
    assert_eq!(out["data"][0]["href"], format!("{cache}14.1.0/"));
    assert_eq!(
        out["data"][1]["href"], page["data"][1]["href"],
        "another host"
    );
    assert_eq!(out["meta"], page["meta"]);
    // A link rewritten again is left alone: it is on the cache, not the server.
    let again = galaxy()
        .rewrite(
            &get("/galaxy/api/v3/collections/community/general/versions/?limit=2"),
            Document {
                headers: Headers::new(),
                body: Bytes::from(serde_json::to_vec(&out).unwrap()),
            },
        )
        .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&again.body).unwrap(), out);
}

#[test]
fn a_document_that_is_not_json_cannot_be_rewritten() {
    let result = galaxy().rewrite(
        &get("/galaxy/api/"),
        Document {
            headers: Headers::new(),
            body: Bytes::from_static(b"<html>"),
        },
    );
    assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
}

#[test]
fn a_private_servers_distribution_and_its_artefacts() {
    let path = "/hub/api/galaxy/v3/plugin/ansible/content/rh-certified/collections/artifacts/ns_1-coll_2-1.0.0-beta.1+build.5.tar.gz";
    let artefact = plan(path);
    assert_eq!(artefact.class, Class::Immutable);
    assert_eq!(artefact.group.as_deref(), Some("hub/ns_1.coll_2"));
    assert_eq!(
        urls(&artefact),
        [
            "https://hub.example.org/api/galaxy/v3/plugin/ansible/content/rh-certified/collections/artifacts/ns_1-coll_2-1.0.0-beta.1%2Bbuild.5.tar.gz"
        ]
    );
    assert_eq!(
        galaxy().checksum_documents(&get(path), &artefact)[0].path,
        "/hub/api/galaxy/v3/plugin/ansible/content/rh-certified/collections/index/ns_1/coll_2/versions/1.0.0-beta.1+build.5/"
    );
    let out = rewritten(
        "/hub/api/galaxy/v3/collections/ns_1/coll_2/versions/1.0.0/",
        &json!({"download_url": "/api/galaxy/v3/plugin/ansible/content/rh-certified/collections/artifacts/ns_1-coll_2-1.0.0.tar.gz"}),
    );
    assert_eq!(
        out["download_url"],
        format!(
            "{BASE}/hub/api/galaxy/v3/plugin/ansible/content/rh-certified/collections/artifacts/ns_1-coll_2-1.0.0.tar.gz"
        )
    );
}

#[test]
fn an_artefacts_file_name_splits_into_its_collection_and_version() {
    assert_eq!(
        artifact_name("community-general-10.0.0.tar.gz"),
        Some(("community", "general", "10.0.0"))
    );
    assert_eq!(
        artifact_name("a-b-1.0.0-rc.1.tar.gz"),
        Some(("a", "b", "1.0.0-rc.1"))
    );
    for file in [
        "community-general-10.0.0.zip",
        "community-general.tar.gz",
        "community-general-.tar.gz",
        "community-general-v1.tar.gz",
        "-general-1.0.0.tar.gz",
        "com.munity-general-1.0.0.tar.gz",
    ] {
        assert_eq!(artifact_name(file), None, "{file}");
    }
    let segments = |path: &str| -> Vec<String> {
        path.split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(
        locate(
            &segments("api/v3/collections/community/general/versions/1.0.0"),
            true
        )
        .map(|l| l.kind),
        Some(Kind::Version)
    );
    // A version's path without its `/` is the same document; an artefact's with one is outside.
    assert_eq!(
        locate(
            &segments("api/v3/collections/community/general/versions/1.0.0"),
            false
        )
        .map(|l| l.kind),
        Some(Kind::Version)
    );
    assert!(
        locate(
            &segments(
                "api/v3/plugin/ansible/content/published/collections/artifacts/a-b-1.0.0.tar.gz"
            ),
            true
        )
        .is_none()
    );
}

#[test]
fn roles_other_apis_and_writes_are_refused_without_a_plan() {
    for path in [
        "/galaxy/",
        "/galaxy/api/v1/",
        "/galaxy/api/v1/roles/",
        "/galaxy/api/v1/roles/?owner__username=geerlingguy&name=docker",
        "/galaxy/api/v2/collections/community/general/",
        "/galaxy/api/v3/",
        "/galaxy/api/v3/namespaces/",
        "/galaxy/api/v3/plugin/ansible/search/collection-versions/",
        "/galaxy/api/v3/artifacts/collections/",
        "/galaxy/api/v3/collections/community/general/versions/1.0.0/docs-blob/",
        "/galaxy/api/v3/collections/community/gen-eral/",
        "/galaxy/api/v3/collections/community/general/versions/latest/",
        "/galaxy/api/v3/plugin/ansible/content/published/collections/artifacts/notes.txt",
        "/galaxy/download/community-general-10.0.0.tar.gz",
        "/galaxy/api/a/b/c/d/e/",
        "/other/api/",
    ] {
        let result = galaxy().classify(&get(path));
        assert!(matches!(result, Err(Error::NotFound)), "{path}: {result:?}");
    }
    for method in [Method::Post, Method::Put] {
        let result = galaxy().classify(&request(method, BASE, "/galaxy/api/"));
        assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
    }
    assert!(matches!(
        galaxy().classify(&get("/galaxy/api/v3/collections/%2e%2e/x/")),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn a_proxy_request_is_matched_by_the_upstreams_path() {
    let proxied = request(
        Method::Get,
        "https://galaxy.ansible.com",
        ARTIFACT.trim_start_matches("/galaxy"),
    );
    let artefact = galaxy().classify(&proxied).unwrap();
    assert_eq!(artefact.key.as_str(), ARTIFACT);
    let version = request(
        Method::Get,
        "https://galaxy.ansible.com",
        "/api/v3/collections/community/general/versions/10.0.0/",
    );
    let document = Document {
        headers: Headers::new(),
        body: Bytes::from(serde_json::to_vec(&version_document()).unwrap()),
    };
    let out: Value =
        serde_json::from_slice(&galaxy().rewrite(&version, document).unwrap().body).unwrap();
    assert_eq!(out["download_url"], version_document()["download_url"]);
}

#[test]
fn galaxy_ansible_coms_artefacts_may_be_redirected_to_its_storage() {
    let upstream = |url: &str| UpstreamRequest {
        method: Method::Get,
        url: url.to_owned(),
        headers: Headers::new(),
    };
    assert_eq!(
        galaxy().redirect_hosts(&upstream(&format!(
            "https://galaxy.ansible.com{PUBLISHED}/artifacts/a-b-1.0.0.tar.gz"
        ))),
        ["ansible-galaxy-ng.s3.dualstack.us-east-1.amazonaws.com"]
    );
    assert_eq!(
        galaxy().redirect_hosts(&upstream("https://hub.example.org/api/galaxy/")),
        [""; 0]
    );
    assert_eq!(
        galaxy().redirect_hosts(&upstream("https://galaxy.ansible.com.example.org/api/")),
        [""; 0]
    );
}

#[test]
fn the_description_names_each_servers_url() {
    let base = ClientBase::new("https", "cache.example.org", "/prefix");
    let description = galaxy().describe(&base);
    assert_eq!(description.reference, "ecosystems/galaxy");
    let settings: Vec<String> = description
        .clients
        .iter()
        .map(|client| client.setting.clone())
        .collect();
    assert!(settings.contains(
        &"ansible-galaxy collection install --server https://cache.example.org/prefix/galaxy/ community.general"
            .to_owned()
    ));
    assert!(
        settings
            .contains(&"ANSIBLE_GALAXY_SERVER=https://cache.example.org/prefix/hub/".to_owned())
    );
    assert_eq!(galaxy().negative_ttl(), Duration::from_mins(1));
}

const VERSIONS: &str = "/galaxy/api/v3/collections/community/general/versions/?limit=100";
const VERSION: &str = "/galaxy/api/v3/collections/community/general/versions/10.0.0/";

/// A page of a collection's versions as galaxy.ansible.com writes it.
fn page() -> Vec<u8> {
    br#"{"meta":{"count":3},"links":{"first":"/api/v3/plugin/ansible/content/published/collections/index/community/general/versions/?limit=100&offset=0","previous":null,"next":null,"last":"/api/v3/plugin/ansible/content/published/collections/index/community/general/versions/?limit=100&offset=0"},"data":[{"version":"11.0.0","href":"/api/content/published/v3/plugin/ansible/content/published/collections/index/community/general/versions/11.0.0/","created_at":"2026-12-04T18:27:03.854189Z","updated_at":"2026-12-04T18:27:04.186898Z","requires_ansible":">=2.17.0","marks":[]},{"version":"10.0.0","href":"/api/content/published/v3/plugin/ansible/content/published/collections/index/community/general/versions/10.0.0/","created_at":"2024-11-04T18:54:05.403615Z","updated_at":"2024-11-04T18:54:05.403615Z","requires_ansible":">=2.15.0","marks":[]},{"version":"9.0.0","href":"/api/content/published/v3/plugin/ansible/content/published/collections/index/community/general/versions/9.0.0/","requires_ansible":">=2.14.0","marks":[]}]}"#.to_vec()
}

fn document(body: impl Into<Bytes>) -> Document {
    Document {
        headers: Headers::new(),
        body: body.into(),
    }
}

fn at(text: &str) -> Released {
    Released::At(cachedaddy_api::rfc3339(text).unwrap())
}

#[test]
fn a_collections_versions_and_artefacts_are_what_a_minimum_release_age_judges() {
    let aged = |target: &str| galaxy().aged(&get(target), &plan(target));
    let listing = Some(Aged::Listing(Listing {
        package: "community.general".to_owned(),
        source: None,
        view: String::new(),
    }));
    for target in [
        VERSIONS,
        "/galaxy/api/v3/plugin/ansible/content/published/collections/index/community/general/versions/",
        VERSION,
        "/galaxy/api/v3/collections/Community/General/versions/10.0.0/",
    ] {
        assert_eq!(aged(target), listing, "{target}");
    }
    // An artefact is dated by its version's document, read through the cache.
    assert_eq!(
        aged(ARTIFACT),
        Some(Aged::Artefact(Artefact {
            package: "community.general".to_owned(),
            version: "10.0.0".to_owned(),
            released: None,
            listing: Source::path(format!(
                "/galaxy{PUBLISHED}/index/community/general/versions/10.0.0/"
            )),
        }))
    );
    assert_eq!(
        galaxy().artefact_version(&get(ARTIFACT), &plan(ARTIFACT)),
        Some(("community.general".to_owned(), "10.0.0".to_owned()))
    );
    // The API root, a collection and the list of collections name no version.
    for target in [
        "/galaxy/api/",
        "/galaxy/api/v3/collections/",
        "/galaxy/api/v3/collections/community/general/",
    ] {
        assert_eq!(aged(target), None, "{target}");
    }
    assert_eq!(
        galaxy().aged(&request(Method::Post, BASE, ARTIFACT), &plan(ARTIFACT)),
        None
    );
    assert_eq!(
        galaxy().package_name("Community.General"),
        "community.general"
    );
}

#[test]
fn each_version_is_dated_by_its_created_at() {
    let times = |target: &str, body: Vec<u8>| {
        galaxy()
            .release_times(&get(target), &document(body), &[], SystemTime::UNIX_EPOCH)
            .map(|releases| releases.versions)
    };
    // A version without a time it can read is held.
    let page_versions = vec![
        ("11.0.0".to_owned(), at("2026-12-04T18:27:03.854189Z")),
        ("10.0.0".to_owned(), at("2024-11-04T18:54:05.403615Z")),
        ("9.0.0".to_owned(), Released::Unknown),
    ];
    assert_eq!(times(VERSIONS, page()).unwrap(), page_versions);
    // An older server's `results` reads the same.
    let results = String::from_utf8(page())
        .unwrap()
        .replace("\"data\"", "\"results\"");
    assert_eq!(
        times(VERSIONS, results.into_bytes()).unwrap(),
        page_versions
    );
    let version = serde_json::to_vec(&version_document()).unwrap();
    let dated = vec![("10.0.0".to_owned(), at("2024-11-04T18:54:05.403615Z"))];
    assert_eq!(times(VERSION, version.clone()).unwrap(), dated);
    // The document an artefact is dated by, asked for as the artefact's listing.
    assert_eq!(times(ARTIFACT, version).unwrap(), dated);
    let mut unreadable = version_document();
    unreadable["created_at"] = json!("yesterday");
    assert_eq!(
        times(VERSION, serde_json::to_vec(&unreadable).unwrap()).unwrap(),
        [("10.0.0".to_owned(), Released::Unknown)]
    );
    for body in [&b"<html>"[..], b"{\"data\": {}}", b"{\"data\": [1]}"] {
        assert!(
            matches!(times(VERSIONS, body.to_vec()), Err(Error::Invalid(_))),
            "{}",
            String::from_utf8_lossy(body)
        );
    }
}

#[test]
fn a_page_is_served_without_its_held_versions_and_a_held_version_is_refused() {
    let withhold = |target: &str, body: Vec<u8>, held: &[&str]| {
        let held: Vec<String> = held.iter().map(|&v| v.to_owned()).collect();
        galaxy()
            .withhold(&get(target), document(body), &[], &held)
            .map(|document| document.body)
    };
    let out = withhold(VERSIONS, page(), &["11.0.0"]).unwrap();
    let mut expected: Value = serde_json::from_slice(&page()).unwrap();
    expected["data"].as_array_mut().unwrap().remove(0);
    assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), expected);
    // Every other byte as the server wrote it.
    let text = String::from_utf8(page()).unwrap();
    let start = text.find("{\"version\":\"11.0.0\"").unwrap();
    let end = text.find("{\"version\":\"10.0.0\"").unwrap();
    assert_eq!(
        out,
        format!("{}{}", &text[..start], &text[end..]).into_bytes()
    );
    // A page left with no version is served empty: the next page is still read.
    let out = withhold(VERSIONS, page(), &["11.0.0", "10.0.0", "9.0.0"]).unwrap();
    let out: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(out["data"], json!([]));
    assert_eq!(out["links"], expected["links"]);
    assert_eq!(withhold(VERSIONS, page(), &[]).unwrap(), page());
    // A held version's own document is refused; another's is served as it is.
    let version = serde_json::to_vec(&version_document()).unwrap();
    assert!(matches!(
        withhold(VERSION, version.clone(), &["10.0.0"]),
        Err(Error::NotFound)
    ));
    assert_eq!(
        withhold(VERSION, version.clone(), &["11.0.0"]).unwrap(),
        version
    );
    assert_eq!(galaxy().withheld_status(&get(ARTIFACT)), 404);
}
