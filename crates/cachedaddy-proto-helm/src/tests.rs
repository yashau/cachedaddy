//! `classify` and `rewrite`, on indexes as public repositories publish them (2026-11-30):
//! charts.jetstack.io (relative `urls`), kubernetes.github.io/ingress-nginx and
//! prometheus-community.github.io (GitHub release assets), in `helm repo index`'s layout.

use std::time::Duration;

use cachedaddy_api::{
    Bytes, Class, Document, Error, Headers, Method, Plan, Protocol as _, Request,
};

use crate::{Helm, HelmConfig};

const BASE: &str = "http://cache.example.org/helm/jetstack";
const DIGEST: &str = "3eff0bd18151d6e6b1c441463410571443dda1ac78292cb189346628de784f0c";

fn cache(text: &str) -> Helm {
    Helm::new(toml::from_str::<HelmConfig>(text).unwrap())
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

fn get(helm: &Helm, target: &str) -> Result<Plan, Error> {
    helm.classify(&request(Method::Get, target))
}

fn rewrite(helm: &Helm, index: &str) -> Result<String, Error> {
    let mut headers = Headers::new();
    headers.append("content-type", "text/yaml; charset=utf-8");
    let document = helm.rewrite(
        &request(Method::Get, "/index.yaml"),
        Document {
            headers,
            body: Bytes::copy_from_slice(index.as_bytes()),
        },
    )?;
    assert_eq!(
        document.headers.get("content-type"),
        Some("text/yaml; charset=utf-8")
    );
    Ok(String::from_utf8(document.body.to_vec()).unwrap())
}

/// An index in `helm repo index`'s layout, keys sorted: `digest` before `urls`.
const JETSTACK: &str = r#"apiVersion: v1
entries:
  cert-manager:
  - annotations:
      artifacthub.io/category: security
      artifacthub.io/license: Apache-2.0
    apiVersion: v2
    appVersion: v1.21.3
    created: "2026-11-18T10:21:13.512214Z"
    description: A Helm chart for cert-manager
    digest: 3eff0bd18151d6e6b1c441463410571443dda1ac78292cb189346628de784f0c
    home: https://cert-manager.io
    icon: https://raw.githubusercontent.com/cert-manager/community/4d35a69437d21b76322157e6284be4cd64e6d2b7/logo/logo-small.png
    keywords:
    - cert-manager
    name: cert-manager
    sources:
    - https://github.com/cert-manager/cert-manager
    urls:
    - charts/cert-manager-v1.21.3.tgz
    version: v1.21.3
  - apiVersion: v1
    created: "2019-01-10T10:21:13Z"
    description: An old version without a digest
    name: cert-manager
    urls:
    - 'https://charts.jetstack.io/charts/cert-manager-v0.5.2.tgz'
    - "https://mirror.example.net/cert-manager-v0.5.2.tgz"
    version: v0.5.2
generated: "2026-11-30T05:00:00.000000Z"
serverInfo: {}
"#;

#[test]
fn the_index_is_mutable_compressible_and_rewritten() {
    let helm = cache("upstream = 'https://charts.jetstack.io'\nindex_ttl = '5m'");
    let plan = get(&helm, "/index.yaml").unwrap();
    assert_eq!(
        plan.class,
        Class::Mutable {
            ttl: Duration::from_mins(5)
        }
    );
    assert!(plan.rewrite);
    assert_eq!(plan.key.as_str(), "/index.yaml");
    assert_eq!(
        plan.upstreams[0].url,
        "https://charts.jetstack.io/index.yaml"
    );
    assert_eq!(plan.upstreams[0].method, Method::Get);
    assert!(helm.compressible(&plan));
    assert!(helm.upstream_credentials(&plan.upstreams[0]));
    let head = helm
        .classify(&request(Method::Head, "/index.yaml"))
        .unwrap();
    assert_eq!(head.key, plan.key);
}

#[test]
fn chart_urls_point_at_the_cache_and_nothing_else_changes() {
    let helm = cache("upstream = 'https://charts.jetstack.io'");
    let rewritten = rewrite(&helm, JETSTACK).unwrap();
    let relative = format!(
        "{BASE}/charts/cert-manager/{DIGEST}/https/charts.jetstack.io/charts/cert-manager-v1.21.3.tgz"
    );
    let old = format!(
        "{BASE}/charts/cert-manager/-/https/charts.jetstack.io/charts/cert-manager-v0.5.2.tgz"
    );
    let expected = JETSTACK
        .replace(
            "- charts/cert-manager-v1.21.3.tgz",
            &format!("- \"{relative}\""),
        )
        .replace(
            "- 'https://charts.jetstack.io/charts/cert-manager-v0.5.2.tgz'",
            &format!("- \"{old}\""),
        );
    // The mirror on a host the cache does not fetch from stays as it is, and so does every
    // other byte (home, icon and sources URLs too).
    assert_eq!(rewritten, expected);

    // Each link is a request the cache serves.
    let plan = get(&helm, relative.strip_prefix(BASE).unwrap()).unwrap();
    assert_eq!(plan.class, Class::Immutable);
    assert_eq!(plan.expected_digest, Some(DIGEST.parse().unwrap()));
    assert_eq!(
        plan.upstreams[0].url,
        "https://charts.jetstack.io/charts/cert-manager-v1.21.3.tgz"
    );
    assert_eq!(plan.group.as_deref(), Some("cert-manager"));
    assert!(!plan.rewrite);
    assert!(!helm.compressible(&plan));
    assert!(helm.upstream_credentials(&plan.upstreams[0]));
    let unverified = get(&helm, old.strip_prefix(BASE).unwrap()).unwrap();
    assert_eq!(unverified.class, Class::Immutable);
    assert_eq!(unverified.expected_digest, None);

    // Its provenance file: the same URL with `.prov`, not verified against the chart's digest,
    // one object whatever digest its link carries.
    let prov = get(
        &helm,
        &format!("{}.prov", relative.strip_prefix(BASE).unwrap()),
    )
    .unwrap();
    assert_eq!(prov.class, Class::Immutable);
    assert_eq!(prov.expected_digest, None);
    assert_eq!(
        prov.upstreams[0].url,
        "https://charts.jetstack.io/charts/cert-manager-v1.21.3.tgz.prov"
    );
    let prov_unverified = get(
        &helm,
        &format!("{}.prov", old.strip_prefix(BASE).unwrap()).replace("v0.5.2", "v1.21.3"),
    )
    .unwrap();
    assert_eq!(prov_unverified.key, prov.key);
}

#[test]
fn github_pages_repositories_fetch_release_assets_from_github() {
    let helm = cache("upstream = 'https://kubernetes.github.io/ingress-nginx'");
    let index = format!(
        "apiVersion: v1\nentries:\n  ingress-nginx:\n  - digest: {DIGEST}\n    name: ingress-nginx\n    urls:\n    - https://github.com/kubernetes/ingress-nginx/releases/download/helm-chart-4.15.1/ingress-nginx-4.15.1.tgz\n    version: 4.15.1\n"
    );
    let rewritten = rewrite(&helm, &index).unwrap();
    let link = format!(
        "{BASE}/charts/ingress-nginx/{DIGEST}/https/github.com/kubernetes/ingress-nginx/releases/download/helm-chart-4.15.1/ingress-nginx-4.15.1.tgz"
    );
    assert!(
        rewritten.contains(&format!("    - \"{link}\"\n")),
        "{rewritten}"
    );
    let plan = get(&helm, link.strip_prefix(BASE).unwrap()).unwrap();
    assert_eq!(
        plan.upstreams[0].url,
        "https://github.com/kubernetes/ingress-nginx/releases/download/helm-chart-4.15.1/ingress-nginx-4.15.1.tgz"
    );
    // GitHub's redirect to its release storage is followed; the repository's credentials do
    // not go to github.com.
    assert_eq!(
        helm.redirect_hosts(&plan.upstreams[0]),
        ["release-assets.githubusercontent.com"]
    );
    assert!(!helm.upstream_credentials(&plan.upstreams[0]));
    let index_plan = get(&helm, "/index.yaml").unwrap();
    assert_eq!(
        helm.redirect_hosts(&index_plan.upstreams[0]),
        &[] as &[String]
    );
    assert!(helm.upstream_credentials(&index_plan.upstreams[0]));
}

#[test]
fn json_indexes_flow_style_and_digests_after_urls_are_rewritten() {
    let helm = cache("upstream = 'https://charts.example.org/stable'");
    let index = format!(
        r#"{{"apiVersion":"v1","entries":{{"a":[{{"name":"a","urls":["a-1.tgz", "https://charts.example.org/x/a-1.tgz"],"digest":"{DIGEST}","version":"1"}}],"b":[]}}}}"#
    );
    let rewritten = rewrite(&helm, &index).unwrap();
    let value: serde_json::Value = serde_json::from_str(&rewritten).unwrap();
    assert_eq!(
        value["entries"]["a"][0]["urls"],
        serde_json::json!([
            format!("{BASE}/charts/a/{DIGEST}/https/charts.example.org/stable/a-1.tgz"),
            format!("{BASE}/charts/a/{DIGEST}/https/charts.example.org/x/a-1.tgz"),
        ])
    );
    assert_eq!(value["entries"]["a"][0]["digest"], DIGEST);
    // Non-ASCII text before a link moves nothing out of place.
    let index = format!(
        "apiVersion: v1\nentries:\n  é:\n  - description: \"ünïcødé — ✓\"\n    digest: {DIGEST}\n    urls:\n    - c-1.tgz\n  c:\n  - description: \"ünïcødé — ✓\"\n    digest: {DIGEST}\n    urls:\n    - c-1.tgz\n"
    );
    let rewritten = rewrite(&helm, &index).unwrap();
    assert!(rewritten.contains("  é:\n  - description: \"ünïcødé — ✓\"\n    digest:"));
    assert!(
        rewritten.contains("    - c-1.tgz\n  c:"),
        "a chart name the cache cannot link stays: {rewritten}"
    );
    assert!(rewritten.ends_with(&format!(
        "    - \"{BASE}/charts/c/{DIGEST}/https/charts.example.org/stable/c-1.tgz\"\n"
    )));
}

/// Found by the `proto_helm` fuzz target: an empty `urls` item (`-` alone, a null) has an empty
/// span. It was taken for a link, and the cache URL written straight after the `-`
/// (`-"http..."`) made the index no longer YAML.
#[test]
fn an_empty_url_item_is_left_as_it_is() {
    let helm = cache("upstream = 'https://charts.example.org/stable'");
    let index = format!(
        "apiVersion: v1\nentries:\n  a:\n  - name: a\n    digest: {DIGEST}\n    urls:\n    -\n    - a-1.tgz\n    version: 1.0.0\n"
    );
    let rewritten = rewrite(&helm, &index).unwrap();
    assert!(
        rewritten.contains(&format!(
            "    urls:\n    -\n    - \"{BASE}/charts/a/{DIGEST}/https/charts.example.org/stable/a-1.tgz\"\n"
        )),
        "{rewritten}"
    );
    // Still an index: it reads, and rewrites, again.
    rewrite(&helm, &rewritten).unwrap();
}

#[test]
fn an_index_that_is_not_yaml_is_refused() {
    let helm = cache("upstream = 'https://charts.example.org'");
    for bad in [
        "entries: [unclosed",
        "a: b: c",
        "entries:\n  a: \"unterminated\n",
    ] {
        assert!(
            matches!(rewrite(&helm, bad), Err(Error::Invalid(_))),
            "{bad:?}"
        );
    }
    let mut headers = Headers::new();
    headers.append("content-type", "text/yaml");
    assert!(matches!(
        helm.rewrite(
            &request(Method::Get, "/index.yaml"),
            Document {
                headers,
                body: Bytes::from_static(b"\xff\xfe"),
            }
        ),
        Err(Error::Invalid(_))
    ));
    // An index without entries is served as it is.
    assert_eq!(
        rewrite(&helm, "apiVersion: v1\nentries: {}\n").unwrap(),
        "apiVersion: v1\nentries: {}\n"
    );
}

#[test]
fn other_paths_hosts_and_methods_are_refused() {
    let helm =
        cache("upstream = 'https://charts.example.org'\nchart_hosts = ['*.cdn.example.net']");
    let ok = format!("/charts/a/{DIGEST}/https/eu.cdn.example.net/a-1.tgz");
    assert!(get(&helm, &ok).is_ok());
    for target in [
        "/",
        "/index.json",
        "/a-1.tgz",
        "/charts/a-1.tgz",
        &format!("/charts/a/{DIGEST}/https/cdn.example.net/a-1.tgz"),
        &format!("/charts/a/{DIGEST}/https/github.com/a-1.tgz"),
        &format!("/charts/a/{DIGEST}/ftp/charts.example.org/a-1.tgz"),
        &format!(
            "/charts/a/{}/https/charts.example.org/a-1.tgz",
            DIGEST.to_uppercase()
        ),
        "/charts/a/abc/https/charts.example.org/a-1.tgz",
        &format!("/charts/a/{DIGEST}/https/charts.example.org/x/../a-1.tgz"),
        &format!("/charts/a/{DIGEST}/https/u@charts.example.org/a-1.tgz"),
        &format!("/charts/../{DIGEST}/https/charts.example.org/a-1.tgz"),
        &format!("/charts/a/{DIGEST}/https"),
    ] {
        assert!(
            matches!(get(&helm, target), Err(Error::NotFound)),
            "{target}"
        );
    }
    for method in [Method::Post, Method::Put] {
        assert!(matches!(
            helm.classify(&request(method, &ok)),
            Err(Error::Unsupported(_))
        ));
    }
}
