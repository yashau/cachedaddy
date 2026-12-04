//! `classify`, `rewrite`, `dependency` and `resolve`, on documents as the public registries
//! answer them (2026-12-04): registry.terraform.io's download documents name
//! releases.hashicorp.com, registry.opentofu.org's name GitHub releases; registry.terraform.io
//! answers a module's download step with a 204 and `X-Terraform-Get`, registry.opentofu.org
//! with a 200 and a JSON `location`.

use std::time::Duration;

use cachedaddy_api::{
    Bytes, Class, Document, Error, Headers, Method, Plan, Protocol as _, Request, UpstreamRequest,
};
use serde_json::{Value, json};

use crate::{Terraform, TerraformConfig};

const BASE: &str = "https://cache.example.org/terraform";
const NULL_SHA: &str = "9d32ac3619cfc93eb3c4f423492a8e0f79db05fec58e449dee9b2d5873d5f69f";

fn cache(text: &str) -> Terraform {
    Terraform::new(toml::from_str::<TerraformConfig>(text).unwrap())
}

fn plain() -> Terraform {
    cache(
        "git = { 'github.com' = '/github' }\n\
         [[registry]]\nhost = 'registry.example.com'\n\
         modules = 'https://registry.example.com/api/modules'\n\
         download_hosts = ['dl.example.com']\ncredentials = true",
    )
}

