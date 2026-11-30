//! Git LFS: `classify` and `rewrite` on batch requests as git-lfs 3 sends them and answers as
//! GitHub and Hugging Face gave them (2026-11-30).

use std::time::Duration;

use cachedaddy_api::{
    Bytes, Class, Document, Error, Freshness, Headers, Method, Plan, Protocol as _, Request,
    UpstreamRequest,
};
use serde_json::{Value, json};

use crate::{Git, GitConfig};

const OID: &str = "0886c19a07357e39c54cba4f64674d6204d316c4fd9dd763916d9feb91ffaf89";
const OTHER: &str = "2fffc97419018dc81b2ab0143f46cb224c53c2d834ea95fc2f5b19402ec0a2fa";
const BASE: &str = "http://cache.example.org/github";
const BATCH: &str = "/o/r.git/info/lfs/objects/batch";
/// A storage URL as GitHub's answer gives it, its signature shortened.
const STORAGE: &str = "https://github-cloud.githubusercontent.com/alambic/media/265997436/08/86/0886c19a07357e39c54cba4f64674d6204d316c4fd9dd763916d9feb91ffaf89?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Expires=3600&X-Amz-Signature=ab12&X-Amz-SignedHeaders=host&actor_id=0&key_id=0&repo_id=255146244&token=1";

fn cache(text: &str) -> Git {
    Git::new(toml::from_str::<GitConfig>(text).unwrap())
}

fn request(method: Method, target: &str, body: &[u8]) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut headers = Headers::new();
    headers.append("accept", "application/vnd.git-lfs+json");
    headers.append(
        "content-type",
        "application/vnd.git-lfs+json; charset=utf-8",
    );
    Request {
        method,
        path: path.to_owned(),
        query,
        headers,
        base_url: BASE.to_owned(),
        body: Bytes::copy_from_slice(body),
    }
}

/// A download batch as git-lfs 3.7 sends it.
fn download(objects: &[(&str, u64)], reference: &str) -> Vec<u8> {
    let objects: Vec<Value> = objects
        .iter()
        .map(|(oid, size)| json!({ "oid": oid, "size": size }))
        .collect();
    json!({
        "operation": "download",
        "objects": objects,
        "transfers": ["lfs-standalone-file", "basic", "ssh"],
        "ref": { "name": reference },
        "hash_algo": "sha256",
    })
    .to_string()
    .into_bytes()
}

fn batch(git: &Git, body: &[u8]) -> Result<Plan, Error> {
    git.classify(&request(Method::Post, BATCH, body))
}

fn rewrite(git: &Git, answer: &Value) -> Result<Value, Error> {
    let mut headers = Headers::new();
    headers.append("content-type", "application/json; charset=utf-8");
    let document = git.rewrite(
        &request(
            Method::Post,
            BATCH,
            &download(&[(OID, 1)], "refs/heads/main"),
        ),
        Document {
            headers,
            body: Bytes::from(answer.to_string()),
        },
    )?;
    assert_eq!(
        document.headers.get("content-type"),
        Some("application/json; charset=utf-8")
    );
    Ok(serde_json::from_slice(&document.body).unwrap())
}

fn object_answer(oid: &str, href: &str) -> Value {
    json!({
        "objects": [{
            "oid": oid,
            "size": 155_778,
            "actions": { "download": {
                "href": href,
                "expires_at": "2026-11-30T05:38:46Z",
                "expires_in": 3600,
            } },
        }],
    })
}

