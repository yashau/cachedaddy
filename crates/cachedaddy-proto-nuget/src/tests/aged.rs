//! A minimum release age and the denylist: what each request is to them, the release times read
//! from a package's registration (fetched as further documents, its linked pages too), and the
//! documents written again without the held versions.

use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Artefact, Bytes, Class, Document, Error, Headers, Listing, Method, Protocol as _,
    Released, Releases, Source, Sourced,
};

use super::{BASE, SERVICE_INDEX, cache, request, rewrite};
use crate::Nuget;

const FLAT: &str = "/flat/https/api.nuget.org/v3-flatcontainer";
const HIVE: &str = "/registration/https/api.nuget.org/v3/registration5-gz-semver2";

/// `demo`'s version list: 4.0.0 is not in its registration yet.
const VERSIONS: &str = r#"{"versions":["1.0.0","2.0.0-beta.1","2.0.0","3.0.0","4.0.0"]}"#;

/// `demo`'s registration index: one page inlined (1.0.0, an old release, and 2.0.0-Beta.1, its
/// version written with case and build metadata), one linked.
const INDEX: &str = r#"{"@id":"https://api.nuget.org/v3/registration5-gz-semver2/demo/index.json","count":2,"items":[{"@id":"https://api.nuget.org/v3/registration5-gz-semver2/demo/index.json#page/1.0.0/2.0.0-beta.1","count":2,"items":[{"@id":"https://api.nuget.org/v3/registration5-gz-semver2/demo/1.0.0.json","catalogEntry":{"id":"Demo","version":"1.0.0","published":"2020-01-01T00:00:00+00:00","listed":true},"packageContent":"https://api.nuget.org/v3-flatcontainer/demo/1.0.0/demo.1.0.0.nupkg"},{"@id":"https://api.nuget.org/v3/registration5-gz-semver2/demo/2.0.0-beta.1.json","catalogEntry":{"id":"Demo","version":"2.0.0-Beta.1+sha.5","published":"2026-12-04T10:00:00.123+00:00","listed":true},"packageContent":"https://api.nuget.org/v3-flatcontainer/demo/2.0.0-beta.1/demo.2.0.0-beta.1.nupkg"}],"parent":"https://api.nuget.org/v3/registration5-gz-semver2/demo/index.json","lower":"1.0.0","upper":"2.0.0-beta.1"},{"@id":"https://api.nuget.org/v3/registration5-gz-semver2/demo/page/2.0.0/3.0.0.json","count":2,"lower":"2.0.0","upper":"3.0.0"}]}"#;

/// The linked page: 2.0.0 unlisted (its `published` 1900, as the feed writes it), 3.0.0 new.
const PAGE: &str = r#"{"@id":"https://api.nuget.org/v3/registration5-gz-semver2/demo/page/2.0.0/3.0.0.json","count":2,"items":[{"catalogEntry":{"id":"Demo","version":"2.0.0","published":"1900-01-01T00:00:00+00:00","listed":false}},{"catalogEntry":{"id":"Demo","version":"3.0.0","published":"2026-12-05T00:00:00Z","listed":true}}],"lower":"2.0.0","upper":"3.0.0"}"#;

fn document(body: &str) -> Document {
    let mut headers = Headers::new();
    headers.append("content-type", "application/json");
    Document {
        headers,
        body: Bytes::copy_from_slice(body.as_bytes()),
    }
}

fn sourced(path: &str, body: Option<&str>) -> Sourced {
    Sourced {
        source: Source::path(path),
        document: body.map(document),
    }
}

fn aged(nuget: &Nuget, method: Method, target: &str) -> Option<Aged> {
    let request = request(method, target);
    let plan = nuget.classify(&request).unwrap();
    nuget.aged(&request, &plan)
}

/// The time the tests read release times at: fixed, as Miri cannot read the clock.
fn now() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000)
}