fn request(method: Method, target: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), Some(query.to_owned())),
        None => (target.to_owned(), None),
    };
    Request {
        method,
        path,
        query,
        headers: Headers::new(),
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn plan(cache: &Terraform, target: &str) -> Result<Plan, Error> {
    cache.classify(&request(Method::Get, target))
}

fn upstream(plan: &Plan) -> &str {
    assert_eq!(plan.upstreams.len(), 1);
    &plan.upstreams[0].url
}

fn document(fields: &[(&str, &str)], body: &str) -> Document {
    let mut headers = Headers::new();
    for (name, value) in fields {
        headers.append(name, *value);
    }
    Document {
        headers,
        body: Bytes::from(body.to_owned()),
    }
}

fn download_document(os: &str, arch: &str, url: &str, sums: &str) -> Document {
    document(
        &[("content-type", "application/json")],
        &json!({
            "protocols": ["5.0"],
            "os": os,
            "arch": arch,
            "filename": format!("terraform-provider-null_3.2.4_{os}_{arch}.zip"),
            "download_url": url,
            "shasums_url": sums,
            "shasums_signature_url": format!("{sums}.72D7468F.sig"),
            "shasum": NULL_SHA,
            "signing_keys": {"gpg_public_keys": [{"key_id": "34365D9472D7468F"}]}
        })
        .to_string(),
    )
}

const NULL: &str = "/providers/registry.terraform.io/hashicorp/null";
const RELEASES: &str = "https://releases.hashicorp.com/terraform-provider-null/3.2.4";

#[test]
fn provider_documents_are_planned_from_the_registry_protocol() {
    let tf = plain();
    let index = plan(&tf, &format!("{NULL}/index.json")).unwrap();
    assert_eq!(
        upstream(&index),
        "https://registry.terraform.io/v1/providers/hashicorp/null/versions"
    );
    assert_eq!(
        index.class,
        Class::Mutable {
            ttl: Duration::from_mins(10)
        }
    );
    assert!(index.rewrite);
    assert_eq!(
        index.group.as_deref(),
        Some("registry.terraform.io/hashicorp/null")
    );
    assert!(tf.compressible(&index));

    let download = plan(&tf, &format!("{NULL}/3.2.4/download/darwin/arm64")).unwrap();
    assert_eq!(
        upstream(&download),
        "https://registry.terraform.io/v1/providers/hashicorp/null/3.2.4/download/darwin/arm64"
    );
    assert_eq!(
        download.class,
        Class::Mutable {
            ttl: Duration::from_hours(24)
        }
    );
    assert!(!download.rewrite);

    let tofu = plan(
        &tf,
        "/providers/registry.opentofu.org/hashicorp/null/index.json",
    )
    .unwrap();
    assert_eq!(
        upstream(&tofu),
        "https://registry.opentofu.org/v1/providers/hashicorp/null/versions"
    );

    for dependent in [
        format!("{NULL}/3.2.4.json"),
        format!("{NULL}/3.2.4/terraform-provider-null_3.2.4_linux_arm64.zip"),
    ] {
        let planned = plan(&tf, &dependent).unwrap();
        assert_eq!(planned.class, Class::Dependent, "{dependent}");
        assert_eq!(planned.upstreams.len(), 0);
    }
    assert_eq!(
        tf.dependency(&request(Method::Get, &format!("{NULL}/3.2.4.json")))
            .unwrap(),
        format!("{NULL}/3.2.4/download/linux/amd64")
    );
    assert_eq!(
        tf.dependency(&request(
            Method::Get,
            &format!("{NULL}/3.2.4/terraform-provider-null_3.2.4_linux_arm64.zip")
        ))
        .unwrap(),
        format!("{NULL}/3.2.4/download/linux/arm64")
    );
}

#[test]
fn unknown_paths_registries_and_writes_are_refused() {
    let tf = plain();
    for target in [
        "/providers/registry.unknown.example/hashicorp/null/index.json",
        "/providers/registry.terraform.io/hashicorp/null",
        "/v1/providers/hashicorp/null/versions",
        "/.well-known/terraform.json",
        "/index.json",
    ] {
        assert!(
            matches!(plan(&tf, target), Err(Error::NotFound)),
            "{target}"
        );
    }
    assert!(matches!(
        tf.classify(&request(Method::Put, &format!("{NULL}/index.json"))),
        Err(Error::Unsupported(_))
    ));
    assert!(
        tf.classify(&request(Method::Head, &format!("{NULL}/index.json")))
            .is_ok()
    );
}

#[test]
fn index_json_lists_the_registry_s_versions() {
    let tf = plain();
    let listing = document(
        &[("content-type", "application/json")],
        r#"{"id":"hashicorp/null","versions":[{"version":"3.2.4","protocols":["5.0"],
            "platforms":[{"os":"linux","arch":"amd64"}]},{"version":"3.2.3"}],"warnings":null}"#,
    );
    let written = tf
        .rewrite(
            &request(Method::Get, &format!("{NULL}/index.json")),
            listing,
        )
        .unwrap();
    assert_eq!(
        written.headers.get("content-type"),
        Some("application/json")
    );
    let body: Value = serde_json::from_slice(&written.body).unwrap();
    assert_eq!(body, json!({"versions": {"3.2.3": {}, "3.2.4": {}}}));
}

#[test]
fn a_version_s_packages_come_from_its_checksum_file() {
    let tf = plain();
    let version = request(Method::Get, &format!("{NULL}/3.2.4.json"));
    let sums = format!("{RELEASES}/terraform-provider-null_3.2.4_SHA256SUMS");
    let planned = tf
        .resolve(
            &version,
            download_document(
                "linux",
                "amd64",
                &format!("{RELEASES}/terraform-provider-null_3.2.4_linux_amd64.zip"),
                &sums,
            ),
        )
        .unwrap();
    assert_eq!(upstream(&planned), sums);
    assert_eq!(planned.key.as_str(), format!("{NULL}/3.2.4.json"));
    assert!(planned.rewrite);
    assert!(tf.compressible(&planned));
    assert_eq!(
        planned.class,
        Class::Mutable {
            ttl: Duration::from_hours(24)
        }
    );
    let file = document(
        &[("content-type", "text/plain")],
        &format!(
            "7b9c7b16f118fbc2b05a983817b8ce2f86df125857966ad356353baf4bff5c0a  terraform-provider-null_3.2.4_darwin_amd64.zip\n\
             {NULL_SHA}  terraform-provider-null_3.2.4_linux_amd64.zip\n\
             78d5eefdd9e494defcb3c68d282b8f96630502cac21d1ea161f53cfe9bb483b3  terraform-provider-null_3.2.4_manifest.json\n"
        ),
    );
    let written = tf.rewrite(&version, file).unwrap();
    assert_eq!(
        written.headers.get("content-type"),
        Some("application/json")
    );
    let body: Value = serde_json::from_slice(&written.body).unwrap();
    assert_eq!(
        body,
        json!({"archives": {
            "darwin_amd64": {
                "url": "3.2.4/terraform-provider-null_3.2.4_darwin_amd64.zip",
                "hashes": ["zh:7b9c7b16f118fbc2b05a983817b8ce2f86df125857966ad356353baf4bff5c0a"]
            },
            "linux_amd64": {
                "url": "3.2.4/terraform-provider-null_3.2.4_linux_amd64.zip",
                "hashes": [format!("zh:{NULL_SHA}")]
            }
        }})
    );
    // Each link is a path the cache serves.
    let link = format!("{NULL}/3.2.4/terraform-provider-null_3.2.4_darwin_amd64.zip");
    assert_eq!(plan(&tf, &link).unwrap().class, Class::Dependent);
}