#[test]
fn a_download_batch_is_mutable_rewritten_and_keyed_by_its_objects() {
    let git = cache("");
    let plan = batch(
        &git,
        &download(&[(OID, 155_778), (OTHER, 7)], "refs/heads/main"),
    )
    .unwrap();
    assert_eq!(
        plan.class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    assert!(plan.rewrite);
    assert_eq!(plan.expected_digest, None);
    assert_eq!(plan.group.as_deref(), Some("o/r"));
    assert_eq!(plan.upstreams.len(), 1);
    let upstream = &plan.upstreams[0];
    assert_eq!(upstream.method, Method::Post);
    assert_eq!(
        upstream.url,
        "https://github.com/o/r.git/info/lfs/objects/batch"
    );
    assert_eq!(
        upstream.headers.get("accept"),
        Some("application/vnd.git-lfs+json")
    );
    assert_eq!(
        upstream.headers.get("content-type"),
        Some("application/vnd.git-lfs+json")
    );
    assert!(git.upstream_credentials(upstream));
    assert!(!git.compressible(&plan));
    assert_eq!(
        git.cache_control(&plan, Freshness::Remaining(Duration::from_secs(5)), None)
            .as_deref(),
        Some("no-cache, max-age=0, must-revalidate")
    );

    // Another ref, another client's transfer list, no `hash_algo`: the same objects, one key.
    let terse = json!({
        "operation": "download",
        "objects": [{ "oid": OID, "size": 155_778 }, { "oid": OTHER, "size": 7 }],
    });
    let again = batch(&git, terse.to_string().as_bytes()).unwrap();
    assert_eq!(again.key, plan.key);
    assert_eq!(
        batch(
            &git,
            &download(&[(OID, 155_778), (OTHER, 7)], "refs/tags/v1")
        )
        .unwrap()
        .key,
        plan.key
    );
    // Other objects, other sizes, another order, another repository: other keys.
    for other in [
        download(&[(OID, 155_778)], "refs/heads/main"),
        download(&[(OID, 155_779), (OTHER, 7)], "refs/heads/main"),
        download(&[(OTHER, 7), (OID, 155_778)], "refs/heads/main"),
    ] {
        assert_ne!(batch(&git, &other).unwrap().key, plan.key);
    }
    let elsewhere = git
        .classify(&request(
            Method::Post,
            "/o/other.git/info/lfs/objects/batch",
            &download(&[(OID, 155_778), (OTHER, 7)], "refs/heads/main"),
        ))
        .unwrap();
    assert_ne!(elsewhere.key, plan.key);

    let ttl = cache("lfs_batch_ttl = '90s'");
    assert_eq!(
        batch(&ttl, &download(&[(OID, 1)], "refs/heads/main"))
            .unwrap()
            .class,
        Class::Mutable {
            ttl: Duration::from_secs(90)
        }
    );
}

#[test]
fn uploads_and_bad_batches_are_refused() {
    let git = cache("");
    let upload = json!({ "operation": "upload", "objects": [{ "oid": OID, "size": 1 }] });
    assert!(matches!(
        batch(&git, upload.to_string().as_bytes()),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        git.classify(&request(Method::Put, BATCH, b"")),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        git.classify(&request(Method::Get, BATCH, b"")),
        Err(Error::NotFound)
    ));
    for bad in [
        json!({ "operation": "download", "objects": [{ "oid": OID.to_uppercase(), "size": 1 }] }),
        json!({ "operation": "download", "objects": [{ "oid": "abc", "size": 1 }] }),
        json!({ "operation": "download", "objects": [{ "oid": OID, "size": -1 }] }),
        json!({ "operation": "download", "objects": [{ "oid": OID }] }),
        json!({ "operation": "download" }),
        json!({ "operation": "download", "objects": [], "hash_algo": "sha512" }),
        json!({ "operation": "download", "objects": [], "transfers": ["lfs-standalone-file"] }),
        json!(["download"]),
    ] {
        assert!(
            matches!(
                batch(&git, bad.to_string().as_bytes()),
                Err(Error::Invalid(_))
            ),
            "{bad}"
        );
    }
    assert!(matches!(batch(&git, b"not json"), Err(Error::Invalid(_))));
    // The rest of the LFS API (locks, the legacy object API) and a bad repository: 404.
    for (method, target) in [
        (Method::Post, "/o/r.git/info/lfs/locks/verify"),
        (Method::Get, "/o/r.git/info/lfs/locks"),
        (Method::Get, &format!("/o/r.git/info/lfs/objects/{OID}")),
        (Method::Post, "/info/lfs/objects/batch"),
        (Method::Post, "/o/../info/lfs/objects/batch"),
        (Method::Post, "/o//r/info/lfs/objects/batch"),
    ] {
        assert!(
            matches!(
                git.classify(&request(method, target, &download(&[(OID, 1)], "r"))),
                Err(Error::NotFound)
            ),
            "{method:?} {target}"
        );
    }
}

#[test]
fn an_answer_links_each_download_to_the_cache() {
    let git = cache("");
    let answer = rewrite(&git, &object_answer(OID, STORAGE)).unwrap();
    let object = &answer["objects"][0];
    let download = &object["actions"]["download"];
    let link = download["href"].as_str().unwrap();
    let (_, signed) = STORAGE.split_once("://").unwrap();
    assert_eq!(
        link,
        format!("{BASE}/o/r.git/info/lfs/objects/{OID}/https/{signed}")
    );
    assert_eq!(download["expires_at"], "2026-11-30T05:38:46Z");
    assert!(download.get("expires_in").is_none(), "{download}");
    assert_eq!(object["authenticated"], true);
    assert_eq!(object["oid"], OID);
    assert_eq!(object["size"], 155_778);

    // The link is a request the cache serves: immutable, verified by its oid, fetched from the
    // storage URL without the server's credentials.
    let target = link.strip_prefix(BASE).unwrap();
    let plan = git.classify(&request(Method::Get, target, b"")).unwrap();
    assert_eq!(plan.class, Class::Immutable);
    assert_eq!(
        plan.key.as_str(),
        format!("/o/r.git/info/lfs/objects/{OID}")
    );
    assert_eq!(plan.expected_digest, Some(OID.parse().unwrap()));
    assert_eq!(plan.group.as_deref(), Some("o/r"));
    assert!(!plan.rewrite);
    assert_eq!(plan.upstreams[0].method, Method::Get);
    assert_eq!(plan.upstreams[0].url, STORAGE);
    assert!(!git.upstream_credentials(&plan.upstreams[0]));
    assert_eq!(git.upstream_refused(&plan, 403), None);
    assert_eq!(git.upstream_refused(&plan, 401), None);
    assert_eq!(
        git.cache_control(&plan, Freshness::Immutable, None)
            .as_deref(),
        Some("max-age=31536000, immutable")
    );
    let head = git.classify(&request(Method::Head, target, b"")).unwrap();
    assert_eq!(head.key, plan.key);
    assert!(matches!(
        git.classify(&request(Method::Post, target, b"")),
        Err(Error::Unsupported(_))
    ));
    // Another signature is the same object.
    let resigned = target.replace("X-Amz-Signature=ab12", "X-Amz-Signature=cd34");
    assert_eq!(
        git.classify(&request(Method::Get, &resigned, b""))
            .unwrap()
            .key,
        plan.key
    );
}

#[test]
fn an_object_on_the_servers_own_host_gets_its_credentials() {
    let git = cache("upstream = 'https://git.example.org/scm'");
    let href = format!("https://git.example.org/scm/o/r.git/info/lfs/objects/{OID}");
    let answer = rewrite(&git, &object_answer(OID, &href)).unwrap();
    let link = answer["objects"][0]["actions"]["download"]["href"]
        .as_str()
        .unwrap();
    let plan = git
        .classify(&request(Method::Get, link.strip_prefix(BASE).unwrap(), b""))
        .unwrap();
    assert_eq!(plan.upstreams[0].url, href);
    assert!(git.upstream_credentials(&plan.upstreams[0]));
    let lookalike = UpstreamRequest {
        method: Method::Get,
        url: "https://git.example.org/scmx/o".to_owned(),
        headers: Headers::new(),
    };
    assert!(!git.upstream_credentials(&lookalike));
}

#[test]
fn a_download_the_cache_cannot_serve_becomes_an_object_error() {
    let git = cache("");
    let mut with_header = object_answer(OID, STORAGE);
    with_header["objects"][0]["actions"]["download"]["header"] =
        json!({ "Authorization": "RemoteAuth abc" });
    for (answer, why) in [
        (with_header, "header fields"),
        (
            object_answer(OID, "https://elsewhere.example.net/x"),
            "elsewhere.example.net, which is not in this cache's lfs_hosts",
        ),
        (
            object_answer(OID, "ftp://github-cloud.githubusercontent.com/x"),
            "not one it can fetch",
        ),
        (object_answer("bad", STORAGE), "names no sha256"),
    ] {
        let rewritten = rewrite(&git, &answer).unwrap();
        let object = &rewritten["objects"][0];
        assert!(object.get("actions").is_none(), "{object}");
        assert_eq!(object["error"]["code"], 422, "{object}");
        let message = object["error"]["message"].as_str().unwrap();
        assert!(message.contains(why), "{message}");
    }
    // An empty `header` is no header.
    let mut empty = object_answer(OID, STORAGE);
    empty["objects"][0]["actions"]["download"]["header"] = json!({});
    let rewritten = rewrite(&git, &empty).unwrap();
    let download = &rewritten["objects"][0]["actions"]["download"];
    assert!(download["href"].as_str().unwrap().starts_with(BASE));
    assert!(download.get("header").is_none());
    // A link to a host the cache may not fetch from is not served even if a client makes one.
    for target in [
        format!("/o/r.git/info/lfs/objects/{OID}/https/elsewhere.example.net/x"),
        format!("/o/r.git/info/lfs/objects/{OID}/ftp/github-cloud.githubusercontent.com/x"),
        format!(
            "/o/r.git/info/lfs/objects/{}/https/github-cloud.githubusercontent.com/x",
            OID.to_uppercase()
        ),
        format!("/o/r.git/info/lfs/objects/{OID}/https/github-cloud.githubusercontent.com/a/../x"),
        format!("/o/r.git/info/lfs/objects/{OID}/https/user@github-cloud.githubusercontent.com/x"),
        format!("/o/r.git/info/lfs/objects/{OID}"),
    ] {
        assert!(
            matches!(
                git.classify(&request(Method::Get, &target, b"")),
                Err(Error::NotFound)
            ),
            "{target}"
        );
    }
}

#[test]
fn object_errors_and_wildcard_hosts_pass_through() {
    let git = cache("upstream = 'https://huggingface.co'");
    let href = "https://us.aws.cdn.hf.co/xet-bridge-us/621ffdc1/4ab6d956?X-Xet-Cas-Uid=public&response-content-disposition=inline%3B+filename*%3DUTF-8%27%27model.onnx%3B&Expires=1&Signature=x~y&Key-Pair-Id=K";
    let answer = json!({
        "transfer": "basic",
        "objects": [
            { "oid": OID, "size": 449_599, "authenticated": true,
              "actions": { "download": { "href": href } } },
            { "oid": OTHER, "size": 1,
              "error": { "code": 404, "message": "Object does not exist on the server" } },
        ],
    });
    let rewritten = rewrite(&git, &answer).unwrap();
    let link = rewritten["objects"][0]["actions"]["download"]["href"]
        .as_str()
        .unwrap();
    let plan = git
        .classify(&request(Method::Get, link.strip_prefix(BASE).unwrap(), b""))
        .unwrap();
    assert_eq!(plan.upstreams[0].url, href);
    assert_eq!(rewritten["objects"][1], answer["objects"][1]);
    assert_eq!(rewritten["transfer"], "basic");
    // `hf.co` itself is not below `*.hf.co`.
    let bare = rewrite(&git, &object_answer(OID, "https://hf.co/x")).unwrap();
    assert_eq!(bare["objects"][0]["error"]["code"], 422);
}

#[test]
fn answers_in_another_transfer_or_hash_or_shape_are_refused() {
    let git = cache("");
    for answer in [
        json!({ "transfer": "lfs-standalone-file", "objects": [] }),
        json!({ "hash_algo": "sha512", "objects": [] }),
        json!({ "message": "no objects" }),
        json!([]),
    ] {
        assert!(
            matches!(rewrite(&git, &answer), Err(Error::Invalid(_))),
            "{answer}"
        );
    }
}

#[test]
fn errors_below_info_lfs_are_batch_api_json() {
    let git = cache("");
    let document = git
        .error_document("/o/r.git/info/lfs/objects/batch", 405, "read-only")
        .unwrap();
    assert_eq!(
        document.headers.get("content-type"),
        Some("application/vnd.git-lfs+json")
    );
    let body: Value = serde_json::from_slice(&document.body).unwrap();
    assert_eq!(body, json!({ "message": "read-only" }));
    assert_eq!(
        git.error_document("/o/r.git/info/refs", 404, "not found"),
        None
    );
}
