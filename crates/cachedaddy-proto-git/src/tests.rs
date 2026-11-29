//! `classify` and the hooks, on requests as git 2.53 sends them (`GIT_TRACE_PACKET` and
//! `GIT_TRACE_CURL`, 2026-11-29) and as GitHub answers them.

use std::time::Duration;

use cachedaddy_api::{
    Bytes, Class, Error, Freshness, Headers, Method, Plan, Protocol as _, Request,
};

use crate::pkt::tests::body;
use crate::{Git, GitConfig};

const OID: &str = "7fd1a60b01f91b314f59955a4e4d4e80d8edf11d";
const REFS: Class = Class::Mutable {
    ttl: Duration::from_mins(1),
};
const PACK: Class = Class::Mutable {
    ttl: Duration::from_hours(1),
};

fn cache(text: &str) -> Git {
    Git::new(toml::from_str::<GitConfig>(text).unwrap())
}

fn request(method: Method, target: &str, headers: &[(&str, &str)], body: Vec<u8>) -> Request {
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
        base_url: "http://cache.example.org/github".to_owned(),
        body: Bytes::from(body),
    }
}

fn get(git: &Git, target: &str, headers: &[(&str, &str)]) -> Result<Plan, Error> {
    git.classify(&request(Method::Get, target, headers, Vec::new()))
}

fn post(git: &Git, target: &str, headers: &[(&str, &str)], body: Vec<u8>) -> Result<Plan, Error> {
    git.classify(&request(Method::Post, target, headers, body))
}

fn header<'a>(plan: &'a Plan, name: &str) -> Option<&'a str> {
    plan.upstreams[0].headers.get(name)
}

fn clone_v2() -> Vec<u8> {
    body(&[
        "command=fetch\n",
        "agent=git/2.53.0-Linux\n",
        "object-format=sha1\n",
        "0001",
        "thin-pack\n",
        "no-progress\n",
        "ofs-delta\n",
        &format!("want {OID}\n"),
        "done\n",
        "0000",
    ])
}

fn ls_refs() -> Vec<u8> {
    body(&[
        "command=ls-refs\n",
        "agent=git/2.53.0-Linux\n",
        "object-format=sha1\n",
        "0001",
        "peel\n",
        "symrefs\n",
        "unborn\n",
        "ref-prefix HEAD\n",
        "0000",
    ])
}

#[test]
fn info_refs_is_mutable_and_keyed_by_the_protocol_version() {
    let git = cache("");
    let v0 = get(
        &git,
        "/octocat/Hello-World/info/refs?service=git-upload-pack",
        &[],
    )
    .unwrap();
    assert_eq!(v0.class, REFS);
    assert_eq!(v0.group.as_deref(), Some("octocat/Hello-World"));
    assert_eq!(v0.upstreams.len(), 1);
    assert_eq!(v0.upstreams[0].method, Method::Get);
    assert_eq!(
        v0.upstreams[0].url,
        "https://github.com/octocat/Hello-World/info/refs?service=git-upload-pack"
    );
    assert_eq!(header(&v0, "git-protocol"), None);
    assert!(git.compressible(&v0));

    let v2 = get(
        &git,
        "/octocat/Hello-World/info/refs?service=git-upload-pack",
        &[("Git-Protocol", "version=2")],
    )
    .unwrap();
    assert_eq!(v2.class, REFS);
    assert_ne!(v2.key, v0.key);
    assert_eq!(header(&v2, "git-protocol"), Some("version=2"));
    assert_eq!(v2.upstreams[0].url, v0.upstreams[0].url);
    assert!(git.compressible(&v2));

    // HEAD as GET; `.git` and nested groups kept as sent, grouped without `.git`.
    let head = git
        .classify(&request(
            Method::Head,
            "/gitlab-org/sub/group/proj.git/info/refs?service=git-upload-pack",
            &[],
            Vec::new(),
        ))
        .unwrap();
    assert_eq!(
        head.upstreams[0].url,
        "https://github.com/gitlab-org/sub/group/proj.git/info/refs?service=git-upload-pack"
    );
    assert_eq!(head.group.as_deref(), Some("gitlab-org/sub/group/proj"));
}