#[test]
fn without_its_linux_amd64_document_a_version_lists_its_platforms() {
    let tf = plain();
    let version = request(Method::Get, &format!("{NULL}/3.2.4.json"));
    let fallback = tf.unresolved(&version).unwrap();
    assert_eq!(
        upstream(&fallback),
        "https://registry.terraform.io/v1/providers/hashicorp/null/versions"
    );
    assert_eq!(
        fallback.key.as_str(),
        format!("{NULL}/3.2.4.json?platforms")
    );
    assert!(fallback.rewrite);
    let listing = document(
        &[],
        r#"{"versions":[{"version":"3.2.4","platforms":[{"os":"darwin","arch":"arm64"}]}]}"#,
    );
    let body: Value = serde_json::from_slice(&tf.rewrite(&version, listing).unwrap().body).unwrap();
    assert_eq!(
        body,
        json!({"archives": {"darwin_arm64": {
            "url": "3.2.4/terraform-provider-null_3.2.4_darwin_arm64.zip"
        }}})
    );
    let package = format!("{NULL}/3.2.4/terraform-provider-null_3.2.4_linux_arm64.zip");
    assert_eq!(tf.unresolved(&request(Method::Get, &package)), None);
}

#[test]
fn a_package_is_fetched_from_its_download_url_and_verified() {
    let tf = plain();
    let target = format!("{NULL}/3.2.4/terraform-provider-null_3.2.4_linux_amd64.zip");
    let package = request(Method::Get, &target);
    let zip = format!("{RELEASES}/terraform-provider-null_3.2.4_linux_amd64.zip");
    let sums = format!("{RELEASES}/terraform-provider-null_3.2.4_SHA256SUMS");
    let planned = tf
        .resolve(&package, download_document("linux", "amd64", &zip, &sums))
        .unwrap();
    assert_eq!(planned.class, Class::Immutable);
    assert_eq!(upstream(&planned), zip);
    assert_eq!(planned.key.as_str(), target);
    assert_eq!(planned.expected_digest, Some(NULL_SHA.parse().unwrap()));
    assert!(!planned.rewrite);
    assert!(!tf.compressible(&planned));

    // A relative download URL is resolved against the download document's own URL.
    let relative = tf
        .resolve(
            &package,
            download_document("linux", "amd64", "../../../files/null.zip", &sums),
        )
        .unwrap();
    assert_eq!(
        upstream(&relative),
        "https://registry.terraform.io/v1/providers/hashicorp/null/files/null.zip"
    );

    // OpenTofu's registry links GitHub releases, which redirect to their asset host.
    let tofu = request(
        Method::Get,
        "/providers/registry.opentofu.org/hashicorp/null/3.2.4/terraform-provider-null_3.2.4_linux_amd64.zip",
    );
    let github = "https://github.com/opentofu/terraform-provider-null/releases/download/v3.2.4";
    let planned = tf
        .resolve(
            &tofu,
            download_document(
                "linux",
                "amd64",
                &format!("{github}/terraform-provider-null_3.2.4_linux_amd64.zip"),
                &format!("{github}/terraform-provider-null_3.2.4_SHA256SUMS"),
            ),
        )
        .unwrap();
    assert_eq!(
        tf.redirect_hosts(&planned.upstreams[0]),
        ["release-assets.githubusercontent.com"]
    );
    assert!(!tf.upstream_credentials(&planned.upstreams[0]));
}