fn times(nuget: &Nuget, target: &str, body: &str, sources: &[Sourced]) -> Releases {
    nuget
        .release_times(
            &request(Method::Get, target),
            &document(body),
            sources,
            now(),
        )
        .unwrap()
}

fn at(seconds: u64, millis: u64) -> Released {
    Released::At(SystemTime::UNIX_EPOCH + Duration::from_millis(seconds * 1000 + millis))
}

fn withhold(nuget: &Nuget, target: &str, body: &str, held: &[&str]) -> serde_json::Value {
    let held: Vec<String> = held.iter().map(|&version| version.to_owned()).collect();
    let out = nuget
        .withhold(&request(Method::Get, target), document(body), &[], &held)
        .unwrap();
    assert_eq!(out.headers.get("content-type"), Some("application/json"));
    serde_json::from_slice(&out.body).unwrap()
}

#[test]
fn a_registration_is_planned_from_the_service_index() {
    let nuget = cache("");
    let of = request(Method::Get, "/registration-of/newtonsoft.json");
    let plan = nuget.classify(&of).unwrap();
    assert_eq!(plan.class, Class::Dependent);
    assert_eq!(plan.upstreams.len(), 0);
    assert_eq!(plan.group.as_deref(), Some("newtonsoft.json"));
    assert_eq!(nuget.dependency(&of).unwrap(), "/v3/index.json");
    // The SemVer 2.0.0 hive, from the feed's service index and from the one the cache rewrote.
    let rewritten = rewrite(&nuget, "/v3/index.json", SERVICE_INDEX).unwrap();
    for index in [SERVICE_INDEX.to_owned(), rewritten] {
        let resolved = nuget.resolve(&of, document(&index)).unwrap();
        assert_eq!(
            resolved.key.as_str(),
            format!("{HIVE}/newtonsoft.json/index.json")
        );
        assert_eq!(
            resolved.upstreams[0].url,
            "https://api.nuget.org/v3/registration5-gz-semver2/newtonsoft.json/index.json"
        );
        assert!(resolved.rewrite);
    }
    // Any hive serves, the plain one last.
    let hives = r#"{"resources":[{"@id":"https://api.nuget.org/v3/plain/","@type":"RegistrationsBaseUrl"},{"@id":"https://api.nuget.org/v3/gz/","@type":"RegistrationsBaseUrl/3.4.0"}]}"#;
    let resolved = nuget.resolve(&of, document(hives)).unwrap();
    assert_eq!(
        resolved.upstreams[0].url,
        "https://api.nuget.org/v3/gz/newtonsoft.json/index.json"
    );
    // A feed that names no hive the cache fetches from names no registration.
    for index in [
        r#"{"resources":[]}"#,
        r#"{"resources":[{"@id":"https://elsewhere.example/v3/r/","@type":"RegistrationsBaseUrl/3.6.0"}]}"#,
    ] {
        assert!(matches!(
            nuget.resolve(&of, document(index)),
            Err(Error::NotFound)
        ));
    }
    assert!(matches!(
        nuget.resolve(&of, document("<html>")),
        Err(Error::Invalid(_))
    ));
    for bad in [
        "/registration-of/",
        "/registration-of/a/b",
        "/registration-of/a?x=1",
    ] {
        assert!(
            matches!(
                nuget.classify(&request(Method::Get, bad)),
                Err(Error::NotFound)
            ),
            "{bad}"
        );
    }
    // Served as the hive's index is: rewritten.
    assert_eq!(
        rewrite(&nuget, "/registration-of/demo", INDEX).unwrap(),
        rewrite(&nuget, &format!("{HIVE}/demo/index.json"), INDEX).unwrap()
    );
}

