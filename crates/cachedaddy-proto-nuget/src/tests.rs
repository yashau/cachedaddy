//! `classify` and `rewrite`, on documents in the shapes nuget.org serves them (2026-12-04):
//! its service index (search on other hosts below `nuget.org`, publishing on `www.nuget.org`),
//! a registration index with its pages inlined, one whose pages are linked, a page, a leaf, and
//! the vulnerability index. Written for the tests, shortened.

use std::time::Duration;

use cachedaddy_api::{
    Algorithm, Bytes, Checksum, Class, Document, Error, Headers, Method, Plan, Protocol as _,
    Request, UpstreamRequest,
};

use crate::{Nuget, NugetConfig};

const BASE: &str = "https://cache.example.org/nuget";

fn cache(text: &str) -> Nuget {
    Nuget::new(toml::from_str::<NugetConfig>(text).unwrap())
}

fn request(method: Method, target: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    Request {
        method,
        path: path.to_owned(),
        query,
        headers: Headers::new(),
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn get(nuget: &Nuget, target: &str) -> Result<Plan, Error> {
    nuget.classify(&request(Method::Get, target))
}

fn rewrite(nuget: &Nuget, target: &str, body: &str) -> Result<String, Error> {
    let mut headers = Headers::new();
    headers.append("content-type", "application/json");
    let document = nuget.rewrite(
        &request(Method::Get, target),
        Document {
            headers,
            body: Bytes::copy_from_slice(body.as_bytes()),
        },
    )?;
    assert_eq!(
        document.headers.get("content-type"),
        Some("application/json")
    );
    Ok(String::from_utf8(document.body.to_vec()).unwrap())
}

/// The target below the cache's prefix a link names.
fn target(link: &str) -> &str {
    link.strip_prefix(BASE)
        .unwrap_or_else(|| panic!("{link} does not name the cache"))
}

const SERVICE_INDEX: &str = r#"{
  "version": "3.0.0",
  "resources": [
    {
      "@id": "https://azuresearch-usnc.nuget.org/query",
      "@type": "SearchQueryService",
      "comment": "Query endpoint of NuGet Search service (primary)"
    },
    {
      "@id": "https://azuresearch-ussc.nuget.org/autocomplete",
      "@type": "SearchAutocompleteService/3.5.0"
    },
    {
      "@type": "RegistrationsBaseUrl/3.6.0",
      "@id": "https://api.nuget.org/v3/registration5-gz-semver2/"
    },
    {
      "@id": "https://api.nuget.org/v3/registration5-gz-semver2/",
      "@type": "RegistrationsBaseUrl/Versioned",
      "clientVersion": "4.3.0-alpha"
    },
    {
      "@id": "https://api.nuget.org/v3-flatcontainer/",
      "@type": "PackageBaseAddress/3.0.0"
    },
    {
      "@id": "https://www.nuget.org/api/v2/package",
      "@type": "PackagePublish/2.0.0"
    },
    {
      "@id": "https://www.nuget.org/api/v2/symbolpackage",
      "@type": "SymbolPackagePublish/4.9.0"
    },
    {
      "@id": "https://www.nuget.org/packages/{id}/{version}/ReportAbuse",
      "@type": "ReportAbuseUriTemplate/3.0.0-rc"
    },
    {
      "@id": "https://api.nuget.org/v3-index/repository-signatures/5.0.0/index.json",
      "@type": "RepositorySignatures/5.0.0"
    },
    {
      "@id": "https://api.nuget.org/v3/vulnerabilities/index.json",
      "@type": "VulnerabilityInfo/6.7.0"
    },
    {
      "@id": "https://api.nuget.org/v3/catalog0/index.json",
      "@type": "Catalog/3.0.0"
    },
    {
      "@id": "https://api.nuget.org/v3-flatcontainer/{lower_id}/{lower_version}/readme",
      "@type": "ReadmeUriTemplate/6.13.0"
    },
    {
      "@id": "https://search.example.net/query",
      "@type": "SearchQueryService/3.0.0-rc"
    },
    { "@id": "https://api.nuget.org/v3/odd/", "@type": ["RegistrationsBaseUrl"] },
    { "@type": "PackageBaseAddress/3.0.0" }
  ],
  "@context": { "@vocab": "http://schema.nuget.org/services#" }
}"#;

#[test]
fn the_service_index_names_the_cache_for_every_resource_a_client_fetches() {
    let nuget = cache("");
    let out = rewrite(&nuget, "/v3/index.json", SERVICE_INDEX).unwrap();
    let expected = SERVICE_INDEX
        .replace(
            "\"https://azuresearch-usnc.nuget.org/query\"",
            &format!("\"{BASE}/search/https/azuresearch-usnc.nuget.org/query\""),
        )
        .replace(
            "\"https://azuresearch-ussc.nuget.org/autocomplete\"",
            &format!("\"{BASE}/search/https/azuresearch-ussc.nuget.org/autocomplete\""),
        )
        .replace(
            "\"https://api.nuget.org/v3/registration5-gz-semver2/\"",
            &format!("\"{BASE}/registration/https/api.nuget.org/v3/registration5-gz-semver2/\""),
        )
        .replace(
            "\"https://api.nuget.org/v3-flatcontainer/\"",
            &format!("\"{BASE}/flat/https/api.nuget.org/v3-flatcontainer/\""),
        )
        .replace(
            "\"https://www.nuget.org/api/v2/package\"",
            &format!("\"{BASE}/publish\""),
        )
        .replace(
            "\"https://www.nuget.org/api/v2/symbolpackage\"",
            &format!("\"{BASE}/publish\""),
        )
        .replace(
            "\"https://api.nuget.org/v3-index/repository-signatures/5.0.0/index.json\"",
            &format!(
                "\"{BASE}/data/https/api.nuget.org/v3-index/repository-signatures/5.0.0/index.json\""
            ),
        )
        .replace(
            "\"https://api.nuget.org/v3/vulnerabilities/index.json\"",
            &format!("\"{BASE}/vulnerabilities/https/api.nuget.org/v3/vulnerabilities/index.json\""),
        )
        .replace(
            "\"https://api.nuget.org/v3-flatcontainer/{lower_id}/{lower_version}/readme\"",
            &format!(
                "\"{BASE}/flat/https/api.nuget.org/v3-flatcontainer/{{lower_id}}/{{lower_version}}/readme\""
            ),
        );
    // The catalog, a web page's template, a host the cache does not fetch from, a type that is
    // not a string and a resource without an `@id` stay as the feed wrote them, and so does
    // every other byte.
    assert_eq!(out, expected);
    assert!(out.contains("\"https://api.nuget.org/v3/catalog0/index.json\""));
    assert!(out.contains("\"https://www.nuget.org/packages/{id}/{version}/ReportAbuse\""));
    assert!(out.contains("\"https://search.example.net/query\""));
    assert!(out.contains("\"https://api.nuget.org/v3/odd/\""));

    // Another feed: its own host only.
    let private = cache("upstream = 'https://feed.example.org/nuget/v3/index.json'");
    let out = rewrite(&private, "/v3/index.json", SERVICE_INDEX).unwrap();
    assert!(
        out.contains("\"https://azuresearch-usnc.nuget.org/query\""),
        "{out}"
    );
    assert!(
        out.contains("\"https://api.nuget.org/v3-flatcontainer/\""),
        "{out}"
    );
    assert!(out.contains(&format!("\"{BASE}/publish\"")), "{out}");

    for bad in ["{", "[]", r#"{"resources":{}}"#, "<html>"] {
        assert!(
            matches!(
                rewrite(&nuget, "/v3/index.json", bad),
                Err(Error::Invalid(_))
            ),
            "{bad}"
        );
    }
}

#[test]
fn every_link_classifies_back_to_the_url_it_stands_for() {
    let nuget = cache("");
    for (kind, url) in [
        (
            crate::Kind::Flat,
            "https://api.nuget.org/v3-flatcontainer/serilog/index.json",
        ),
        (
            crate::Kind::Registration,
            "https://api.nuget.org/v3/registration5-gz-semver2/serilog/index.json",
        ),
        (
            crate::Kind::Search,
            "https://azuresearch-usnc.nuget.org/query",
        ),
        (
            crate::Kind::Vulnerabilities,
            "https://api.nuget.org/v3/vulnerabilities/index.json",
        ),
        (
            crate::Kind::Data,
            "https://api.nuget.org/v3-vulnerabilities/2026.12.03.23.44.28/vulnerability.base.json",
        ),
    ] {
        let link = nuget.link(BASE, kind, url).unwrap();
        let plan = get(&nuget, target(&link)).unwrap();
        assert_eq!(plan.upstreams[0].url, url, "{link}");
    }
    // A host the feed does not use is never linked.
    assert_eq!(
        nuget.link(BASE, crate::Kind::Flat, "https://evil.example/x/index.json"),
        None
    );
}

#[test]
fn the_service_index_is_fetched_from_the_configured_feed() {
    let nuget = cache("");
    let plan = get(&nuget, "/v3/index.json").unwrap();
    assert_eq!(plan.key.as_str(), "/v3/index.json");
    assert_eq!(
        plan.class,
        Class::Mutable {
            ttl: Duration::from_hours(1)
        }
    );
    assert!(plan.rewrite);
    assert_eq!(plan.upstreams[0].url, "https://api.nuget.org/v3/index.json");
    assert_eq!(plan.upstreams[0].method, Method::Get);
    assert!(nuget.compressible(&plan));
    let head = nuget
        .classify(&request(Method::Head, "/v3/index.json"))
        .unwrap();
    assert_eq!(head, plan);
    let private =
        cache("upstream = 'http://feed.example.org:5555/v3/index.json'\nindex_ttl = '5m'");
    let plan = get(&private, "/v3/index.json").unwrap();
    assert_eq!(
        plan.upstreams[0].url,
        "http://feed.example.org:5555/v3/index.json"
    );
    assert_eq!(
        plan.class,
        Class::Mutable {
            ttl: Duration::from_mins(5)
        }
    );
    assert!(matches!(
        get(&nuget, "/v3/index.json?x=1"),
        Err(Error::NotFound)
    ));
}

#[test]
fn the_flat_container_keeps_packages_and_refreshes_version_lists() {
    let nuget = cache("");
    let flat = "/flat/https/api.nuget.org/v3-flatcontainer";

    let versions = get(&nuget, &format!("{flat}/newtonsoft.json/index.json")).unwrap();
    assert_eq!(
        versions.class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    assert_eq!(
        versions.upstreams[0].url,
        "https://api.nuget.org/v3-flatcontainer/newtonsoft.json/index.json"
    );
    assert_eq!(versions.group.as_deref(), Some("newtonsoft.json"));
    assert!(!versions.rewrite);
    assert!(nuget.compressible(&versions));

    let package_path = format!("{flat}/newtonsoft.json/13.0.3/newtonsoft.json.13.0.3.nupkg");
    let package = get(&nuget, &package_path).unwrap();
    assert_eq!(package.class, Class::Immutable);
    assert_eq!(package.key.as_str(), package_path);
    assert_eq!(
        package.upstreams[0].url,
        "https://api.nuget.org/v3-flatcontainer/newtonsoft.json/13.0.3/newtonsoft.json.13.0.3.nupkg"
    );
    assert_eq!(package.group.as_deref(), Some("newtonsoft.json"));
    assert!(!nuget.compressible(&package));

    for file in [
        "serilog/4.3.0/serilog.nuspec",
        "serilog/4.3.0/readme",
        "polly/8.6.5-beta.1/polly.8.6.5-beta.1.nupkg",
    ] {
        let plan = get(&nuget, &format!("{flat}/{file}")).unwrap();
        assert_eq!(plan.class, Class::Immutable, "{file}");
        assert!(!plan.rewrite);
    }

    for bad in [
        format!("{flat}/serilog/4.3.0/polly.4.3.0.nupkg"),
        format!("{flat}/serilog/4.3.0/serilog.4.3.1.nupkg"),
        format!("{flat}/serilog/4.3.0/other.nuspec"),
        format!("{flat}/serilog/4.3.0/"),
        format!("{flat}/serilog/"),
        format!("{flat}/serilog/index.json?x=1"),
        format!("{flat}/../index.json"),
        "/flat/https/evil.example/v3-flatcontainer/serilog/index.json".to_owned(),
        "/flat/ftp/api.nuget.org/serilog/index.json".to_owned(),
        "/flat/https/u:p@api.nuget.org/serilog/index.json".to_owned(),
        "/flat/https".to_owned(),
        "/flat".to_owned(),
        "/other/https/api.nuget.org/v3-flatcontainer/serilog/index.json".to_owned(),
        "/".to_owned(),
        "/v3/".to_owned(),
    ] {
        assert!(matches!(get(&nuget, &bad), Err(Error::NotFound)), "{bad}");
    }
}

#[test]
fn metadata_documents_are_mutable_and_search_passes_through() {
    let nuget = cache("");
    let registration = get(
        &nuget,
        "/registration/https/api.nuget.org/v3/registration5-gz-semver2/serilog/page/0.1.6/1.2.47.json",
    )
    .unwrap();
    assert_eq!(
        registration.class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    assert!(registration.rewrite);
    assert!(nuget.compressible(&registration));

    let vulnerabilities = get(
        &nuget,
        "/vulnerabilities/https/api.nuget.org/v3/vulnerabilities/index.json",
    )
    .unwrap();
    assert!(vulnerabilities.rewrite);
    let data = get(
        &nuget,
        "/data/https/api.nuget.org/v3-vulnerabilities/2026.12.03.23.44.28/vulnerability.base.json",
    )
    .unwrap();
    assert!(!data.rewrite);
    assert!(nuget.compressible(&data));

    let search = get(
        &nuget,
        "/search/https/azuresearch-usnc.nuget.org/query?q=serilog&prerelease=false&semVerLevel=2.0.0",
    )
    .unwrap();
    assert_eq!(search.class, Class::PassThrough);
    assert_eq!(
        search.upstreams[0].url,
        "https://azuresearch-usnc.nuget.org/query?q=serilog&prerelease=false&semVerLevel=2.0.0"
    );

    for bad in [
        "/registration/https/api.nuget.org/v3/registration5-gz-semver2/serilog/",
        "/registration/https/api.nuget.org/v3/x.json?a=1",
        "/data/https/api.nuget.org/v3-flatcontainer/a/1.0.0/a.1.0.0.nupkg",
        "/search/https/evil.example/query?q=x",
        "/search/https/azuresearch-usnc.nuget.org/query?q=a#b",
    ] {
        assert!(matches!(get(&nuget, bad), Err(Error::NotFound)), "{bad}");
    }
}

#[test]
fn publishing_and_every_other_method_are_refused_with_405() {
    let nuget = cache("");
    for (method, target) in [
        (Method::Put, "/publish"),
        (Method::Put, "/publish/Serilog/4.3.0"),
        (Method::Post, "/publish/Serilog/4.3.0"),
        (Method::Get, "/publish"),
        (Method::Put, "/v3/index.json"),
        (
            Method::Put,
            "/flat/https/api.nuget.org/v3-flatcontainer/serilog/index.json",
        ),
        (Method::Post, "/nowhere"),
    ] {
        assert!(
            matches!(
                nuget.classify(&request(method, target)),
                Err(Error::Unsupported(_))
            ),
            "{method:?} {target}"
        );
    }
}

/// A registration index with one inlined page whose leaf has a catalog entry with a
/// dependency; and one linked page.
const REGISTRATION_INDEX: &str = r#"{"@id":"https://api.nuget.org/v3/registration5-gz-semver2/demo/index.json","@type":["catalog:CatalogRoot","PackageRegistration","catalog:Permalink"],"count":2,"items":[{"@id":"https://api.nuget.org/v3/registration5-gz-semver2/demo/index.json#page/1.0.0/1.0.0","@type":"catalog:CatalogPage","count":1,"items":[{"@id":"https://api.nuget.org/v3/registration5-gz-semver2/demo/1.0.0.json","@type":"Package","catalogEntry":{"@id":"https://api.nuget.org/v3/catalog0/data/2026.01.01.00.00.00/demo.1.0.0.json","@type":"PackageDetails","dependencyGroups":[{"@id":"https://api.nuget.org/v3/catalog0/data/2026.01.01.00.00.00/demo.1.0.0.json#dependencygroup","dependencies":[{"@id":"https://api.nuget.org/v3/catalog0/data/2026.01.01.00.00.00/demo.1.0.0.json#dependencygroup/other","id":"Other","range":"[1.0.0, )","registration":"https://api.nuget.org/v3/registration5-gz-semver2/other/index.json"}]}],"id":"Demo","listed":true,"packageContent":"https://api.nuget.org/v3-flatcontainer/demo/1.0.0/demo.1.0.0.nupkg","published":"2026-01-01T00:00:00+00:00","version":"1.0.0"},"packageContent":"https://api.nuget.org/v3-flatcontainer/demo/1.0.0/demo.1.0.0.nupkg","registration":"https://api.nuget.org/v3/registration5-gz-semver2/demo/index.json"}],"parent":"https://api.nuget.org/v3/registration5-gz-semver2/demo/index.json","lower":"1.0.0","upper":"1.0.0"},{"@id":"https://api.nuget.org/v3/registration5-gz-semver2/demo/page/2.0.0/3.0.0.json","@type":"catalog:CatalogPage","count":64,"lower":"2.0.0","upper":"3.0.0"}],"@context":{"@vocab":"http://schema.nuget.org/schema#","catalogEntry":{"@type":"@id"}}}"#;

/// A registration page, fetched by its link; and a leaf.
const REGISTRATION_PAGE: &str = r#"{
  "@id": "https://api.nuget.org/v3/registration5-gz-semver2/demo/page/2.0.0/3.0.0.json",
  "count": 1,
  "items": [
    {
      "@id": "https://api.nuget.org/v3/registration5-gz-semver2/demo/2.0.0.json",
      "catalogEntry": {
        "@id": "https://api.nuget.org/v3/catalog0/data/2026.02.01.00.00.00/demo.2.0.0.json",
        "packageContent": "https://api.nuget.org/v3-flatcontainer/demo/2.0.0/demo.2.0.0.nupkg",
        "published": "1900-01-01T00:00:00+00:00"
      },
      "packageContent": "https://api.nuget.org/v3-flatcontainer/demo/2.0.0/demo.2.0.0.nupkg",
      "registration": "https://api.nuget.org/v3/registration5-gz-semver2/demo/index.json"
    }
  ],
  "parent": "https://api.nuget.org/v3/registration5-gz-semver2/demo/index.json",
  "lower": "2.0.0",
  "upper": "3.0.0"
}"#;

const REGISTRATION_LEAF: &str = r#"{"@id":"https://api.nuget.org/v3/registration5-gz-semver2/demo/2.0.0.json","catalogEntry":"https://api.nuget.org/v3/catalog0/data/2026.02.01.00.00.00/demo.2.0.0.json","listed":false,"packageContent":"https://api.nuget.org/v3-flatcontainer/demo/2.0.0/demo.2.0.0.nupkg","registration":"https://api.nuget.org/v3/registration5-gz-semver2/demo/index.json"}"#;

const HIVE: &str = "https://api.nuget.org/v3/registration5-gz-semver2/";
const FLAT: &str = "https://api.nuget.org/v3-flatcontainer/";

/// The cache's links in place of the hive's and the flat container's URLs.
fn linked(text: &str) -> String {
    text.replace(
        HIVE,
        &format!("{BASE}/registration/https/api.nuget.org/v3/registration5-gz-semver2/"),
    )
    .replace(
        FLAT,
        &format!("{BASE}/flat/https/api.nuget.org/v3-flatcontainer/"),
    )
}

#[test]
fn registration_documents_link_their_pages_leaves_and_packages_to_the_cache() {
    let nuget = cache("");
    let index = "/registration/https/api.nuget.org/v3/registration5-gz-semver2/demo/index.json";
    let out = rewrite(&nuget, index, REGISTRATION_INDEX).unwrap();
    // Every hive and flat container URL but a dependency's `registration`, which is the catalog
    // entry's; the catalog's URLs and the `@context` stay.
    let dependency = "https://api.nuget.org/v3/registration5-gz-semver2/other/index.json";
    let expected = linked(REGISTRATION_INDEX).replace(&linked(dependency), dependency);
    assert_eq!(out, expected);
    assert!(out.contains(&format!(
        "\"{BASE}/registration/https/api.nuget.org/v3/registration5-gz-semver2/demo/index.json#page/1.0.0/1.0.0\""
    )));
    assert!(out.contains(
        "\"https://api.nuget.org/v3/catalog0/data/2026.01.01.00.00.00/demo.1.0.0.json\""
    ));
    // The linked page is fetched through the cache.
    let page_link = format!(
        "{BASE}/registration/https/api.nuget.org/v3/registration5-gz-semver2/demo/page/2.0.0/3.0.0.json"
    );
    assert!(out.contains(&page_link));
    let page = get(&nuget, target(&page_link)).unwrap();
    assert_eq!(
        page.upstreams[0].url,
        "https://api.nuget.org/v3/registration5-gz-semver2/demo/page/2.0.0/3.0.0.json"
    );

    let out = rewrite(&nuget, target(&page_link), REGISTRATION_PAGE).unwrap();
    assert_eq!(out, linked(REGISTRATION_PAGE));
    let leaf = "/registration/https/api.nuget.org/v3/registration5-gz-semver2/demo/2.0.0.json";
    let out = rewrite(&nuget, leaf, REGISTRATION_LEAF).unwrap();
    assert_eq!(out, linked(REGISTRATION_LEAF));
    assert!(out.contains("\"catalogEntry\":\"https://api.nuget.org/v3/catalog0/"));

    // A package link in a registration is the flat container's own link: one entry.
    let package =
        format!("{BASE}/flat/https/api.nuget.org/v3-flatcontainer/demo/2.0.0/demo.2.0.0.nupkg");
    assert!(out.contains(&package));
    assert_eq!(
        get(&nuget, target(&package)).unwrap().class,
        Class::Immutable
    );

    assert!(matches!(
        rewrite(&nuget, index, "not json"),
        Err(Error::Invalid(_))
    ));
}

const VULNERABILITY_INDEX: &str = r#"[{"@name":"base","@id":"https://api.nuget.org/v3-vulnerabilities/2026.12.03.23.44.28/vulnerability.base.json","@updated":"2026-12-03T23:44:28.7672802Z","comment":"The base data"},{"@name":"update","@id":"https://api.nuget.org/v3-vulnerabilities/2026.12.03.23.44.28/2026.12.03.23.44.28/vulnerability.update.json","@updated":"2026-12-03T23:44:28.7672802Z"}]"#;

#[test]
fn the_vulnerability_index_links_its_files_to_the_cache() {
    let nuget = cache("");
    let out = rewrite(
        &nuget,
        "/vulnerabilities/https/api.nuget.org/v3/vulnerabilities/index.json",
        VULNERABILITY_INDEX,
    )
    .unwrap();
    assert_eq!(
        out,
        VULNERABILITY_INDEX.replace(
            "https://api.nuget.org/v3-vulnerabilities/",
            &format!("{BASE}/data/https/api.nuget.org/v3-vulnerabilities/")
        )
    );
    // Only the documents with links are rewritten.
    for path in [
        "/data/https/api.nuget.org/v3-vulnerabilities/x/vulnerability.base.json",
        "/flat/https/api.nuget.org/v3-flatcontainer/demo/index.json",
    ] {
        assert!(
            matches!(rewrite(&nuget, path, "{}"), Err(Error::Invalid(_))),
            "{path}"
        );
    }
}

/// The SHA-512 of the bytes `demo`, base64, as nuget.org's storage would name it.
const DEMO_SHA512: &str =
    "JsZpzQgUrEDlModSshxKpkUNFileTuwwNWoGqRHCOYOq6+EtXaOO7r/BshO+ZQSY34QZGU1aJsfgpQrxVoU8eQ==";

#[test]
fn a_package_is_verified_by_the_sha512_its_answer_names() {
    let nuget = cache("");
    let package = get(
        &nuget,
        "/flat/https/api.nuget.org/v3-flatcontainer/demo/1.0.0/demo.1.0.0.nupkg",
    )
    .unwrap();
    let mut headers = Headers::new();
    headers.append("x-ms-meta-sha512", DEMO_SHA512);
    let checksums = nuget.answer_checksums(&package, &headers);
    assert_eq!(checksums.len(), 1);
    assert_eq!(checksums[0].algorithm, Algorithm::Sha512);
    assert_eq!(checksums[0].value.len(), 64);
    assert_eq!(&checksums[0].value[..4], &[0x26, 0xc6, 0x69, 0xcd]);

    // Not a package, no field, a field that is not a SHA-512, or verification turned off.
    let nuspec = get(
        &nuget,
        "/flat/https/api.nuget.org/v3-flatcontainer/demo/1.0.0/demo.nuspec",
    )
    .unwrap();
    assert_eq!(
        nuget.answer_checksums(&nuspec, &headers),
        Vec::<Checksum>::new()
    );
    assert_eq!(
        nuget.answer_checksums(&package, &Headers::new()),
        Vec::<Checksum>::new()
    );
    let mut short = Headers::new();
    short.append("x-ms-meta-sha512", "lNf0zOBmPGowNA/m/sgx2g==");
    assert_eq!(
        nuget.answer_checksums(&package, &short),
        Vec::<Checksum>::new()
    );
    let off = cache("verify_blob_sha512 = false");
    assert_eq!(
        off.answer_checksums(&package, &headers),
        Vec::<Checksum>::new()
    );
}

#[test]
fn the_feeds_credentials_go_to_its_own_origin_only() {
    let nuget = cache(
        "upstream = 'https://feed.example.org/nuget/v3/index.json'\nresource_hosts = ['cdn.example.net']",
    );
    let to = |url: &str| UpstreamRequest {
        method: Method::Get,
        url: url.to_owned(),
        headers: Headers::new(),
    };
    for (url, sent) in [
        ("https://feed.example.org/nuget/v3/index.json", true),
        (
            "https://feed.example.org/nuget/v3-flatcontainer/a/index.json",
            true,
        ),
        ("https://feed.example.org", true),
        ("https://cdn.example.net/a/1.0.0/a.1.0.0.nupkg", false),
        ("https://feed.example.org.evil.example/x", false),
        ("http://feed.example.org/nuget/v3/index.json", false),
    ] {
        assert_eq!(nuget.upstream_credentials(&to(url)), sent, "{url}");
    }
}

mod aged;
