use std::time::Duration;

use cachedaddy_api::{Bytes, Class, Document, Error, Headers, Method, Plan, Protocol, Request};

use crate::{Chef, ChefConfig};

const BASE: &str = "http://cache.test/chef";

/// The protocol of every test, on the public Supermarket (Miri runs these too).
fn chef() -> &'static Chef {
    static CHEF: std::sync::LazyLock<Chef> =
        std::sync::LazyLock::new(|| Chef::new(ChefConfig::default()));
    &CHEF
}

fn request(method: Method, path: &str) -> Request {
    Request {
        method,
        path: path.to_owned(),
        query: None,
        headers: Headers::new(),
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn plan(path: &str) -> Plan {
    chef()
        .classify(&request(Method::Get, path))
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn url(plan: &Plan) -> &str {
    assert_eq!(plan.upstreams.len(), 1);
    &plan.upstreams[0].url
}

const TEN_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(10),
};

const A_DAY: Class = Class::Mutable {
    ttl: Duration::from_hours(24),
};

#[test]
fn the_universe_and_a_cookbook_are_mutable_and_rewritten() {
    let universe = plan("/universe");
    assert_eq!(universe.class, TEN_MINUTES);
    assert_eq!(universe.key.as_str(), "/universe");
    assert_eq!(url(&universe), "https://supermarket.chef.io/universe");
    assert!(universe.rewrite);
    assert_eq!(universe.group, None);
    let cookbook = plan("/api/v1/cookbooks/apt");
    assert_eq!(cookbook.class, TEN_MINUTES);
    assert_eq!(cookbook.key.as_str(), "/api/v1/cookbooks/apt");
    assert_eq!(
        url(&cookbook),
        "https://supermarket.chef.io/api/v1/cookbooks/apt"
    );
    assert!(cookbook.rewrite);
    assert_eq!(cookbook.group.as_deref(), Some("apt"));
    for plan in [universe, cookbook] {
        assert!(chef().compressible(&plan));
        assert_eq!(plan.expected_digest, None);
    }
}

#[test]
fn a_version_is_one_entry_however_it_is_spelled() {
    for path in [
        "/api/v1/cookbooks/apt/versions/7.5.22",
        "/api/v1/cookbooks/apt/versions/7_5_22",
    ] {
        let version = plan(path);
        assert_eq!(version.class, A_DAY, "{path}");
        assert_eq!(
            version.key.as_str(),
            "/api/v1/cookbooks/apt/versions/7.5.22"
        );
        assert_eq!(
            url(&version),
            "https://supermarket.chef.io/api/v1/cookbooks/apt/versions/7.5.22"
        );
        assert!(version.rewrite);
        assert_eq!(version.group.as_deref(), Some("apt"));
    }
    let latest = plan("/api/v1/cookbooks/apt/versions/latest");
    assert_eq!(latest.class, TEN_MINUTES, "latest moves with each release");
    assert_eq!(latest.key.as_str(), "/api/v1/cookbooks/apt/versions/latest");
}

#[test]
fn an_archive_is_immutable_kept_as_fetched_and_never_coded() {
    for path in [
        "/api/v1/cookbooks/build-essential/versions/8.2.1/download",
        "/api/v1/cookbooks/build-essential/versions/8_2_1/download",
    ] {
        let archive = plan(path);
        assert_eq!(archive.class, Class::Immutable, "{path}");
        assert_eq!(
            archive.key.as_str(),
            "/api/v1/cookbooks/build-essential/versions/8.2.1/download"
        );
        assert_eq!(
            url(&archive),
            "https://supermarket.chef.io/api/v1/cookbooks/build-essential/versions/8.2.1/download"
        );
        assert!(!archive.rewrite);
        assert_eq!(archive.expected_digest, None);
        assert_eq!(archive.group.as_deref(), Some("build-essential"));
        assert!(!chef().compressible(&archive));
        assert_eq!(
            chef().artefact_version(&request(Method::Get, path), &archive),
            Some(("build-essential".to_owned(), "8.2.1".to_owned()))
        );
    }
    let latest = plan("/api/v1/cookbooks/apt/versions/latest/download");
    assert_eq!(latest.class, TEN_MINUTES);
    let get = request(
        Method::Get,
        "/api/v1/cookbooks/apt/versions/latest/download",
    );
    assert_eq!(chef().artefact_version(&get, &latest), None);
}

#[test]
fn the_storage_hosts_are_the_public_supermarkets_alone() {
    let archive = plan("/api/v1/cookbooks/apt/versions/1.0.0/download");
    assert_eq!(
        chef().redirect_hosts(&archive.upstreams[0]),
        ["supermarket-production-cookbooks.s3.amazonaws.com"]
    );
    let private = Chef::new(
        toml::from_str::<ChefConfig>("upstream = 'https://supermarket.example.org'").unwrap(),
    );
    let archive = private
        .classify(&request(
            Method::Get,
            "/api/v1/cookbooks/apt/versions/1.0.0/download",
        ))
        .unwrap();
    assert_eq!(
        url(&archive),
        "https://supermarket.example.org/api/v1/cookbooks/apt/versions/1.0.0/download"
    );
    assert_eq!(
        private.redirect_hosts(&archive.upstreams[0]),
        [] as [String; 0]
    );
}

#[test]
fn a_head_is_planned_as_a_get_and_a_write_is_refused() {
    let head = chef()
        .classify(&request(Method::Head, "/universe"))
        .unwrap();
    assert_eq!(head, plan("/universe"));
    for method in [Method::Post, Method::Put] {
        let refused = chef().classify(&request(method, "/api/v1/cookbooks"));
        assert!(matches!(refused, Err(Error::Unsupported(_))), "{refused:?}");
    }
}

#[test]
fn any_other_path_is_not_found() {
    for path in [
        "/",
        "/universe/",
        "/api/v1/universe",
        "/api/v1/cookbooks",
        "/api/v1/cookbooks/",
        "/api/v1/cookbooks/apt/",
        "/api/v1/cookbooks/apt/versions",
        "/api/v1/cookbooks/apt/versions/",
        "/api/v1/cookbooks/apt/versions/1.0.0/",
        "/api/v1/cookbooks/apt/versions/1.0.0/download/x",
        "/api/v1/cookbooks/apt/versions/1.0.0/other",
        "/api/v1/cookbooks/apt/versions/1..0",
        "/api/v1/cookbooks/apt/versions/1.0.0a",
        "/api/v1/cookbooks/apt/versions/12345678901.0",
        "/api/v1/cookbooks/apt/contingent",
        "/api/v1/cookbooks/../universe",
        "/api/v1/cookbooks/.hidden",
        "/api/v1/cookbooks/a%2Fb",
        "/api/v1/search",
        "/cookbooks/apt",
    ] {
        let refused = chef().classify(&request(Method::Get, path));
        assert!(
            matches!(refused, Err(Error::NotFound)),
            "{path}: {refused:?}"
        );
    }
}

fn rewrite(path: &str, body: &str) -> Result<String, Error> {
    let mut headers = Headers::new();
    headers.append("content-type", "application/json; charset=utf-8");
    let document = Document {
        headers,
        body: Bytes::from(body.to_owned()),
    };
    let done = chef().rewrite(&request(Method::Get, path), document)?;
    assert_eq!(
        done.headers.get("content-type"),
        Some("application/json; charset=utf-8")
    );
    Ok(String::from_utf8(done.body.to_vec()).unwrap())
}

#[test]
fn the_universe_points_each_version_at_the_cache() {
    // As supermarket.chef.io writes it: the default port spelled out.
    let universe = r#"{"apt":{"7.5.22":{"location_type":"opscode","location_path":"https://supermarket.chef.io:443/api/v1","download_url":"https://supermarket.chef.io:443/api/v1/cookbooks/apt/versions/7.5.22/download","dependencies":{}}},"nginx":{"1.0.0":{"location_type":"opscode","location_path":"https://supermarket.chef.io:443/api/v1","download_url":"https://supermarket.chef.io:443/api/v1/cookbooks/nginx/versions/1.0.0/download","dependencies":{"apt":">= 2.2"}}}}"#;
    assert_eq!(
        rewrite("/universe", universe).unwrap(),
        universe.replace("https://supermarket.chef.io:443", BASE)
    );
}

#[test]
fn a_cookbook_and_a_version_point_their_links_at_the_cache() {
    let cookbook = r#"{"name":"apt","latest_version":"https://supermarket.chef.io/api/v1/cookbooks/apt/versions/8.0.0","external_url":"https://github.com/sous-chefs/apt","versions":["https://supermarket.chef.io/api/v1/cookbooks/apt/versions/8.0.0","https://supermarket.chef.io/api/v1/cookbooks/apt/versions/7.7.0"],"description":"see https://supermarket.chef.io/cookbooks/apt"}"#;
    assert_eq!(
        rewrite("/api/v1/cookbooks/apt", cookbook).unwrap(),
        cookbook.replace(
            "https://supermarket.chef.io/api/v1",
            &format!("{BASE}/api/v1")
        )
    );
    let version = r#"{"license":"Apache-2.0","tarball_file_size":24561,"version":"7.5.22","cookbook":"https://supermarket.chef.io/api/v1/cookbooks/apt","file":"https://supermarket.chef.io/api/v1/cookbooks/apt/versions/7.5.22/download","supports":{"debian":">= 0.0.0"}}"#;
    let done = rewrite("/api/v1/cookbooks/apt/versions/7_5_22", version).unwrap();
    assert_eq!(
        done,
        version.replace(
            "https://supermarket.chef.io/api/v1",
            &format!("{BASE}/api/v1")
        )
    );
}

#[test]
fn a_document_that_is_not_json_or_an_archive_is_not_rewritten() {
    let refused = rewrite("/universe", "<html>busy</html>");
    assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
    let refused = rewrite("/api/v1/cookbooks/apt/versions/1.0.0/download", "{}");
    assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
}

#[test]
fn the_description_names_each_client_setting() {
    let base = cachedaddy_api::ClientBase::new("https", "cache.example.org", "/chef");
    let description = chef().describe(&base);
    let settings: Vec<_> = description
        .clients
        .iter()
        .map(|client| client.setting.as_str())
        .collect();
    assert_eq!(
        settings,
        [
            "source \"https://cache.example.org/chef\"",
            "default_source :supermarket, \"https://cache.example.org/chef\"",
            "knife supermarket download <cookbook> --supermarket-site https://cache.example.org/chef",
        ]
    );
    assert_eq!(description.reference, "ecosystems/chef");
}
