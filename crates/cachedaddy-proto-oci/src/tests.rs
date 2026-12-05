//! `classify` and the token, revalidation and error hooks, on requests shaped as containerd,
//! dockerd, podman, skopeo, crane and oras send them.

use std::time::Duration;

use cachedaddy_api::{
    Bytes, Challenge, Class, Digest, Document, Error, Headers, Method, Plan, Protocol as _,
    Request, UpstreamRequest,
};

use crate::{Oci, OciConfig};

const HEX: &str = "a3ed95caeb02ffe68cdd9fd84406680ae93d633cb16422d00e8a7c22955b46d4";
const ALL: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

fn cache(text: &str) -> Oci {
    Oci::new(toml::from_str::<OciConfig>(text).unwrap())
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
    headers.append("authorization", "Bearer client-token");
    Request {
        method,
        path: path.to_owned(),
        query,
        headers,
        base_url: "http://cache.example.org:18103".to_owned(),
        body: Bytes::new(),
    }
}

fn plan(oci: &Oci, target: &str) -> Result<Plan, Error> {
    oci.classify(&request(Method::Get, target, None))
}

fn upstream(plan: &Plan) -> (&str, Option<&str>) {
    assert_eq!(plan.upstreams.len(), 1);
    let upstream = &plan.upstreams[0];
    assert_eq!(upstream.method, Method::Get);
    assert!(
        upstream.headers.get("authorization").is_none(),
        "no client field goes upstream"
    );
    (upstream.url.as_str(), upstream.headers.get("accept"))
}

#[test]
fn the_ping_is_answered_by_the_cache() {
    let oci = cache("");
    for path in ["/v2/", "/v2"] {
        let plan = plan(&oci, path).unwrap();
        assert_eq!(plan.class, Class::Synthesised);
        assert_eq!(plan.upstreams, []);
    }
    let ping = oci.synthesise(&request(Method::Get, "/v2/", None)).unwrap();
    assert_eq!(&ping.body[..], b"{}");
    assert_eq!(ping.headers.get("content-type"), Some("application/json"));
    assert_eq!(
        ping.headers.get("docker-distribution-api-version"),
        Some("registry/2.0")
    );
}

