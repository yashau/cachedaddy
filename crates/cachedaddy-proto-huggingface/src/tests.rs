use std::time::Duration;

use cachedaddy_api::{
    Algorithm, Bytes, Class, ClientBase, Document, Error, Headers, Method, Plan, Protocol, Request,
    UpstreamRequest,
};

use crate::{HuggingFace, HuggingFaceConfig};

const BASE: &str = "https://cache.example.org/hf";
const COMMIT: &str = "1110a243fdf4706b3f48f1d95db1a4f5529b4d41";
const SHA256: &str = "53aa51172d142c89d9012cce15ae4d6cc0ca6895895114379cacb4fab128d9db";

fn hub() -> HuggingFace {
    HuggingFace::new(HuggingFaceConfig::default())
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

fn get(target: &str) -> Request {
    request(Method::Get, target)
}

fn classify(target: &str) -> Plan {
    hub().classify(&get(target)).unwrap()
}

fn document(content_type: &str, body: &str) -> Document {
    let mut headers = Headers::new();
    headers.append("content-type", content_type);
    Document {
        headers,
        body: Bytes::from(body.to_owned()),
    }
}

#[test]
fn a_file_at_a_commit_is_immutable_and_fetched_from_the_hub() {
    let target = format!("/example-org/demo-model/resolve/{COMMIT}/onnx/model.onnx");
    for method in [Method::Get, Method::Head] {
        let plan = hub().classify(&request(method, &target)).unwrap();
        assert_eq!(plan.key.as_str(), target);
        assert_eq!(plan.class, Class::Immutable);
        assert_eq!(plan.upstreams.len(), 1);
        assert_eq!(plan.upstreams[0].method, Method::Get);
        assert_eq!(
            plan.upstreams[0].url,
            format!("https://huggingface.co{target}")
        );
        assert_eq!(plan.group.as_deref(), Some("example-org/demo-model"));
        assert!(!plan.rewrite);
        assert!(!hub().compressible(&plan));
        assert!(hub().fetch_in_parts(&plan), "large files come in parts");
    }
    // A browser's `?download=true` names the same file.
    let plan = classify(&format!(
        "/datasets/o/n/resolve/{COMMIT}/a.csv?download=true"
    ));
    assert_eq!(
        plan.key.as_str(),
        format!("/datasets/o/n/resolve/{COMMIT}/a.csv")
    );
    assert_eq!(
        plan.upstreams[0].url,
        format!("https://huggingface.co/datasets/o/n/resolve/{COMMIT}/a.csv")
    );
    assert_eq!(plan.group.as_deref(), Some("datasets/o/n"));
}

#[test]
fn a_file_at_a_branch_is_planned_from_its_revisions_commit() {
    let hub = hub();
    let at_branch = get("/example-org/demo-model/resolve/main/config.json");
    let plan = hub.classify(&at_branch).unwrap();
    assert_eq!(plan.class, Class::Dependent);
    assert_eq!(plan.upstreams, []);
    assert_eq!(
        hub.dependency(&at_branch).unwrap(),
        "/api/models/example-org/demo-model/revision/main"
    );
    // The dependency is the client's own `model_info` document: cached and mutable.
    let dependency = hub
        .classify(&get("/api/models/example-org/demo-model/revision/main"))
        .unwrap();
    assert!(matches!(dependency.class, Class::Mutable { .. }));
    let revision = document(
        "application/json; charset=utf-8",
        &format!(
            r#"{{"_id":"x","id":"example-org/demo-model","private":false,"sha":"{COMMIT}","siblings":[{{"rfilename":"config.json"}}]}}"#
        ),
    );
    let resolved = hub.resolve(&at_branch, revision).unwrap();
    let at_commit = hub
        .classify(&get(&format!(
            "/example-org/demo-model/resolve/{COMMIT}/config.json"
        )))
        .unwrap();
    assert_eq!(resolved, at_commit, "the commit's copy serves every branch");
    // Every kind, tags and refs percent-encoded whole.
    for (target, dependency) in [
        (
            "/datasets/o/n/resolve/refs%2Fconvert%2Fparquet/x.parquet",
            "/api/datasets/o/n/revision/refs%2Fconvert%2Fparquet",
        ),
        (
            "/spaces/o/n/resolve/v1.0/app.py",
            "/api/spaces/o/n/revision/v1.0",
        ),
        (
            "/kernels/o/n/resolve/main/a.so",
            "/api/kernels/o/n/revision/main",
        ),
        (
            "/demo/resolve/main/config.json",
            "/api/models/demo/revision/main",
        ),
    ] {
        assert_eq!(
            hub.dependency(&get(target)).unwrap(),
            dependency,
            "{target}"
        );
    }
    // A document naming no commit cannot be read: 502.
    for body in [r#"{"id":"x"}"#, r#"{"sha":"main"}"#, "[]", "not json"] {
        assert!(
            matches!(
                hub.resolve(&at_branch, document("application/json", body)),
                Err(Error::Invalid(_))
            ),
            "{body}"
        );
    }
}

#[test]
fn without_its_revision_a_file_is_fetched_at_the_branch_for_the_metadata_ttl() {
    let hub = HuggingFace::new(toml::from_str::<HuggingFaceConfig>("metadata_ttl = '5m'").unwrap());
    let at_branch = get("/example-org/demo-model/resolve/refs%2Fpr%2F1/config.json");
    let plan = hub.unresolved(&at_branch).unwrap();
    assert_eq!(
        plan.class,
        Class::Mutable {
            ttl: Duration::from_mins(5)
        }
    );
    assert_eq!(
        plan.upstreams[0].url,
        "https://huggingface.co/example-org/demo-model/resolve/refs%2Fpr%2F1/config.json"
    );
    assert_eq!(
        plan.key.as_str(),
        "/example-org/demo-model/resolve/refs%2Fpr%2F1/config.json"
    );
    assert!(hub.unresolved(&get("/api/models/o/n")).is_none());
}

#[test]
fn api_documents_are_mutable_compressible_and_keyed_with_their_query() {
    for (target, rewrite) in [
        ("/api/models/example-org/demo-model", false),
        (
            "/api/models/example-org/demo-model/revision/main?blobs=True",
            false,
        ),
        ("/api/datasets/o/n/revision/refs%2Fpr%2F1", false),
        ("/api/models/o/n/refs", false),
        (
            "/api/datasets/o/n/tree/main?recursive=True&expand=False",
            true,
        ),
        ("/api/spaces/o/n/tree/main/sub%2Fdir", true),
    ] {
        let plan = classify(target);
        assert_eq!(plan.key.as_str(), target);
        assert_eq!(
            plan.class,
            Class::Mutable {
                ttl: Duration::from_mins(1)
            },
            "{target}"
        );
        assert_eq!(
            plan.upstreams[0].url,
            format!("https://huggingface.co{target}")
        );
        assert_eq!(plan.rewrite, rewrite, "{target}");
        assert!(hub().compressible(&plan), "{target}");
    }
    assert_eq!(
        classify("/api/datasets/o/n/tree/main").group.as_deref(),
        Some("datasets/o/n")
    );
}

#[test]
fn writes_and_unknown_paths_are_refused() {
    let hub = hub();
    for method in [Method::Post, Method::Put] {
        assert!(matches!(
            hub.classify(&request(method, "/api/models/o/n/paths-info/main")),
            Err(Error::Unsupported(_))
        ));
    }
    for target in [
        "/",
        "/o/n",
        "/o/n/blob/main/README.md",
        "/api/models/o/n/xet-read-token/main",
        "/api/models/o/n/commits/main",
        "/api/whoami-v2",
        "/api/models/o/n?a=b#c",
        "/api/models/o/n?a b",
    ] {
        assert!(
            matches!(hub.classify(&get(target)), Err(Error::NotFound)),
            "{target}"
        );
    }
}

#[test]
fn the_hubs_file_fields_are_carried_stored_and_checked() {
    let hub = hub();
    let upstream = UpstreamRequest {
        method: Method::Get,
        url: format!("https://huggingface.co/o/n/resolve/{COMMIT}/model.safetensors"),
        headers: Headers::new(),
    };
    assert_eq!(
        hub.redirect_fields(&upstream),
        ["x-repo-commit", "x-linked-etag", "x-linked-size"]
    );
    for field in hub.redirect_fields(&upstream) {
        assert!(hub.stored_fields().contains(field), "{field}");
    }
    for field in ["x-error-code", "x-error-message", "link"] {
        assert!(hub.stored_fields().contains(&field), "{field}");
    }
    assert!(!hub.stored_fields().iter().any(|f| f.starts_with("x-xet")));
    assert_eq!(
        hub.redirect_hosts(&upstream),
        ["*.hf.co", "*.huggingface.co"]
    );
    let other = HuggingFace::new(
        toml::from_str::<HuggingFaceConfig>("upstream = 'https://hub.example.org'").unwrap(),
    );
    assert_eq!(other.redirect_hosts(&upstream), [] as [String; 0]);

    let file = classify(&format!("/o/n/resolve/{COMMIT}/model.safetensors"));
    let mut lfs = Headers::new();
    lfs.append("x-linked-etag", format!("\"{SHA256}\""));
    let sums = hub.answer_checksums(&file, &lfs);
    assert_eq!(sums.len(), 1);
    assert_eq!(sums[0].algorithm, Algorithm::Sha256);
    let mut weak = Headers::new();
    weak.append("x-linked-etag", format!("W/\"{SHA256}\""));
    assert_eq!(hub.answer_checksums(&file, &weak), sums);
    // A file in git names its blob's SHA-1, which is not a digest of the bytes alone.
    let mut git = Headers::new();
    git.append(
        "x-linked-etag",
        "\"72b987fd805cfa2b58c4c8c952b274a11bfd5a00\"",
    );
    git.append("etag", "\"72b987fd805cfa2b58c4c8c952b274a11bfd5a00\"");
    assert_eq!(hub.answer_checksums(&file, &git), []);
    assert_eq!(hub.answer_checksums(&file, &Headers::new()), []);
    // Documents name no digest of themselves.
    assert_eq!(hub.answer_checksums(&classify("/api/models/o/n"), &lfs), []);
}

#[test]
fn a_refusal_keeps_the_hubs_status() {
    let hub = hub();
    let plan = classify(&format!("/o/n/resolve/{COMMIT}/config.json"));
    for status in [401, 403] {
        let refusal = hub.upstream_refused(&plan, status).unwrap();
        assert_eq!(refusal.status, status);
        assert!(refusal.message.contains("never a client's"), "{refusal:?}");
    }
    assert_eq!(hub.negative_ttl(), Duration::from_mins(1));
}

#[test]
fn a_listing_drops_xet_hashes_and_names_the_cache_for_its_next_page() {
    let hub = hub();
    let listing = get("/api/datasets/o/n/tree/main?recursive=true");
    let mut headers = Headers::new();
    headers.append("content-type", "application/json; charset=utf-8");
    headers.append(
        "link",
        "<https://huggingface.co/api/datasets/o/n/tree/main?recursive=true&cursor=ZX%3D>; rel=\"next\"",
    );
    let body = format!(
        r#"[{{"type":"file","oid":"d49e","size":5,"lfs":{{"oid":"{SHA256}","size":5,"pointerSize":133}},"xetHash":"789f","path":"model.safetensors"}}]"#
    );
    let served = hub
        .rewrite(
            &listing,
            Document {
                headers,
                body: Bytes::from(body),
            },
        )
        .unwrap();
    assert_eq!(
        served.headers.get("link"),
        Some(
            "<https://cache.example.org/hf/api/datasets/o/n/tree/main?recursive=true&cursor=ZX%3D>; rel=\"next\""
        )
    );
    assert_eq!(
        served.headers.get("content-type"),
        Some("application/json; charset=utf-8")
    );
    let entries: serde_json::Value = serde_json::from_slice(&served.body).unwrap();
    assert!(entries[0].get("xetHash").is_none(), "{entries}");
    assert_eq!(entries[0]["lfs"]["oid"], SHA256);
    // Served again, it is the same.
    let again = hub.rewrite(&listing, served.clone()).unwrap();
    assert_eq!(again.body, served.body);
    // Only listings are rewritten, and only JSON arrays read.
    assert!(
        hub.rewrite(&get("/api/models/o/n"), document("application/json", "{}"))
            .is_err()
    );
    assert!(
        hub.rewrite(&listing, document("text/html", "<html>"))
            .is_err()
    );
}

#[test]
fn clients_are_told_their_endpoint() {
    let described = hub().describe(&ClientBase::new("https", "cache.example.org", "/hf"));
    assert_eq!(described.reference, "ecosystems/huggingface");
    assert_eq!(
        described.clients[0].setting,
        "HF_ENDPOINT=https://cache.example.org/hf"
    );
}

#[test]
fn resolvers_and_the_api_spend_the_anonymous_limits() {
    let budget = |hub: &HuggingFace, url: &str| {
        hub.upstream_budget(&UpstreamRequest {
            method: Method::Get,
            url: url.to_owned(),
            headers: Headers::new(),
        })
    };
    let hub = hub();
    let file = budget(
        &hub,
        &format!("https://huggingface.co/gpt2/resolve/{COMMIT}/config.json"),
    )
    .unwrap();
    assert_eq!(file.scope, "huggingface-resolvers");
    assert_eq!(file.requests, Some((3000, Duration::from_mins(5))));
    let api = budget(&hub, "https://huggingface.co/api/models/gpt2/revision/main").unwrap();
    assert_eq!(api.scope, "huggingface-api");
    assert_eq!(api.requests, Some((500, Duration::from_mins(5))));
    // Another host (a mirror, the CDN) publishes nothing.
    assert_eq!(
        budget(
            &hub,
            &format!("https://hf-mirror.example.org/gpt2/resolve/{COMMIT}/x")
        ),
        None
    );
}
