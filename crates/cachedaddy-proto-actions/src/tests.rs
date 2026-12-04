//! Classification, the twirp calls, the signed URLs and the answers, as the clients send and read
//! them (`@actions/cache`'s v2 client and `BuildKit`'s go-actions-cache).

use std::time::Duration;

use cachedaddy_api::{
    Class, Gone, Headers, JobToken, Method, Protocol as _, Record, Request, Retention, Secret,
    Upload, WriteCall, WriteOutcome,
};

use super::{Actions, ActionsConfig, http_date};

const KEY: &str = "0123456789abcdef0123456789abcdef";
const BASE: &str = "https://actions-cache.example.org";
const NOW: u64 = 1_800_000_000;
const SERVICE: &str = "/twirp/github.actions.results.api.v1.CacheService/";

fn config() -> ActionsConfig {
    toml::from_str(&format!("signing_key = \"{KEY}\"")).unwrap()
}

fn actions() -> Actions {
    Actions::new(config())
}

fn request(method: Method, target: &str, headers: &[(&str, &str)], body: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut fields = Headers::new();
    for (name, value) in headers {
        fields.append(name, *value);
    }
    Request {
        method,
        path: path.to_owned(),
        query,
        headers: fields,
        base_url: BASE.to_owned(),
        body: body.as_bytes().to_vec().into(),
    }
}

fn twirp(method: &str, body: &str) -> Request {
    request(
        Method::Post,
        &format!("{SERVICE}{method}"),
        &[
            ("authorization", "Bearer runtime-token"),
            ("content-type", "application/json"),
        ],
        body,
    )
}

fn token() -> JobToken {
    JobToken("runtime-token".to_owned())
}

fn record(key: &str) -> Record {
    Record {
        repository: "1475932642".to_owned(),
        scope: "refs/heads/main".to_owned(),
        version: "a".repeat(64),
        key: key.to_owned(),
    }
}

fn upload() -> Upload {
    Upload {
        record: record("npm-linux/1"),
        id: "0123456789abcdef0123456789abcdef".to_owned(),
    }
}

fn body(answer: &cachedaddy_api::WriteAnswer) -> serde_json::Value {
    serde_json::from_slice(&answer.document.body).unwrap()
}

/// The path and query of a URL the cache answered with, below its base.
fn target(url: &str) -> &str {
    url.strip_prefix(BASE).unwrap()
}

#[test]
fn requests_are_classified_by_path_and_method() {
    let a = actions();
    let class = |method, target: &str| {
        a.classify(&request(method, target, &[], ""))
            .map(|p| p.class)
    };
    assert_eq!(
        class(Method::Post, &format!("{SERVICE}CreateCacheEntry")).unwrap(),
        Class::Write
    );
    assert_eq!(class(Method::Put, "/upload/x?sig=y").unwrap(), Class::Write);
    assert_eq!(
        class(Method::Get, "/download/x?sig=y").unwrap(),
        Class::Write
    );
    assert_eq!(
        class(Method::Head, "/download/x?sig=y").unwrap(),
        Class::Write
    );
    for (method, target) in [
        (Method::Get, format!("{SERVICE}CreateCacheEntry")),
        (Method::Get, "/upload/x".to_owned()),
        (Method::Put, "/download/x".to_owned()),
        (
            Method::Get,
            "/twirp/github.actions.results.api.v1.ArtifactService/CreateArtifact".to_owned(),
        ),
    ] {
        assert!(
            matches!(
                class(method, &target),
                Err(cachedaddy_api::Error::Unsupported(_))
            ),
            "{target}"
        );
    }
    assert!(matches!(
        class(Method::Get, "/"),
        Err(cachedaddy_api::Error::NotFound)
    ));
    assert!(
        matches!(
            class(Method::Get, "/_apis/artifactcache/cache"),
            Err(cachedaddy_api::Error::NotFound)
        ),
        "no v1 API"
    );
}