#[test]
fn a_clone_shaped_upload_pack_is_cached_by_its_request() {
    let git = cache("upstream = 'https://git.example.org/scm/'");
    let plan = post(
        &git,
        "/team/app.git/git-upload-pack",
        &[("git-protocol", "version=2")],
        clone_v2(),
    )
    .unwrap();
    assert_eq!(plan.class, PACK);
    assert_eq!(plan.upstreams[0].method, Method::Post);
    assert_eq!(
        plan.upstreams[0].url,
        "https://git.example.org/scm/team/app.git/git-upload-pack"
    );
    assert_eq!(
        header(&plan, "content-type"),
        Some("application/x-git-upload-pack-request")
    );
    assert_eq!(
        header(&plan, "accept"),
        Some("application/x-git-upload-pack-result")
    );
    assert_eq!(header(&plan, "git-protocol"), Some("version=2"));
    assert_eq!(header(&plan, "content-encoding"), None);
    assert_eq!(plan.group.as_deref(), Some("team/app"));
    assert!(!git.compressible(&plan));

    // Another agent: the same key. Another repository: another key.
    let other_agent = String::from_utf8(clone_v2())
        .unwrap()
        .replace("001bagent=git/2.53.0-Linux\n", "0017agent=git/2.30.9-x\n");
    assert_ne!(other_agent.as_bytes(), clone_v2().as_slice());
    let again = post(
        &git,
        "/team/app.git/git-upload-pack",
        &[("git-protocol", "version=2")],
        other_agent.into_bytes(),
    )
    .unwrap();
    assert_eq!(again.key, plan.key);
    let elsewhere = post(
        &git,
        "/team/other.git/git-upload-pack",
        &[("git-protocol", "version=2")],
        clone_v2(),
    )
    .unwrap();
    assert_ne!(elsewhere.key, plan.key);
}

#[test]
fn ls_refs_is_mutable_and_text() {
    let git = cache("refs_ttl = '30s'");
    let plan = post(
        &git,
        "/o/r/git-upload-pack",
        &[("git-protocol", "version=2")],
        ls_refs(),
    )
    .unwrap();
    assert_eq!(
        plan.class,
        Class::Mutable {
            ttl: Duration::from_secs(30)
        }
    );
    assert!(git.compressible(&plan));
    let pack = post(
        &git,
        "/o/r/git-upload-pack",
        &[("git-protocol", "version=2")],
        clone_v2(),
    )
    .unwrap();
    assert_ne!(pack.key, plan.key);
}

#[test]
fn a_gzip_body_goes_upstream_coded_and_keys_as_decoded() {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(&clone_v2()).unwrap();
    let zipped = encoder.finish().unwrap();
    let git = cache("");
    let coded = post(
        &git,
        "/o/r/git-upload-pack",
        &[("git-protocol", "version=2"), ("content-encoding", "gzip")],
        zipped,
    )
    .unwrap();
    assert_eq!(header(&coded, "content-encoding"), Some("gzip"));
    let plain = post(
        &git,
        "/o/r/git-upload-pack",
        &[("git-protocol", "version=2")],
        clone_v2(),
    )
    .unwrap();
    assert_eq!(coded.key, plain.key);
    assert_eq!(coded.class, PACK);
}

#[test]
fn what_cannot_be_cached_is_forwarded() {
    let git = cache("");
    let fetch = body(&[
        "command=fetch\n",
        "0001",
        &format!("want {OID}\n"),
        "have b1b3f9723831141a31a1a7252a213e216ea76e56\n",
        "done\n",
        "0000",
    ]);
    for (headers, body) in [
        (vec![("git-protocol", "version=2")], fetch),
        (vec![], b"0000".to_vec()),
        (vec![], b"not pkt-lines".to_vec()),
        (vec![("content-encoding", "br")], clone_v2()),
    ] {
        let plan = post(&git, "/o/r/git-upload-pack", &headers, body).unwrap();
        assert_eq!(plan.class, Class::PassThrough, "{headers:?}");
        assert_eq!(plan.upstreams.len(), 1);
        assert_eq!(
            plan.upstreams[0].url,
            "https://github.com/o/r/git-upload-pack"
        );
        assert!(!git.compressible(&plan));
        if let Some((_, coding)) = headers.iter().find(|(n, _)| *n == "content-encoding") {
            assert_eq!(header(&plan, "content-encoding"), Some(*coding));
        }
    }
}

