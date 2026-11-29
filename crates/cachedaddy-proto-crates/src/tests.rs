//! `classify` and `rewrite`.

use std::time::Duration;

use cachedaddy_api::{
    Bytes, Class, Digest, Document, Error, Headers, Method, Plan, Protocol as _, Request,
};

use crate::{Crates, CratesConfig};

const BASE: &str = "https://crates.cache.example.org";
const SHA: &str = "fe3d3b0e5d0e4c2a6a8f2b2f1b8c5e3d9a0f7c6b5a4e3d2c1b0a9f8e7d6c5b4a";

fn crates(text: &str) -> Crates {
    Crates::new(toml::from_str::<CratesConfig>(text).unwrap())
}

fn request(method: Method, target: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut headers = Headers::new();
    // Fields cargo sends; none may shape what is fetched for everyone.
    headers.append("user-agent", "cargo/1.100.0");
    headers.append("authorization", "client-token");
    headers.append("accept", "application/json");
    Request {
        method,
        path: path.to_owned(),
        query,
        headers,
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn get(crates: &Crates, target: &str) -> Result<Plan, Error> {
    crates.classify(&request(Method::Get, target))
}

fn url(plan: &Plan) -> &str {
    assert_eq!(plan.upstreams.len(), 1);
    &plan.upstreams[0].url
}

const MINUTE: Class = Class::Mutable {
    ttl: Duration::from_mins(1),
};

#[test]
fn index_files_are_mutable_compressible_and_asked_as_cargo_asks() {
    let crates = crates("");
    for (path, below, name) in [
        ("/index/se/rd/serde", "se/rd/serde", "serde"),
        ("/index/3/a/abc", "3/a/abc", "abc"),
        ("/index/2/ab", "2/ab", "ab"),
        ("/index/1/a", "1/a", "a"),
        ("/index/to/ki/tokio-util", "to/ki/tokio-util", "tokio-util"),
        ("/index/_a/b_/_ab_", "_a/b_/_ab_", "_ab_"),
        // The same file at the root.
        ("/se/rd/serde", "se/rd/serde", "serde"),
        ("/1/a?x=1", "1/a", "a"),
    ] {
        let plan = get(&crates, path).unwrap();
        assert_eq!(plan.key.as_str(), format!("/index/{below}"), "{path}");
        assert_eq!(plan.class, MINUTE);
        assert_eq!(url(&plan), format!("https://index.crates.io/{below}"));
        assert_eq!(plan.group.as_deref(), Some(name));
        assert!(!plan.rewrite);
        assert_eq!(plan.expected_digest, None);
        assert!(crates.compressible(&plan));
        let headers = &plan.upstreams[0].headers;
        assert_eq!(headers.get("accept"), Some("text/plain"));
        assert_eq!(headers.get("cargo-protocol"), Some("version=1"));
        assert_eq!(headers.get("authorization"), None);
        assert_eq!(headers.get("user-agent"), None);
        // HEAD is the same entry.
        let head = crates.classify(&request(Method::Head, path)).unwrap();
        assert_eq!(head, plan);
    }
}

#[test]
fn a_path_that_is_no_index_file_is_404() {
    let crates = crates("");
    for path in [
        "/",
        "/index",
        "/index/",
        "/index/se/rd",
        "/index/se/rd/",
        "/index/se/rd/sermon",
        "/index/se/serde",
        "/index/3/b/abc",
        "/index/3/abc",
        "/index/1/ab",
        "/index/2/a",
        "/index/ab/cd/abcd/x",
        "/index/se/rd/ser%64e",
        "/index/se/rd/ser.de",
        "/index/../rd/serde",
        "/indexes/se/rd/serde",
        "/index/index/se/rd/serde",
        "/index/config.json/x",
        "/config.json.bak",
        "/crates",
        "/crates/serde",
        "/crates/serde/1.0.0",
        "/crates/serde/1.0.0/serde-1.0.0.crate",
        "/crates/serde/1.0.0/download/x",
        "/crates/serde/v1.0.0/download",
        "/crates/serde/1.0.0 /download",
        "/crates/se%72de/1.0.0/download",
        "/crates/serde/1.0.0/abc/download",
        "/crates/serde/1.0.0/ZZ3d3b0e5d0e4c2a6a8f2b2f1b8c5e3d9a0f7c6b5a4e3d2c1b0a9f8e7d6c5b4a/download",
        "/me",
    ] {
        assert!(
            matches!(get(&crates, path), Err(Error::NotFound)),
            "{path}: {:?}",
            get(&crates, path)
        );
    }
}

#[test]
fn config_json_is_mutable_rewritten_at_both_places_as_one_entry() {
    let crates = crates("");
    for path in ["/index/config.json", "/config.json"] {
        let plan = get(&crates, path).unwrap();
        assert_eq!(plan.key.as_str(), "/index/config.json");
        assert_eq!(plan.class, MINUTE);
        assert!(plan.rewrite);
        assert_eq!(url(&plan), "https://index.crates.io/config.json");
        assert!(crates.compressible(&plan));
    }
}

fn config_document(body: &str) -> Document {
    let mut headers = Headers::new();
    headers.append("content-type", "application/octet-stream");
    headers.append("last-modified", "Tue, 12 Mar 2024 07:31:15 GMT");
    Document {
        headers,
        body: Bytes::from(body.to_owned()),
    }
}

fn rewritten(crates: &Crates, base: &str, body: &str) -> (serde_json::Value, Headers) {
    let mut request = request(Method::Get, "/index/config.json");
    request.base_url = base.to_owned();
    let document = crates.rewrite(&request, config_document(body)).unwrap();
    (
        serde_json::from_slice(&document.body).unwrap(),
        document.headers,
    )
}

#[test]
fn config_json_names_the_cache_through_the_alias_used_with_the_checksum_in_dl() {
    let crates = crates("");
    let upstream = r#"{
  "dl": "https://static.crates.io/crates",
  "api": "https://crates.io"
}"#;
    let (config, headers) = rewritten(&crates, BASE, upstream);
    assert_eq!(
        config,
        serde_json::json!({
            "dl": "https://crates.cache.example.org/crates/{crate}/{version}/{sha256-checksum}/download",
            "api": "https://crates.cache.example.org",
        })
    );
    assert_eq!(headers.get("content-type"), Some("application/json"));
    assert_eq!(
        headers.get("last-modified"),
        Some("Tue, 12 Mar 2024 07:31:15 GMT")
    );
    let (old, _) = rewritten(&crates, "http://old.example.org:8080/crates", upstream);
    assert_eq!(
        old["dl"],
        "http://old.example.org:8080/crates/crates/{crate}/{version}/{sha256-checksum}/download"
    );
    assert_eq!(old["api"], "http://old.example.org:8080/crates");
}

#[test]
fn config_json_keeps_other_keys_and_the_cache_decides_api_and_auth() {
    let upstream = r#"{"dl":"https://r.example.org/dl","auth-required":true,"future":[1]}"#;
    // An index with no API configured: no `api`, whatever upstream says.
    let private =
        crates("index = 'https://r.example.org/index'\ndownload = 'https://r.example.org/dl'");
    let (config, _) = rewritten(&private, BASE, upstream);
    assert_eq!(config.get("api"), None);
    assert_eq!(config.get("auth-required"), None);
    assert_eq!(config["future"], serde_json::json!([1]));
    let (config, _) = rewritten(&crates("auth_required = true"), BASE, upstream);
    assert_eq!(config["auth-required"], true);
    assert_eq!(config["api"], BASE);
    let (config, _) = rewritten(
        &crates("online = 'refuse'"),
        BASE,
        r#"{"dl":"x","api":"https://crates.io"}"#,
    );
    assert_eq!(config.get("api"), None);
}

#[test]
fn a_config_json_that_is_no_object_with_a_dl_is_refused() {
    let crates = crates("");
    let request = request(Method::Get, "/index/config.json");
    for body in ["", "[]", "{}", r#"{"dl":1}"#, "not json", r#"{"dl":"x""#] {
        assert!(
            matches!(
                crates.rewrite(&request, config_document(body)),
                Err(Error::Invalid(_))
            ),
            "{body:?}"
        );
    }
    let index = self::request(Method::Get, "/index/se/rd/serde");
    assert!(crates.rewrite(&index, config_document("{}")).is_err());
}

#[test]
fn a_crate_named_with_its_checksum_is_immutable_and_verified() {
    let crates = crates("");
    let path = format!("/crates/Inflector/0.11.4/{SHA}/download");
    let plan = get(&crates, &path).unwrap();
    assert_eq!(plan.key.as_str(), format!("/crates/Inflector/0.11.4/{SHA}"));
    assert_eq!(plan.class, Class::Immutable);
    assert_eq!(
        url(&plan),
        "https://static.crates.io/crates/Inflector/0.11.4/download"
    );
    assert_eq!(plan.expected_digest, Some(SHA.parse::<Digest>().unwrap()));
    assert_eq!(plan.group.as_deref(), Some("inflector"));
    assert!(!crates.compressible(&plan));
    assert!(plan.upstreams[0].headers.iter().next().is_none());
    // An uppercase checksum is the same digest.
    let upper = get(
        &crates,
        &format!("/crates/Inflector/0.11.4/{}/download", SHA.to_uppercase()),
    )
    .unwrap();
    assert_eq!(upper, plan);
    // cargo's default shape, without the checksum: an entry of its own (the same blob, by
    // content), unverified by the cache.
    let bare = get(&crates, "/crates/Inflector/0.11.4/download").unwrap();
    assert_eq!(bare.key.as_str(), "/crates/Inflector/0.11.4");
    assert_eq!(bare.expected_digest, None);
    assert_eq!(url(&bare), url(&plan));
}

#[test]
fn build_metadata_is_one_entry_whether_its_plus_is_encoded() {
    let crates = crates("");
    let plain = get(&crates, "/crates/libgit2-sys/0.14.2+1.5.1/download").unwrap();
    let encoded = get(&crates, "/crates/libgit2-sys/0.14.2%2B1.5.1/download").unwrap();
    assert_eq!(plain, encoded);
    assert_eq!(plain.key.as_str(), "/crates/libgit2-sys/0.14.2+1.5.1");
    assert_eq!(
        url(&plain),
        "https://static.crates.io/crates/libgit2-sys/0.14.2+1.5.1/download"
    );
}

#[test]
fn another_registry_s_template_is_filled_as_cargo_fills_it() {
    let crates = crates(
        "index = 'sparse+https://r.example.org/index/'\n\
         download = 'https://r.example.org/dl/{prefix}/{crate}/{version}/{sha256-checksum}.crate'",
    );
    let plan = get(&crates, &format!("/crates/MyCrate/1.0.0/{SHA}/download")).unwrap();
    assert_eq!(
        url(&plan),
        format!("https://r.example.org/dl/My/Cr/MyCrate/1.0.0/{SHA}.crate")
    );
    // Its template needs the checksum, which cargo's default shape does not carry.
    assert!(matches!(
        get(&crates, "/crates/MyCrate/1.0.0/download"),
        Err(Error::NotFound)
    ));
    let index = get(&crates, "/index/my/cr/mycrate").unwrap();
    assert_eq!(url(&index), "https://r.example.org/index/my/cr/mycrate");
}

#[test]
fn search_is_forwarded_uncached_and_nothing_else_of_the_api_goes_upstream() {
    let crates = crates("");
    let plan = get(&crates, "/api/v1/crates?q=serde&per_page=10").unwrap();
    assert_eq!(plan.class, Class::PassThrough);
    assert_eq!(
        url(&plan),
        "https://crates.io/api/v1/crates?q=serde&per_page=10"
    );
    let headers = &plan.upstreams[0].headers;
    assert_eq!(headers.get("accept"), Some("application/json"));
    assert_eq!(headers.get("authorization"), None);
    for path in [
        "/api/v1/crates/serde/owners",
        "/api/v1/crates/serde",
        "/api/v1/crates/",
        "/api/v2/crates",
    ] {
        assert!(matches!(get(&crates, path), Err(Error::NotFound)), "{path}");
    }
    for (method, path) in [
        (Method::Put, "/api/v1/crates/new"),
        (Method::Put, "/api/v1/crates/serde/1.0.0/unyank"),
        (Method::Put, "/api/v1/crates/serde/owners"),
        (Method::Post, "/api/v1/crates"),
        (Method::Put, "/index/se/rd/serde"),
        (Method::Post, "/crates/serde/1.0.0/download"),
    ] {
        assert!(
            matches!(
                crates.classify(&request(method, path)),
                Err(Error::Unsupported(_))
            ),
            "{path}"
        );
    }
    // Refused, or with no API configured, search is 404 too.
    for crates in [
        self::crates("online = 'refuse'"),
        self::crates("index = 'https://r.example.org'\ndownload = 'https://r.example.org/dl'"),
    ] {
        assert!(matches!(
            get(&crates, "/api/v1/crates?q=serde"),
            Err(Error::NotFound)
        ));
    }
}

#[test]
fn api_errors_are_worded_as_the_api_words_them_and_others_keep_the_core_s_text() {
    let crates = crates("");
    let document = crates
        .error_document("/api/v1/crates/new", 405, "unsupported: read-only")
        .unwrap();
    assert_eq!(
        document.headers.get("content-type"),
        Some("application/json")
    );
    let body: serde_json::Value = serde_json::from_slice(&document.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"errors": [{"detail": "unsupported: read-only"}]})
    );
    assert_eq!(
        crates.error_document("/index/se/rd/serde", 404, "not found"),
        None
    );
    assert_eq!(
        crates.error_document("/crates/a/1/download", 502, "bad"),
        None
    );
}

#[test]
fn the_ttls_are_configurable() {
    let crates = crates("index_ttl = '10m'\nnegative_ttl = '5s'");
    assert_eq!(
        get(&crates, "/index/se/rd/serde").unwrap().class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    assert_eq!(crates.negative_ttl(), Duration::from_secs(5));
}