#[test]
fn a_tag_is_mutable_and_fetched_with_every_manifest_type() {
    let oci = cache("");
    let plan = plan(&oci, "/v2/docker.io/library/alpine/manifests/3.20").unwrap();
    assert_eq!(
        plan.key.as_str(),
        "docker.io/library/alpine/manifests/3.20#all"
    );
    assert_eq!(
        plan.class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    assert_eq!(
        upstream(&plan),
        (
            "https://registry-1.docker.io/v2/library/alpine/manifests/3.20",
            Some(ALL)
        )
    );
    assert_eq!(plan.expected_digest, None);
    assert!(!plan.rewrite);
    assert_eq!(plan.group.as_deref(), Some("docker.io/library/alpine"));
    // A client with a narrower Accept has its own entry, fetched with its own set.
    let narrow = oci
        .classify(&request(
            Method::Head,
            "/v2/docker.io/library/alpine/manifests/3.20",
            Some("application/vnd.docker.distribution.manifest.v2+json"),
        ))
        .unwrap();
    assert_eq!(
        narrow.key.as_str(),
        "docker.io/library/alpine/manifests/3.20#docker-manifest"
    );
    assert_eq!(
        upstream(&narrow).1,
        Some("application/vnd.docker.distribution.manifest.v2+json")
    );
    // containers/image sends one Accept field per type, an index's last: all of them count.
    let mut podman = request(Method::Get, "/v2/ghcr.io/a/b/manifests/v1", None);
    for media in [
        "application/vnd.oci.image.manifest.v1+json",
        "application/vnd.docker.distribution.manifest.v2+json",
        "application/vnd.docker.distribution.manifest.v1+prettyjws",
        "application/vnd.docker.distribution.manifest.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
        "application/vnd.oci.image.index.v1+json",
    ] {
        podman.headers.append("accept", media);
    }
    let plan = oci.classify(&podman).unwrap();
    assert_eq!(plan.key.as_str(), "ghcr.io/a/b/manifests/v1#all");
    assert_eq!(upstream(&plan).1, Some(ALL));
}

#[test]
fn manifests_and_blobs_by_digest_are_immutable_and_verified() {
    let oci = cache("");
    let digest: Digest = HEX.parse().unwrap();
    let manifest = plan(
        &oci,
        &format!("/v2/ghcr.io/oras-project/oras/manifests/sha256:{HEX}"),
    )
    .unwrap();
    assert_eq!(manifest.class, Class::Immutable);
    assert_eq!(manifest.expected_digest, Some(digest));
    assert_eq!(
        manifest.key.as_str(),
        format!("ghcr.io/-/manifests/sha256:{HEX}"),
        "anonymous: shared across the registry"
    );
    assert_eq!(
        upstream(&manifest),
        (
            format!("https://ghcr.io/v2/oras-project/oras/manifests/sha256:{HEX}").as_str(),
            Some(ALL)
        )
    );
    let blob = plan(
        &oci,
        &format!("/v2/quay.io/prometheus/node-exporter/blobs/sha256:{HEX}"),
    )
    .unwrap();
    assert_eq!(blob.class, Class::Immutable);
    assert_eq!(blob.expected_digest, Some(digest));
    assert_eq!(blob.key.as_str(), format!("quay.io/-/blobs/sha256:{HEX}"));
    assert_eq!(
        upstream(&blob),
        (
            format!("https://quay.io/v2/prometheus/node-exporter/blobs/sha256:{HEX}").as_str(),
            None
        )
    );
    assert_eq!(
        blob.group.as_deref(),
        Some("quay.io/prometheus/node-exporter")
    );
    // With an account, objects are kept per repository.
    let private = cache("[registries.'ghcr.io']\nusername = 'me'\npassword = 'pw'\n");
    let blob = plan(&private, &format!("/v2/ghcr.io/me/app/blobs/sha256:{HEX}")).unwrap();
    assert_eq!(
        blob.key.as_str(),
        format!("ghcr.io/me/app/blobs/sha256:{HEX}")
    );
}

#[test]
fn the_registry_is_the_first_component_or_ns_or_the_default() {
    let oci = cache("");
    let url = |target: &str| plan(&oci, target).map(|p| p.upstreams[0].url.clone());
    // dockerd's registry-mirrors: no registry named, Docker Hub's official images.
    assert_eq!(
        url("/v2/library/alpine/manifests/3.20").unwrap(),
        "https://registry-1.docker.io/v2/library/alpine/manifests/3.20"
    );
    assert_eq!(
        url("/v2/alpine/manifests/3.20").unwrap(),
        "https://registry-1.docker.io/v2/library/alpine/manifests/3.20"
    );
    assert_eq!(
        plan(&oci, "/v2/docker.io/alpine/manifests/3.20")
            .unwrap()
            .key,
        plan(&oci, "/v2/library/alpine/manifests/3.20").unwrap().key,
        "one object however it is spelled"
    );
    // containerd's hosts.toml mirror: the registry in `ns`.
    assert_eq!(
        url("/v2/pause/manifests/3.10?ns=registry.k8s.io").unwrap(),
        "https://registry.k8s.io/v2/pause/manifests/3.10"
    );
    assert_eq!(
        url("/v2/library/alpine/manifests/3.20?ns=docker.io").unwrap(),
        "https://registry-1.docker.io/v2/library/alpine/manifests/3.20"
    );
    // A path prefix and `ns` together (containerd with `override_path`): the path wins.
    assert_eq!(
        url("/v2/ghcr.io/oras-project/oras/manifests/v1.2.0?ns=ghcr.io").unwrap(),
        "https://ghcr.io/v2/oras-project/oras/manifests/v1.2.0"
    );
    // Only Docker Hub has `library/`.
    assert_eq!(
        url("/v2/quay.io/x/manifests/1").unwrap(),
        "https://quay.io/v2/x/manifests/1"
    );
    // A registry not configured is never fetched from.
    assert!(matches!(
        url("/v2/library/alpine/manifests/3.20?ns=evil.example.org"),
        Err(Error::NotFound)
    ));
    let no_default = cache("[registries.'ghcr.io']\n");
    assert!(matches!(
        plan(&no_default, "/v2/library/alpine/manifests/3.20"),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        plan(&oci, "/v2/docker.io/Library/alpine/manifests/3.20"),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn tag_lists_and_referrers_are_mutable_with_their_query() {
    let oci = cache("list_ttl = '1m'");
    let tags = plan(
        &oci,
        "/v2/docker.io/library/alpine/tags/list?last=3.19&n=50&x=1",
    )
    .unwrap();
    assert_eq!(
        tags.key.as_str(),
        "docker.io/library/alpine/tags/list?n=50&last=3.19"
    );
    assert_eq!(
        upstream(&tags).0,
        "https://registry-1.docker.io/v2/library/alpine/tags/list?n=50&last=3.19"
    );
    assert_eq!(
        tags.class,
        Class::Mutable {
            ttl: Duration::from_mins(1)
        }
    );
    assert!(plan(&oci, "/v2/alpine/tags/list?n=x").is_err());
    let referrers = plan(
        &oci,
        &format!("/v2/ghcr.io/a/b/referrers/sha256:{HEX}?artifactType=application%2Fvnd.dev.sigstore.bundle.v0.3%2Bjson"),
    )
    .unwrap();
    assert_eq!(
        upstream(&referrers),
        (
            format!("https://ghcr.io/v2/a/b/referrers/sha256:{HEX}?artifactType=application%2Fvnd.dev.sigstore.bundle.v0.3%2Bjson").as_str(),
            Some("application/vnd.oci.image.index.v1+json")
        )
    );
}

#[test]
fn pushes_and_paths_outside_the_api_are_refused() {
    let oci = cache("");
    for (method, target) in [
        (Method::Post, "/v2/library/alpine/blobs/uploads/"),
        (Method::Put, "/v2/library/alpine/manifests/latest"),
        (Method::Get, "/v2/library/alpine/blobs/uploads/0f3c"),
    ] {
        assert!(
            matches!(
                oci.classify(&request(method, target, None)),
                Err(Error::Unsupported(_))
            ),
            "{method:?} {target}"
        );
    }
    for target in ["/", "/v1/_ping", "/v2/_catalog", "/healthz"] {
        assert!(
            matches!(plan(&oci, target), Err(Error::NotFound)),
            "{target}"
        );
    }
}

#[test]
fn the_token_flow_follows_the_challenge_with_the_registrys_account() {
    let oci = cache(
        "[registries.'docker.io']\nusername = 'me'\npassword = 'pw'\n[registries.'ghcr.io']\n",
    );
    let challenge = |realm: &str, scope: Option<&str>| Challenge {
        scheme: "bearer".to_owned(),
        params: [
            Some(("realm".to_owned(), realm.to_owned())),
            Some(("service".to_owned(), "registry.docker.io".to_owned())),
            scope.map(|s| ("scope".to_owned(), s.to_owned())),
        ]
        .into_iter()
        .flatten()
        .collect(),
    };
    let hub = UpstreamRequest {
        method: Method::Get,
        url: "https://registry-1.docker.io/v2/library/alpine/manifests/3.20".to_owned(),
        headers: Headers::new(),
    };
    let token = oci
        .token_request(
            &hub,
            &challenge(
                "https://auth.docker.io/token",
                Some("repository:library/alpine:pull"),
            ),
        )
        .unwrap();
    assert_eq!(
        token.request.url,
        "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Alibrary%2Falpine%3Apull"
    );
    assert!(!token.credentials, "never the cache-wide fetch.headers");
    assert_eq!(
        token
            .authorization
            .as_ref()
            .map(cachedaddy_api::Secret::expose),
        Some("Basic bWU6cHc=")
    );
    // No credentials over plain HTTP to another origin; a missing scope is the request's own.
    let token = oci
        .token_request(&hub, &challenge("http://auth.example.org/token", None))
        .unwrap();
    assert!(token.authorization.is_none());
    assert!(
        token
            .request
            .url
            .ends_with("scope=repository%3Alibrary%2Falpine%3Apull")
    );
    // An anonymous registry: no credentials.
    let ghcr = UpstreamRequest {
        url: "https://ghcr.io/v2/oras-project/oras/blobs/sha256:00".to_owned(),
        ..hub.clone()
    };
    let token = oci
        .token_request(
            &ghcr,
            &challenge(
                "https://ghcr.io/token",
                Some("repository:oras-project/oras:pull"),
            ),
        )
        .unwrap();
    assert!(token.authorization.is_none());
    // Other schemes are not answered.
    let basic = Challenge {
        scheme: "basic".to_owned(),
        params: vec![("realm".to_owned(), "x".to_owned())],
    };
    assert!(oci.token_request(&hub, &basic).is_none());

    // The scope names the repository and the account, before any challenge.
    assert_eq!(
        oci.token_scope(&hub).as_deref(),
        Some("repository:library/alpine:pull\naccount=me")
    );
    assert_eq!(
        oci.token_scope(&ghcr).as_deref(),
        Some("repository:oras-project/oras:pull\naccount=")
    );
    let token = oci
        .token(Document {
            headers: Headers::new(),
            body: Bytes::from_static(br#"{"token":"abc","expires_in":300}"#),
        })
        .unwrap();
    assert_eq!(token.value.expose(), "abc");
}

#[test]
fn a_tag_is_revalidated_by_head_and_recorded_under_its_digest() {
    let oci = cache("");
    let tag = plan(&oci, "/v2/library/alpine/manifests/3.20").unwrap();
    assert_eq!(oci.head_validator(&tag), Some("docker-content-digest"));
    let digest: Digest = HEX.parse().unwrap();
    let alias = oci.digest_key(&tag, &digest).unwrap();
    let by_digest = plan(&oci, &format!("/v2/library/alpine/manifests/sha256:{HEX}")).unwrap();
    assert_eq!(
        alias, by_digest.key,
        "the alias is the digest request's own key"
    );
    // Objects by digest, lists and blobs are neither.
    for target in [
        format!("/v2/library/alpine/manifests/sha256:{HEX}"),
        format!("/v2/library/alpine/blobs/sha256:{HEX}"),
        "/v2/library/alpine/tags/list".to_owned(),
    ] {
        let plan = plan(&oci, &target).unwrap();
        assert_eq!(oci.head_validator(&plan), None, "{target}");
        assert_eq!(oci.digest_key(&plan, &digest), None, "{target}");
    }
    let private = cache("[registries.'ghcr.io']\nusername = 'me'\npassword = 'pw'\n");
    let tag = plan(&private, "/v2/ghcr.io/me/app/manifests/v1").unwrap();
    assert_eq!(
        private.digest_key(&tag, &digest).unwrap(),
        plan(
            &private,
            &format!("/v2/ghcr.io/me/app/manifests/sha256:{HEX}")
        )
        .unwrap()
        .key
    );
}

#[test]
fn errors_are_in_the_specifications_format() {
    let oci = cache("");
    let error = |path: &str, status: u16, message: &str| {
        let document = oci.error_document(path, status, message).unwrap();
        assert_eq!(
            document.headers.get("content-type"),
            Some("application/json")
        );
        let value: serde_json::Value = serde_json::from_slice(&document.body).unwrap();
        let first = &value["errors"][0];
        assert_eq!(first["message"], message);
        first["code"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        error("/v2/a/manifests/latest", 404, "not found"),
        "MANIFEST_UNKNOWN"
    );
    assert_eq!(
        error(&format!("/v2/a/blobs/sha256:{HEX}"), 404, "not found"),
        "BLOB_UNKNOWN"
    );
    assert_eq!(error("/v2/a/tags/list", 404, "not found"), "NAME_UNKNOWN");
    assert_eq!(
        error("/v2/a/blobs/uploads/", 405, "method not allowed"),
        "UNSUPPORTED"
    );
    assert_eq!(
        error("/v2/a/blobs/x", 400, "bad request: not a digest: \"x\""),
        "DIGEST_INVALID"
    );
    assert_eq!(
        error(
            "/v2/a/blobs/sha512:x",
            400,
            "bad request: unsupported digest algorithm"
        ),
        "UNSUPPORTED"
    );
    assert_eq!(
        error(
            "/v2/A/manifests/x",
            400,
            "bad request: not a repository name"
        ),
        "NAME_INVALID"
    );
    assert_eq!(
        error("/v2/a/manifests/x", 502, "bad gateway"),
        "UNAVAILABLE"
    );
    assert_eq!(
        error("/v2/a/manifests/x", 429, "slow down"),
        "TOOMANYREQUESTS"
    );
}

#[test]
fn a_registrys_redirects_may_reach_its_storage_hosts() {
    let oci = cache("");
    let hosts = |target: &str| {
        let plan = plan(&oci, target).unwrap();
        oci.redirect_hosts(&plan.upstreams[0]).to_vec()
    };
    assert_eq!(
        hosts(&format!("/v2/library/alpine/blobs/sha256:{HEX}")),
        ["production.cloudfront.docker.com"]
    );
    assert_eq!(
        hosts(&format!("/v2/ghcr.io/oras-project/oras/blobs/sha256:{HEX}")),
        ["pkg-containers.githubusercontent.com"]
    );
    assert_eq!(
        hosts("/v2/registry.k8s.io/pause/manifests/3.10"),
        ["*.pkg.dev", "cdn.registry.k8s.io", "*.amazonaws.com"]
    );
    assert_eq!(
        hosts("/v2/gcr.io/distroless/static/manifests/latest"),
        Vec::<String>::new()
    );
    let other = UpstreamRequest {
        method: Method::Get,
        url: "https://ghcr.io.example.org/v2/x/manifests/1".to_owned(),
        headers: Headers::new(),
    };
    assert!(
        oci.redirect_hosts(&other).is_empty(),
        "an upstream that only starts like a registry's is not it"
    );
}

#[test]
fn a_repository_the_registry_still_refuses_is_name_unknown() {
    let oci = cache("");
    for (path, status) in [
        ("/v2/library/alpine/manifests/3.20", 401),
        (&*format!("/v2/library/alpine/blobs/sha256:{HEX}"), 403),
    ] {
        let plan = plan(&oci, path).unwrap();
        let refusal = oci.upstream_refused(&plan, status).unwrap();
        assert_eq!(refusal.status, 404, "{path}");
        assert!(
            refusal.message.contains(&format!("answered {status}")),
            "{refusal:?}"
        );
        let document = oci
            .error_document(path, refusal.status, &refusal.message)
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&document.body).unwrap();
        assert_eq!(value["errors"][0]["code"], "NAME_UNKNOWN", "{path}");
    }
}

#[test]
fn a_denylist_reads_a_manifests_repository_and_tag_or_digest() {
    let oci = cache("");
    let artefact = |target: &str| {
        let request = request(Method::Get, target, None);
        let plan = oci.classify(&request).unwrap();
        oci.artefact_version(&request, &plan)
    };
    let pair = |p: &str, v: &str| Some((p.to_owned(), v.to_owned()));
    assert_eq!(
        artefact("/v2/alpine/manifests/3.20"),
        pair("docker.io/library/alpine", "3.20")
    );
    assert_eq!(
        artefact("/v2/ghcr.io/oras-project/oras/manifests/v1.2.0"),
        pair("ghcr.io/oras-project/oras", "v1.2.0")
    );
    assert_eq!(
        artefact(&format!(
            "/v2/ghcr.io/oras-project/oras/manifests/sha256:{HEX}"
        )),
        pair("ghcr.io/oras-project/oras", &format!("sha256:{HEX}"))
    );
    assert_eq!(
        artefact(&format!("/v2/ghcr.io/oras-project/oras/blobs/sha256:{HEX}")),
        None
    );
    assert_eq!(artefact("/v2/ghcr.io/oras-project/oras/tags/list"), None);
    // Tags as written, digests and names in lowercase.
    assert_eq!(oci.version_name("v1.2.0"), "v1.2.0");
    assert_eq!(oci.version_name("SHA256:ABC"), "SHA256:ABC");
    assert_eq!(oci.version_name("sha256:ABC"), "sha256:abc");
    assert_eq!(
        oci.package_name("Docker.io/Library/Alpine"),
        "docker.io/library/alpine"
    );
}

/// brew points bottle downloads at `HOMEBREW_ARTIFACT_DOMAIN`: the cache's URL when ghcr.io is
/// its default registry, or `<url>/v2/ghcr.io` for a cache at the root of its name (brew then
/// swaps only `https://ghcr.io/v2` for it). Under a path prefix, ghcr.io only as a named
/// registry cannot serve brew, so nothing is offered.
#[test]
fn homebrew_is_offered_the_artifact_domain_that_reaches_ghcr() {
    let homebrew = |oci: &Oci, prefix: &str| -> Vec<String> {
        let base = cachedaddy_api::ClientBase::new("https", "cache.example.org", prefix);
        oci.describe(&base)
            .clients
            .into_iter()
            .filter(|client| client.client.starts_with("Homebrew"))
            .map(|client| client.setting)
            .collect()
    };
    let ghcr = cache("default_registry = 'ghcr.io'");
    assert_eq!(
        homebrew(&ghcr, "/"),
        ["HOMEBREW_ARTIFACT_DOMAIN=https://cache.example.org"]
    );
    assert_eq!(
        homebrew(&ghcr, "/homebrew"),
        ["HOMEBREW_ARTIFACT_DOMAIN=https://cache.example.org/homebrew"]
    );
    let hub = cache("");
    assert_eq!(
        homebrew(&hub, "/"),
        ["HOMEBREW_ARTIFACT_DOMAIN=https://cache.example.org/v2/ghcr.io"]
    );
    assert_eq!(homebrew(&hub, "/oci"), Vec::<String>::new());
    let without = cache("[registries.'docker.io']");
    assert_eq!(homebrew(&without, "/"), Vec::<String>::new());
}

#[test]
fn anonymous_manifest_pulls_spend_the_published_pull_limits() {
    let budget = |oci: &Oci, method: Method, path: &str| {
        let mut upstream = plan(oci, path).unwrap().upstreams.remove(0);
        upstream.method = method;
        oci.upstream_budget(&upstream)
    };
    let oci =
        cache("[registries.'docker.io']\n[registries.'public.ecr.aws']\n[registries.'quay.io']\n");
    let hub = budget(&oci, Method::Get, "/v2/library/alpine/manifests/3.20").unwrap();
    assert_eq!(hub.scope, "docker-hub-pulls");
    assert_eq!(hub.requests, Some((100, Duration::from_hours(6))));
    assert_eq!(hub.concurrent, None);
    let digest = format!("/v2/library/alpine/manifests/sha256:{HEX}");
    assert_eq!(budget(&oci, Method::Get, &digest), Some(hub));
    // A HEAD and a blob are not pulls; quay.io publishes no figure.
    assert_eq!(
        budget(&oci, Method::Head, "/v2/library/alpine/manifests/3.20"),
        None
    );
    let blob = format!("/v2/library/alpine/blobs/sha256:{HEX}");
    assert_eq!(budget(&oci, Method::Get, &blob), None);
    assert_eq!(
        budget(&oci, Method::Get, "/v2/quay.io/x/y/manifests/1"),
        None
    );
    let ecr = budget(
        &oci,
        Method::Get,
        "/v2/public.ecr.aws/docker/library/redis/manifests/7",
    )
    .unwrap();
    assert_eq!(ecr.requests, Some((1, Duration::from_secs(1))));
    // With an account, the anonymous figure does not apply.
    let account = cache("[registries.'docker.io']\nusername = 'me'\npassword = 'pw'\n");
    assert_eq!(
        budget(&account, Method::Get, "/v2/library/alpine/manifests/3.20"),
        None
    );
}

#[test]
fn the_stats_count_manifests_blobs_and_lists_apart() {
    let oci = cache("");
    let typed = |target: &str| plan(&oci, target).unwrap().stats_type;
    assert_eq!(typed("/v2/alpine/manifests/3.20"), Some("manifest"));
    assert_eq!(
        typed(&format!("/v2/alpine/manifests/sha256:{HEX}")),
        Some("manifest")
    );
    assert_eq!(
        typed(&format!("/v2/alpine/blobs/sha256:{HEX}")),
        Some("blob")
    );
    assert_eq!(typed("/v2/alpine/tags/list"), Some("tags"));
    assert_eq!(
        typed(&format!("/v2/alpine/referrers/sha256:{HEX}")),
        Some("referrers")
    );
    // The ping asks for no image.
    assert_eq!(typed("/v2/"), None);
}