#[test]
fn other_twirp_calls_go_to_githubs_results_service_with_the_token() {
    let a = actions();
    let artifact = request(
        Method::Post,
        "/twirp/github.actions.results.api.v1.ArtifactService/CreateArtifact",
        &[
            ("authorization", "Bearer runtime-token"),
            ("content-type", "application/json"),
            ("cookie", "c=1"),
        ],
        "{}",
    );
    let plan = a.classify(&artifact).unwrap();
    assert_eq!(plan.class, Class::PassThrough);
    assert_eq!(
        plan.upstreams[0].url,
        "https://results-receiver.actions.githubusercontent.com/twirp/github.actions.results.api.v1.ArtifactService/CreateArtifact"
    );
    assert_eq!(plan.upstreams[0].method, Method::Post);
    assert_eq!(
        plan.upstreams[0].headers.get("content-type"),
        Some("application/json")
    );
    assert_eq!(plan.upstreams[0].headers.get("cookie"), None);
    assert!(a.forwards_authorization(&artifact, &plan));
    // The cache's own calls never forward it.
    let create = twirp("CreateCacheEntry", "{}");
    assert!(!a.forwards_authorization(&create, &a.classify(&create).unwrap()));
}

#[test]
fn the_cache_service_calls_are_read_as_both_clients_send_them() {
    let a = actions();
    let version = "a".repeat(64);
    // @actions/cache (protobuf-ts JSON, proto field names).
    let create = twirp(
        "CreateCacheEntry",
        &format!(r#"{{"key":"npm-linux/1","version":"{version}"}}"#),
    );
    assert_eq!(
        a.call_at(&create, NOW).unwrap(),
        WriteCall::Reserve {
            token: token(),
            key: "npm-linux/1".to_owned(),
            version: version.clone()
        }
    );
    let finalize = twirp(
        "FinalizeCacheEntryUpload",
        &format!(r#"{{"key":"k","sizeBytes":"1048576","version":"{version}"}}"#),
    );
    assert_eq!(
        a.call_at(&finalize, NOW).unwrap(),
        WriteCall::Finalize {
            token: token(),
            key: "k".to_owned(),
            version: version.clone(),
            size: 1 << 20
        }
    );
    let lookup = twirp(
        "GetCacheEntryDownloadURL",
        &format!(
            r#"{{"key":"npm-linux-abc","restoreKeys":["npm-linux-","npm-"],"version":"{version}"}}"#
        ),
    );
    assert_eq!(
        a.call_at(&lookup, NOW).unwrap(),
        WriteCall::Lookup {
            token: token(),
            keys: vec![
                "npm-linux-abc".to_owned(),
                "npm-linux-".to_owned(),
                "npm-".to_owned()
            ],
            version: version.clone()
        }
    );
    // go-actions-cache: snake_case, the size as a number, the primary key repeated among the
    // restore keys.
    let go_finalize = twirp(
        "FinalizeCacheEntryUpload",
        &format!(r#"{{"key":"k","size_bytes":7,"version":"{version}"}}"#),
    );
    assert!(matches!(
        a.call_at(&go_finalize, NOW).unwrap(),
        WriteCall::Finalize { size: 7, .. }
    ));
    let go_lookup = twirp(
        "GetCacheEntryDownloadURL",
        &format!(r#"{{"key":"k","restore_keys":["k","j"],"version":"{version}"}}"#),
    );
    assert!(
        matches!(&a.call_at(&go_lookup, NOW).unwrap(), WriteCall::Lookup { keys, .. } if keys == &["k", "j"])
    );
    let null_keys = twirp(
        "GetCacheEntryDownloadURL",
        &format!(r#"{{"key":"k","restore_keys":null,"version":"{version}"}}"#),
    );
    assert!(
        matches!(&a.call_at(&null_keys, NOW).unwrap(), WriteCall::Lookup { keys, .. } if keys == &["k"])
    );
    // No token: passed on empty, for the validator to refuse.
    let mut bare = create.clone();
    bare.headers = Headers::new();
    assert!(
        matches!(a.call_at(&bare, NOW).unwrap(), WriteCall::Reserve { token, .. } if token.0.is_empty())
    );
}

#[test]
fn bad_calls_are_refused() {
    let a = actions();
    let invalid = |method: &str, body: &str| {
        matches!(
            a.call_at(&twirp(method, body), NOW),
            Err(cachedaddy_api::Error::Invalid(_))
        )
    };
    assert!(invalid("CreateCacheEntry", "not json"));
    assert!(invalid("CreateCacheEntry", r#"{"version":"v"}"#));
    assert!(invalid("CreateCacheEntry", r#"{"key":"","version":"v"}"#));
    assert!(invalid("CreateCacheEntry", r#"{"key":"k"}"#));
    assert!(invalid(
        "CreateCacheEntry",
        &format!(r#"{{"key":"{}","version":"v"}}"#, "k".repeat(513))
    ));
    assert!(invalid(
        "FinalizeCacheEntryUpload",
        r#"{"key":"k","version":"v"}"#
    ));
    assert!(invalid(
        "FinalizeCacheEntryUpload",
        r#"{"key":"k","version":"v","size_bytes":"-1"}"#
    ));
    let eleven: Vec<String> = (0..11).map(|i| format!("\"k{i}\"")).collect();
    assert!(invalid(
        "GetCacheEntryDownloadURL",
        &format!(
            r#"{{"key":"k","version":"v","restore_keys":[{}]}}"#,
            eleven.join(",")
        )
    ));
    assert!(matches!(
        a.call_at(&twirp("DeleteCacheEntry", "{}"), NOW),
        Err(cachedaddy_api::Error::NotFound)
    ));
}

#[test]
fn a_reservation_answers_an_upload_url_the_azure_sdk_uploads_to() {
    let a = actions();
    let create = twirp("CreateCacheEntry", "{}");
    let call = WriteCall::Reserve {
        token: token(),
        key: "k".to_owned(),
        version: "v".to_owned(),
    };
    let answer = a.answer_at(&create, &call, WriteOutcome::Reserved(upload()), NOW);
    assert_eq!(answer.status, 200);
    assert_eq!(
        answer.document.headers.get("content-type"),
        Some("application/json")
    );
    let json = body(&answer);
    assert_eq!(json["ok"], true);
    assert_eq!(json["message"], "");
    let url = json["signed_upload_url"].as_str().unwrap().to_owned();
    assert!(url.starts_with(&format!("{BASE}/upload/")), "{url}");
    assert!(
        url.contains("?sig="),
        "the toolkit masks `sig` in logs: {url}"
    );
    let base = target(&url);

    // Put Blob: the URL as given.
    let put_blob = request(Method::Put, base, &[("x-ms-blob-type", "BlockBlob")], "");
    assert!(a.streams_body(&put_blob));
    assert_eq!(
        a.call_at(&put_blob, NOW + 60).unwrap(),
        WriteCall::Upload {
            upload: upload(),
            block: None,
            limit: 10 << 30
        }
    );
    // Put Block: the SDK appends its parameters; the block id arrives percent-encoded.
    let put_block = request(
        Method::Put,
        &format!("{base}&comp=block&blockid=YWJj%2BZGVm%2F%3D%3D"),
        &[],
        "",
    );
    assert!(a.streams_body(&put_block));
    assert_eq!(
        a.call_at(&put_block, NOW + 60).unwrap(),
        WriteCall::Upload {
            upload: upload(),
            block: Some("YWJj+ZGVm/==".to_owned()),
            limit: 10 << 30
        }
    );
    // Put Block List: read whole, not streamed.
    let list = request(
        Method::Put,
        &format!("{base}&comp=blocklist"),
        &[],
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList><Latest>Qg==</Latest><Latest>QQ==</Latest></BlockList>",
    );
    assert!(!a.streams_body(&list));
    assert_eq!(
        a.call_at(&list, NOW + 60).unwrap(),
        WriteCall::Assemble {
            upload: upload(),
            blocks: vec!["Qg==".to_owned(), "QQ==".to_owned()]
        }
    );
    // Past its time, forged, or used to download: refused.
    let six_hours = 6 * 60 * 60;
    assert!(a.call_at(&put_blob, NOW + six_hours).is_ok());
    assert!(matches!(
        a.call_at(&put_blob, NOW + six_hours + 1),
        Err(cachedaddy_api::Error::Unauthenticated(_))
    ));
    let forged = request(Method::Put, &base.replace("sig=", "sig=x"), &[], "");
    assert!(matches!(
        a.call_at(&forged, NOW),
        Err(cachedaddy_api::Error::Unauthenticated(_))
    ));
    let as_download = request(
        Method::Get,
        &base.replace("/upload/", "/download/"),
        &[],
        "",
    );
    assert!(matches!(
        a.call_at(&as_download, NOW),
        Err(cachedaddy_api::Error::Unauthenticated(_))
    ));
    // Another cache's key signs nothing here.
    let other = Actions::new(ActionsConfig {
        signing_key: Secret::new("another key of thirty-two bytes!"),
        ..config()
    });
    assert!(matches!(
        other.call_at(&put_blob, NOW),
        Err(cachedaddy_api::Error::Unauthenticated(_))
    ));
}

#[test]
fn uploads_are_answered_as_azure_does() {
    let a = actions();
    let put = request(
        Method::Put,
        "/upload/x?sig=y&comp=block&blockid=QQ%3D%3D",
        &[],
        "",
    );
    let call = WriteCall::Upload {
        upload: upload(),
        block: Some("QQ==".to_owned()),
        limit: 1,
    };
    let stored = a.answer_at(&put, &call, WriteOutcome::Stored, NOW);
    assert_eq!(stored.status, 201);
    for field in ["etag", "last-modified", "x-ms-request-id", "x-ms-version"] {
        assert!(stored.document.headers.get(field).is_some(), "{field}");
    }
    assert_eq!(
        stored.document.headers.get("last-modified"),
        Some("Fri, 15 Jan 2027 08:00:00 GMT")
    );
    assert!(stored.document.body.is_empty());
    let missing = a.answer_at(
        &put,
        &call,
        WriteOutcome::MissingBlock("Qg==".to_owned()),
        NOW,
    );
    assert_eq!(missing.status, 400);
    assert_eq!(
        missing.document.headers.get("x-ms-error-code"),
        Some("InvalidBlockList")
    );
    assert!(
        String::from_utf8_lossy(&missing.document.body).contains("<Code>InvalidBlockList</Code>")
    );
    // A gone upload: Azure's 404, which the SDK does not retry, saying why.
    for gone in [Gone::Committed, Gone::Replaced, Gone::Expired] {
        let answer = a.answer_at(&put, &call, WriteOutcome::Gone(gone), NOW);
        assert_eq!(answer.status, 404, "{gone}");
        assert_eq!(
            answer.document.headers.get("x-ms-error-code"),
            Some("BlobNotFound")
        );
        let text = String::from_utf8_lossy(&answer.document.body).into_owned();
        assert!(text.contains(gone.explain()), "{gone}: {text}");
    }
    assert_eq!(
        a.answer_at(&put, &call, WriteOutcome::TooLarge { limit: 1 }, NOW)
            .status,
        413
    );
}

#[test]
fn a_lookup_answers_a_download_url_or_a_miss() {
    let a = actions();
    let lookup = twirp("GetCacheEntryDownloadURL", "{}");
    let call = WriteCall::Lookup {
        token: token(),
        keys: vec!["npm-".to_owned()],
        version: "v".to_owned(),
    };
    let found = a.answer_at(
        &lookup,
        &call,
        WriteOutcome::Found {
            record: record("npm-linux/1"),
            size: 9,
        },
        NOW,
    );
    let json = body(&found);
    assert_eq!(
        (json["ok"].clone(), json["matched_key"].clone()),
        (true.into(), "npm-linux/1".into())
    );
    let url = json["signed_download_url"].as_str().unwrap().to_owned();
    assert!(
        !url.contains(".blob.core.windows.net"),
        "the toolkit downloads plainly from any other host"
    );
    // BuildKit resumes with x-ms-range alone; it wins over Range.
    let get = request(
        Method::Get,
        target(&url),
        &[("range", "bytes=0-1"), ("x-ms-range", "bytes=100-")],
        "",
    );
    assert_eq!(
        a.call_at(&get, NOW).unwrap(),
        WriteCall::Download {
            record: record("npm-linux/1"),
            range: Some("bytes=100-".to_owned())
        }
    );
    let plain = request(Method::Get, target(&url), &[("range", "bytes=0-1")], "");
    assert!(
        matches!(a.call_at(&plain, NOW).unwrap(), WriteCall::Download { range: Some(r), .. } if r == "bytes=0-1")
    );
    assert!(a.call_at(&plain, NOW + 3600).is_ok());
    assert!(
        a.call_at(&plain, NOW + 3601).is_err(),
        "a download URL works for an hour"
    );
    let miss = body(&a.answer_at(&lookup, &call, WriteOutcome::Miss, NOW));
    assert_eq!(
        miss,
        serde_json::json!({"ok": false, "signed_download_url": "", "matched_key": ""})
    );
}

#[test]
fn outcomes_are_twirp_answers_the_clients_understand() {
    let a = actions();
    let create = twirp("CreateCacheEntry", "{}");
    let call = WriteCall::Reserve {
        token: token(),
        key: "k".to_owned(),
        version: "v".to_owned(),
    };
    let answer = |outcome| a.answer_at(&create, &call, outcome, NOW);
    // GitHub's answer to a second reservation; BuildKit tolerates only this one.
    let exists = answer(WriteOutcome::Exists);
    assert_eq!(exists.status, 409);
    assert_eq!(body(&exists)["code"], "already_exists");
    let denied = answer(WriteOutcome::Denied { write: true });
    assert_eq!(denied.status, 403);
    assert!(
        body(&denied)["msg"]
            .as_str()
            .unwrap()
            .starts_with("cache write denied:")
    );
    let read_denied = answer(WriteOutcome::Denied { write: false });
    assert!(
        body(&read_denied)["msg"]
            .as_str()
            .unwrap()
            .starts_with("cache read denied:")
    );
    assert_eq!(
        answer(WriteOutcome::Unauthenticated("expired".to_owned())).status,
        401
    );
    // The toolkit retries 503.
    assert_eq!(
        answer(WriteOutcome::Unavailable("keys".to_owned())).status,
        503
    );
    let committed = body(&answer(WriteOutcome::Committed { id: 42 }));
    assert_eq!(
        committed,
        serde_json::json!({"ok": true, "entry_id": "42", "message": ""})
    );
    // A gone upload: twirp's not_found, which the toolkit does not retry, its message the
    // reason the job's save warning shows.
    for gone in [
        Gone::Committed,
        Gone::Replaced,
        Gone::Expired,
        Gone::Incomplete,
    ] {
        let answer = answer(WriteOutcome::Gone(gone));
        assert_eq!(answer.status, 404, "{gone}");
        assert_eq!(body(&answer)["code"], "not_found");
        assert_eq!(body(&answer)["msg"], gone.explain());
    }
    assert!(Gone::Expired.explain().contains("expired unused"));
    // Uploads at their cap: `ok: false` with the reason, which the toolkit warns with and
    // does not retry, never a 429, which it would retry and hold the job for.
    let refused = answer(WriteOutcome::Refused("at the cap".to_owned()));
    assert_eq!(refused.status, 200);
    assert_eq!(
        body(&refused),
        serde_json::json!({"ok": false, "signed_upload_url": "", "message": "at the cap"})
    );
    assert_eq!(
        answer(WriteOutcome::SizeMismatch {
            claimed: 2,
            stored: 1
        })
        .status,
        400
    );
}

#[test]
fn the_cores_errors_are_worded_for_each_client() {
    let a = actions();
    let twirp_error = a
        .error_document(&format!("{SERVICE}CreateCacheEntry"), 401, "unauthorized")
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&twirp_error.body).unwrap(),
        serde_json::json!({"code": "unauthenticated", "msg": "unauthorized"})
    );
    let azure = a.error_document("/upload/x", 413, "too large").unwrap();
    assert_eq!(
        azure.headers.get("x-ms-error-code"),
        Some("RequestBodyTooLarge")
    );
    assert!(a.error_document("/", 404, "not found").is_none());
    // A forwarded artifact call whose upstream did not answer: `unavailable`, which the
    // artifact client retries and whose message it shows.
    for status in [502, 503, 504] {
        let forwarded = a
            .error_document(
                "/twirp/github.actions.results.api.v1.ArtifactService/CreateArtifact",
                status,
                "bad gateway: results-receiver.actions.githubusercontent.com cannot be reached",
            )
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&forwarded.body).unwrap();
        assert_eq!(body["code"], "unavailable", "{status}");
        assert!(body["msg"].as_str().unwrap().starts_with("bad gateway"));
    }
}

#[test]
fn retention_is_githubs_by_default_and_configurable() {
    assert_eq!(
        actions().retention(),
        Some(Retention {
            max_idle: Some(Duration::from_hours(7 * 24)),
            max_size_per_repository: Some(10 << 30),
            in_global_budget: false,
            uploads_share: Some(50),
        })
    );
    let tuned: ActionsConfig = toml::from_str(&format!(
        "signing_key = \"{KEY}\"\nidle = \"14d\"\nmax_size_per_repository = \"50GiB\"\nin_global_budget = true\nuploads_share = 25"
    ))
    .unwrap();
    assert_eq!(
        Actions::new(tuned).retention(),
        Some(Retention {
            max_idle: Some(Duration::from_hours(14 * 24)),
            max_size_per_repository: Some(50 << 30),
            in_global_budget: true,
            uploads_share: Some(25),
        })
    );
}

#[test]
fn the_configuration_is_checked() {
    assert!(config().check().is_ok());
    let short = ActionsConfig {
        signing_key: Secret::new("short"),
        ..config()
    };
    assert!(short.check().unwrap_err().to_string().contains("32 bytes"));
    for share in [0, 101] {
        let wrong = ActionsConfig {
            uploads_share: share,
            ..config()
        };
        assert!(
            wrong
                .check()
                .unwrap_err()
                .to_string()
                .contains("uploads_share"),
            "{share}"
        );
    }
    for upstream in [
        "http://results-receiver.actions.githubusercontent.com",
        "https://evil.example.org",
        "https://actions.githubusercontent.com.evil.example.org",
    ] {
        let wrong = ActionsConfig {
            results_upstream: upstream.to_owned(),
            ..config()
        };
        assert!(wrong.check().is_err(), "{upstream}");
    }
    assert!(
        toml::from_str::<ActionsConfig>("").is_err(),
        "a signing key is required"
    );
    assert!(
        toml::from_str::<ActionsConfig>(&format!("signing_key = \"{KEY}\"\nupstream = \"x\""))
            .is_err()
    );
}

#[test]
fn http_dates_are_imf_fixdates() {
    assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
    assert_eq!(http_date(951_782_400), "Tue, 29 Feb 2000 00:00:00 GMT");
    assert_eq!(http_date(NOW), "Fri, 15 Jan 2027 08:00:00 GMT");
}