/// A fuzz finding (`proto_terraform`): a download document's URL holding a byte no URI may hold
/// (here a backtick) was planned as it was, an upstream request no HTTP client can send. It is
/// sent percent-encoded, as a Terraform client's URL library sends it; a `%` that starts no
/// escape is refused, as that library refuses it.
#[test]
fn a_download_url_is_sent_percent_encoded() {
    let tf = plain();
    let tofu = request(
        Method::Get,
        "/providers/registry.opentofu.org/hashicorp/null/3.2.4/terraform-provider-null_3.2.4_linux_amd64.zip",
    );
    let github = "https://github.com/opentofu/terraform-provider-null/releases/download/v3.2.4";
    let resolve = |url: &str| {
        tf.resolve(
            &tofu,
            download_document("linux", "amd64", url, "../../../files/SHA256SUMS"),
        )
    };
    for (url, sent) in [
        (
            "/terraform-provider-null_3.2.4_linux_`md64.zip",
            "/terraform-provider-null_3.2.4_linux_%60md64.zip",
        ),
        (
            "/null%20{3}.zip?a=<b>|c^",
            "/null%20%7B3%7D.zip?a=%3Cb%3E%7Cc%5E",
        ),
        ("/null.zip?a=b/c?d:e@f", "/null.zip?a=b/c?d:e@f"),
    ] {
        let planned = resolve(&format!("{github}{url}")).unwrap();
        assert_eq!(upstream(&planned), format!("{github}{sent}"), "{url}");
    }
    for url in ["/null%zz.zip", "/null%4", "/null.zip?a=%"] {
        assert!(
            matches!(resolve(&format!("{github}{url}")), Err(Error::Invalid(_))),
            "{url}"
        );
    }
}

#[test]
fn a_download_document_naming_another_host_or_platform_is_refused() {
    let tf = plain();
    let package = request(
        Method::Get,
        &format!("{NULL}/3.2.4/terraform-provider-null_3.2.4_linux_amd64.zip"),
    );
    let sums = format!("{RELEASES}/terraform-provider-null_3.2.4_SHA256SUMS");
    for (document, why) in [
        (
            download_document("linux", "amd64", "https://evil.example.net/null.zip", &sums),
            "not one of the registry's download_hosts",
        ),
        (
            download_document("darwin", "amd64", &format!("{RELEASES}/x.zip"), &sums),
            "another platform",
        ),
        (
            document(
                &[],
                r#"{"download_url": "https://releases.hashicorp.com/x.zip"}"#,
            ),
            "no shasum",
        ),
        (document(&[], "<html>"), "not JSON"),
    ] {
        match tf.resolve(&package, document) {
            Err(Error::Invalid(message)) => assert!(message.contains(why), "{message}"),
            other => panic!("{why}: {other:?}"),
        }
    }
    let version = request(Method::Get, &format!("{NULL}/3.2.4.json"));
    assert!(matches!(
        tf.resolve(
            &version,
            download_document(
                "linux",
                "amd64",
                "x.zip",
                "ftp://releases.hashicorp.com/sums"
            )
        ),
        Err(Error::Invalid(_))
    ));
}

const VPC: &str = "/modules/registry.terraform.io/terraform-aws-modules/vpc/aws";
const VPC_GIT: &str = "git::https://github.com/terraform-aws-modules/terraform-aws-vpc?ref=26c38a66f12e7c6c93b6a2ba127ad68981a48671";