#[test]
fn version_lists_and_registrations_are_listings_and_files_artefacts() {
    let nuget = cache("");
    let listing = |package: &str| {
        Some(Aged::Listing(Listing {
            package: package.to_owned(),
            source: None,
            view: String::new(),
        }))
    };
    for method in [Method::Get, Method::Head] {
        assert_eq!(
            aged(
                &nuget,
                method,
                &format!("{FLAT}/newtonsoft.json/index.json")
            ),
            listing("newtonsoft.json")
        );
    }
    let artefact = Some(Aged::Artefact(Artefact {
        package: "newtonsoft.json".to_owned(),
        version: "13.0.3".to_owned(),
        released: None,
        listing: Source::path(format!("{FLAT}/newtonsoft.json/index.json")),
    }));
    for file in [
        "newtonsoft.json.13.0.3.nupkg",
        "newtonsoft.json.nuspec",
        "readme",
    ] {
        let target = format!("{FLAT}/newtonsoft.json/13.0.3/{file}");
        assert_eq!(aged(&nuget, Method::Get, &target), artefact, "{file}");
    }
    for target in [
        format!("{HIVE}/demo/index.json"),
        format!("{HIVE}/demo/page/2.0.0/3.0.0.json"),
        "/registration-of/demo".to_owned(),
    ] {
        assert_eq!(
            aged(&nuget, Method::Get, &target),
            listing("demo"),
            "{target}"
        );
    }
    for target in [
        format!("{HIVE}/demo/2.0.0.json"),
        "/v3/index.json".to_owned(),
        "/search/https/azuresearch-usnc.nuget.org/query?q=demo".to_owned(),
        "/vulnerabilities/https/api.nuget.org/v3/vulnerabilities/index.json".to_owned(),
    ] {
        assert_eq!(aged(&nuget, Method::Get, &target), None, "{target}");
    }

    // The denylist's names: IDs without case, versions in their normal form.
    let package = request(
        Method::Get,
        &format!("{FLAT}/newtonsoft.json/13.0.3/newtonsoft.json.13.0.3.nupkg"),
    );
    let plan = nuget.classify(&package).unwrap();
    assert_eq!(
        nuget.artefact_version(&package, &plan),
        Some(("newtonsoft.json".to_owned(), "13.0.3".to_owned()))
    );
    assert_eq!(nuget.package_name("Newtonsoft.Json"), "newtonsoft.json");
    assert_eq!(nuget.version_name("13.0.3.0"), "13.0.3");
    assert_eq!(nuget.version_name("2.0.0-Beta.1+sha.5"), "2.0.0-beta.1");
}