#[test]
fn push_is_refused_and_other_paths_are_not_found() {
    let git = cache("");
    for (method, target) in [
        (Method::Get, "/o/r/info/refs?service=git-receive-pack"),
        (Method::Post, "/o/r/git-receive-pack"),
        (Method::Put, "/o/r/info/refs?service=git-upload-pack"),
    ] {
        assert!(
            matches!(
                git.classify(&request(method, target, &[], Vec::new())),
                Err(Error::Unsupported(_))
            ),
            "{method:?} {target}"
        );
    }
    for (method, target) in [
        // The dumb protocol.
        (Method::Get, "/o/r/info/refs"),
        (Method::Get, "/o/r/HEAD"),
        (Method::Get, "/o/r/objects/info/packs"),
        (Method::Get, "/o/r/info/refs?service=git-upload-pack&x=1"),
        (Method::Get, "/o/r/git-upload-pack"),
        (Method::Post, "/o/r/info/refs?service=git-upload-pack"),
        (Method::Get, "/info/refs?service=git-upload-pack"),
        (Method::Get, "//info/refs?service=git-upload-pack"),
        (Method::Get, "/o/../info/refs?service=git-upload-pack"),
        (Method::Get, "/o/./r/info/refs?service=git-upload-pack"),
        (Method::Get, "/o//r/info/refs?service=git-upload-pack"),
        (Method::Post, "/git-upload-pack"),
    ] {
        assert!(
            matches!(
                git.classify(&request(method, target, &[], clone_v2())),
                Err(Error::NotFound)
            ),
            "{method:?} {target}"
        );
    }
}

#[test]
fn a_bad_git_protocol_header_is_refused() {
    let git = cache("");
    for value in ["version=2\r\nx: y", "version 2", &"v".repeat(300)] {
        assert!(matches!(
            get(
                &git,
                "/o/r/info/refs?service=git-upload-pack",
                &[("git-protocol", value)]
            ),
            Err(Error::Invalid(_))
        ));
    }
    let plan = get(
        &git,
        "/o/r/info/refs?service=git-upload-pack",
        &[("git-protocol", "version=2:object-format=sha256")],
    )
    .unwrap();
    assert_eq!(
        header(&plan, "git-protocol"),
        Some("version=2:object-format=sha256")
    );
}

#[test]
fn a_redirected_upload_pack_stays_a_post() {
    // As git's libcurl follows it (CURL_REDIR_POST_ALL): a renamed repository's old name.
    let git = cache("");
    let plan = post(&git, "/o/r/git-upload-pack", &[], clone_v2()).unwrap();
    assert!(git.redirect_keeps_post(&plan.upstreams[0]));
}

#[test]
fn refusals_ttls_and_cache_control() {
    let git = cache("negative_ttl = '5m'");
    assert_eq!(
        cachedaddy_api::Protocol::negative_ttl(&git),
        Duration::from_mins(5)
    );
    let plan = get(&git, "/o/r/info/refs?service=git-upload-pack", &[]).unwrap();
    let unauthorized = git.upstream_refused(&plan, 401).unwrap();
    assert_eq!(unauthorized.status, 404);
    assert_eq!(git.upstream_refused(&plan, 403).unwrap().status, 403);
    for freshness in [
        Freshness::Immutable,
        Freshness::Remaining(Duration::from_secs(9)),
    ] {
        assert_eq!(
            git.cache_control(&plan, freshness, Some("public, max-age=600"))
                .as_deref(),
            Some("no-cache, max-age=0, must-revalidate")
        );
    }
}