#[test]
fn module_versions_and_download_steps_are_planned_from_the_registry() {
    let tf = plain();
    let versions = plan(&tf, &format!("{VPC}/versions")).unwrap();
    assert_eq!(
        upstream(&versions),
        "https://registry.terraform.io/v1/modules/terraform-aws-modules/vpc/aws/versions"
    );
    assert!(!versions.rewrite);
    assert!(tf.compressible(&versions));
    let download = plan(&tf, &format!("{VPC}/6.0.1/download")).unwrap();
    assert_eq!(
        upstream(&download),
        "https://registry.terraform.io/v1/modules/terraform-aws-modules/vpc/aws/6.0.1/download"
    );
    assert!(download.rewrite);
    assert!(!tf.compressible(&download));
    assert!(
        !tf.upstream_credentials(&download.upstreams[0]),
        "a public registry gets no credentials"
    );
    assert_eq!(tf.stored_fields(), ["x-terraform-get"]);
    let own = plan(&tf, "/modules/registry.example.com/acme/net/aws/versions").unwrap();
    assert_eq!(
        upstream(&own),
        "https://registry.example.com/api/modules/acme/net/aws/versions"
    );
}

fn location(written: &Document) -> (String, String) {
    let body: Value = serde_json::from_slice(&written.body).unwrap();
    (
        body["location"].as_str().unwrap().to_owned(),
        written.headers.get("x-terraform-get").unwrap().to_owned(),
    )
}

#[test]
fn a_git_location_points_at_the_git_cache_in_either_answer() {
    let tf = plain();
    let step = request(Method::Get, &format!("{VPC}/6.0.1/download"));
    let cached = "git::https://cache.example.org/github/terraform-aws-modules/terraform-aws-vpc?ref=26c38a66f12e7c6c93b6a2ba127ad68981a48671";
    // registry.terraform.io: a 204, the location in the field.
    let terraform = tf
        .rewrite(&step, document(&[("x-terraform-get", VPC_GIT)], ""))
        .unwrap();
    assert_eq!(location(&terraform), (cached.to_owned(), cached.to_owned()));
    assert_eq!(
        terraform.headers.get("content-type"),
        Some("application/json")
    );
    // registry.opentofu.org: a 200 and a JSON body.
    let tofu = tf
        .rewrite(
            &step,
            document(
                &[("content-type", "application/octet-stream")],
                &format!("{{\n  \"location\": \"{VPC_GIT}\"\n}}"),
            ),
        )
        .unwrap();
    assert_eq!(location(&tofu).0, cached);
    // Written again, it says the same.
    assert_eq!(
        location(&tf.rewrite(&step, tofu.clone()).unwrap()),
        location(&tofu)
    );
    // No git cache for the host: left as it is.
    let bare = cache("");
    let left = bare
        .rewrite(&step, document(&[("x-terraform-get", VPC_GIT)], ""))
        .unwrap();
    assert_eq!(location(&left), (VPC_GIT.to_owned(), VPC_GIT.to_owned()));
    // An absolute git cache URL.
    let other = cache("git = { 'github.com' = 'https://git.example.org/gh' }")
        .rewrite(&step, document(&[("x-terraform-get", VPC_GIT)], ""))
        .unwrap();
    assert!(
        location(&other)
            .0
            .starts_with("git::https://git.example.org/gh/terraform-aws-modules/"),
        "{other:?}"
    );
    for bad in [
        document(&[], ""),
        document(&[], "{}"),
        document(&[], "<html>"),
    ] {
        assert!(matches!(tf.rewrite(&step, bad), Err(Error::Invalid(_))));
    }
}

const NET: &str = "/modules/registry.example.com/acme/net/aws";