#[test]
fn a_version_list_is_dated_by_its_registration_and_its_linked_pages() {
    let nuget = cache("");
    let list = format!("{FLAT}/demo/index.json");
    let page = format!("{HIVE}/demo/page/2.0.0/3.0.0.json");
    // First the registration, through the service index.
    assert_eq!(
        times(&nuget, &list, VERSIONS, &[]),
        Releases {
            versions: Vec::new(),
            more: vec![Source::path("/registration-of/demo")],
        }
    );
    // Then the page it links, as the feed wrote it or as the cache rewrote it.
    let rewritten = rewrite(&nuget, "/registration-of/demo", INDEX).unwrap();
    assert!(rewritten.contains(BASE));
    for index in [INDEX.to_owned(), rewritten] {
        assert_eq!(
            times(
                &nuget,
                &list,
                VERSIONS,
                &[sourced("/registration-of/demo", Some(&index))]
            )
            .more,
            [Source::path(page.clone())]
        );
    }
    let sources = [
        sourced("/registration-of/demo", Some(INDEX)),
        sourced(&page, Some(PAGE)),
    ];
    let dated = times(&nuget, &list, VERSIONS, &sources);
    assert_eq!(dated.more, Vec::<Source>::new());
    assert_eq!(
        dated.versions,
        [
            ("1.0.0".to_owned(), at(1_577_836_800, 0)),
            ("2.0.0-beta.1".to_owned(), at(1_796_378_400, 123)),
            // Unlisted: the feed's 1900 is no time.
            ("2.0.0".to_owned(), Released::Unknown),
            ("3.0.0".to_owned(), at(1_796_428_800, 0)),
            // Not in the registration yet.
            ("4.0.0".to_owned(), Released::Unknown),
        ]
    );
    // A page gone upstream dates none of its versions; no registration dates nothing.
    let gone = times(
        &nuget,
        &list,
        VERSIONS,
        &[
            sourced("/registration-of/demo", Some(INDEX)),
            sourced(&page, None),
        ],
    );
    assert_eq!(gone.versions[2], ("2.0.0".to_owned(), Released::Unknown));
    assert_eq!(gone.versions[3], ("3.0.0".to_owned(), Released::Unknown));
    let none = times(
        &nuget,
        &list,
        VERSIONS,
        &[sourced("/registration-of/demo", None)],
    );
    assert!(
        none.versions
            .iter()
            .all(|(_, released)| *released == Released::Unknown)
    );
    assert_eq!(none.versions.len(), 5);
    // A registration document is dated by its own leaves.
    let mut own = times(&nuget, &format!("{HIVE}/demo/index.json"), INDEX, &[]).versions;
    own.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        own,
        [
            ("1.0.0".to_owned(), at(1_577_836_800, 0)),
            ("2.0.0-beta.1".to_owned(), at(1_796_378_400, 123)),
        ]
    );
    // What cannot be read fails closed.
    for (target, body, sources) in [
        (list.as_str(), "<html>", Vec::new()),
        (
            list.as_str(),
            VERSIONS,
            vec![sourced("/registration-of/demo", Some("<html>"))],
        ),
        (list.as_str(), r#"{"items":[]}"#, Vec::new()),
        (page.as_str(), "<html>", Vec::new()),
    ] {
        let read = nuget.release_times(
            &request(Method::Get, target),
            &document(body),
            &sources,
            now(),
        );
        assert!(matches!(read, Err(Error::Invalid(_))), "{target} {body}");
    }
}

#[test]
fn held_versions_are_left_out_of_version_lists_and_registrations() {
    let nuget = cache("");
    let list = format!("{FLAT}/demo/index.json");
    assert_eq!(
        withhold(&nuget, &list, VERSIONS, &["2.0.0", "4.0.0"]),
        serde_json::json!({"versions": ["1.0.0", "2.0.0-beta.1", "3.0.0"]})
    );
    // Nothing held: every byte as it was.
    let kept = nuget
        .withhold(&request(Method::Get, &list), document(VERSIONS), &[], &[])
        .unwrap();
    assert_eq!(kept.body, VERSIONS.as_bytes());

    // An inlined page loses the leaf, and its count; the linked page stays.
    let index = format!("{HIVE}/demo/index.json");
    let one = withhold(&nuget, &index, INDEX, &["2.0.0-beta.1"]);
    assert_eq!(one["count"], 2);
    assert_eq!(one["items"][0]["count"], 1);
    assert_eq!(one["items"][0]["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        one["items"][0]["items"][0]["catalogEntry"]["version"],
        "1.0.0"
    );
    assert_eq!(one["items"][1]["count"], 2);
    // An inlined page left empty goes.
    let both = withhold(&nuget, &index, INDEX, &["1.0.0", "2.0.0-beta.1"]);
    assert_eq!(both["count"], 1);
    assert_eq!(both["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        both["items"][0]["@id"],
        "https://api.nuget.org/v3/registration5-gz-semver2/demo/page/2.0.0/3.0.0.json"
    );
    // A page, and the registration read through the service index.
    let page = withhold(
        &nuget,
        &format!("{HIVE}/demo/page/2.0.0/3.0.0.json"),
        PAGE,
        &["3.0.0"],
    );
    assert_eq!(page["count"], 1);
    assert_eq!(page["items"][0]["catalogEntry"]["version"], "2.0.0");
    assert_eq!(
        withhold(&nuget, "/registration-of/demo", INDEX, &["2.0.0-beta.1"]),
        one
    );
}