#[test]
fn an_archive_location_is_served_by_the_cache() {
    let tf = plain();
    let step = request(Method::Get, &format!("{NET}/1.0.0/download"));
    let original = "./net-1.0.0.tar.gz//modules/vpc?archive=tar.gz";
    let written = tf
        .rewrite(&step, document(&[("x-terraform-get", original)], ""))
        .unwrap();
    let hash = crate::module::hash(original);
    let link =
        format!("{BASE}{NET}/1.0.0/archive/{hash}/net-1.0.0.tar.gz//modules/vpc?archive=tar.gz");
    assert_eq!(location(&written), (link.clone(), link));
    assert_eq!(
        written.headers.get("x-cachedaddy-upstream-get"),
        Some(original)
    );

    // The client asks for the link without its subdirectory and with go-getter's own query.
    let target = format!("{NET}/1.0.0/archive/{hash}/net-1.0.0.tar.gz?terraform-get=1");
    let archive = request(Method::Get, &target);
    assert_eq!(plan(&tf, &target).unwrap().class, Class::Dependent);
    assert_eq!(
        tf.dependency(&archive).unwrap(),
        format!("{NET}/1.0.0/download")
    );
    let planned = tf.resolve(&archive, written.clone()).unwrap();
    assert_eq!(planned.class, Class::Immutable);
    assert_eq!(
        upstream(&planned),
        "https://registry.example.com/api/modules/acme/net/aws/1.0.0/net-1.0.0.tar.gz"
    );
    assert_eq!(
        planned.key.as_str(),
        format!("{NET}/1.0.0/archive/{hash}/net-1.0.0.tar.gz")
    );
    assert_eq!(planned.expected_digest, None);

    // A link made from an older location names nothing.
    let stale = request(
        Method::Get,
        &format!("{NET}/1.0.0/archive/0000000000000000/net-1.0.0.tar.gz"),
    );
    assert!(matches!(
        tf.resolve(&stale, written.clone()),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        tf.resolve(&archive, document(&[], "")),
        Err(Error::NotFound)
    ));
}

#[test]
fn an_archive_on_a_download_host_is_verified_by_its_checksum_argument() {
    let tf = plain();
    let step = request(Method::Get, &format!("{NET}/1.0.0/download"));
    let original = format!("https://dl.example.com/net.zip?checksum=sha256:{NULL_SHA}");
    let written = tf
        .rewrite(
            &step,
            document(&[], &json!({ "location": original }).to_string()),
        )
        .unwrap();
    let hash = crate::module::hash(&original);
    assert_eq!(
        location(&written).0,
        format!("{BASE}{NET}/1.0.0/archive/{hash}/net.zip?checksum=sha256:{NULL_SHA}")
    );
    let archive = request(Method::Get, &format!("{NET}/1.0.0/archive/{hash}/net.zip"));
    let planned = tf.resolve(&archive, written).unwrap();
    assert_eq!(upstream(&planned), "https://dl.example.com/net.zip");
    assert_eq!(planned.expected_digest, Some(NULL_SHA.parse().unwrap()));
    assert!(!tf.upstream_credentials(&planned.upstreams[0]));

    // A host the registry does not download from is left where it is.
    for elsewhere in [
        "https://evil.example.net/net.zip",
        "s3::https://s3.amazonaws.com/bucket/net.zip",
    ] {
        let left = tf
            .rewrite(&step, document(&[("x-terraform-get", elsewhere)], ""))
            .unwrap();
        assert_eq!(location(&left).0, elsewhere);
    }
}

#[test]
fn credentials_go_to_the_credited_registry_apis_alone() {
    let tf = plain();
    let to = |url: &str| UpstreamRequest {
        method: Method::Get,
        url: url.to_owned(),
        headers: Headers::new(),
    };
    assert!(!tf.upstream_credentials(&to(
        "https://registry.opentofu.org/v1/providers/hashicorp/null/versions"
    )));
    assert!(tf.upstream_credentials(&to(
        "https://registry.example.com/api/modules/acme/net/aws/versions"
    )));
    assert!(!tf.upstream_credentials(&to("https://registry.example.com/api/modulesx/a")));
    assert!(!tf.upstream_credentials(&to("https://releases.hashicorp.com/x.zip")));
    assert_eq!(
        tf.redirect_hosts(&to("https://releases.hashicorp.com/x.zip"))
            .len(),
        0
    );
}
