use std::time::Duration;

use cachedaddy_api::{
    Algorithm, Bytes, Checksum, Class, Document, Error, Headers, Method, Plan, Protocol, Request,
};

use crate::{Conan, ConanConfig};

const BASE: &str = "http://cache.test/conan";

/// zlib 1.3.1's recipe on `ConanCenter`.
const RECIPE: &str = "/v2/conans/zlib/1.3.1/_/_";
const RREV: &str = "cac0f6daea041b0ccf42934163defb20";
const PACKAGE: &str = "c81087b06d1a5beef0ad711fc32d45f7a425a8f3";
const PREV: &str = "d3a7706ae25c74b78bafbb0b63cb5dcf";

/// The protocol of every test, on `ConanCenter` (Miri runs these too).
fn conan() -> &'static Conan {
    static CONAN: std::sync::LazyLock<Conan> =
        std::sync::LazyLock::new(|| Conan::new(ConanConfig::default()));
    &CONAN
}

fn request(method: Method, path: &str, query: Option<&str>) -> Request {
    Request {
        method,
        path: path.to_owned(),
        query: query.map(str::to_owned),
        headers: Headers::new(),
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn plan_of(path: &str, query: Option<&str>) -> Plan {
    conan()
        .classify(&request(Method::Get, path, query))
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn plan(path: &str) -> Plan {
    plan_of(path, None)
}

fn url(plan: &Plan) -> &str {
    assert_eq!(plan.upstreams.len(), 1);
    &plan.upstreams[0].url
}

const FIVE_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(5),
};

const A_DAY: Class = Class::Mutable {
    ttl: Duration::from_hours(24),
};

#[test]
fn revision_lists_and_latest_pointers_are_mutable_lists() {
    let package = format!("{RECIPE}/revisions/{RREV}/packages/{PACKAGE}");
    for path in [
        format!("{RECIPE}/latest"),
        format!("{RECIPE}/revisions"),
        format!("{package}/latest"),
        format!("{package}/revisions"),
    ] {
        let plan = plan_of(&path, Some("ignored=1"));
        assert_eq!(plan.class, FIVE_MINUTES, "{path}");
        assert_eq!(plan.key.as_str(), path);
        assert_eq!(url(&plan), format!("https://center2.conan.io{path}"));
        assert_eq!(plan.group.as_deref(), Some("zlib"));
        assert!(!plan.rewrite);
        assert!(conan().compressible(&plan), "{path}");
        assert_eq!(plan.expected_digest, None);
    }
}

#[test]
fn searches_are_mutable_lists_keyed_by_their_own_parameters() {
    let search = plan_of(
        "/v2/conans/search",
        Some("ignorecase=False&q=zlib%2f*&other=1"),
    );
    assert_eq!(search.class, FIVE_MINUTES);
    assert_eq!(
        search.key.as_str(),
        "/v2/conans/search?q=zlib%2F%2A&ignorecase=False"
    );
    assert_eq!(
        url(&search),
        "https://center2.conan.io/v2/conans/search?q=zlib%2F%2A&ignorecase=False"
    );
    assert_eq!(search.group, None);
    assert!(conan().compressible(&search));
    // Every search, without a pattern.
    assert_eq!(plan("/v2/conans/search").key.as_str(), "/v2/conans/search");

    for path in [
        format!("{RECIPE}/search"),
        format!("{RECIPE}/revisions/{RREV}/search"),
    ] {
        let binaries = plan_of(&path, Some("list_only=True&q=x"));
        assert_eq!(binaries.class, FIVE_MINUTES, "{path}");
        assert_eq!(binaries.key.as_str(), format!("{path}?list_only=True"));
        assert_eq!(binaries.group.as_deref(), Some("zlib"));
        assert!(conan().compressible(&binaries));
    }
}

#[test]
fn a_revisions_files_are_immutable_and_its_list_and_metadata_are_not() {
    let recipe = format!("{RECIPE}/revisions/{RREV}/files");
    let package = format!("{RECIPE}/revisions/{RREV}/packages/{PACKAGE}/revisions/{PREV}/files");
    for list in [&recipe, &package] {
        let plan = plan(list);
        assert_eq!(plan.class, A_DAY, "{list}");
        assert!(conan().compressible(&plan));
        let metadata = plan_of(
            &format!("{list}/metadata/sign/pkgsign-signatures.json"),
            None,
        );
        assert_eq!(metadata.class, A_DAY);
        assert!(!metadata.rewrite);
        assert!(!conan().compressible(&metadata));
    }
    for (list, files) in [
        (
            &recipe,
            &["conanfile.py", "conan_export.tgz", "conan_sources.tgz"][..],
        ),
        (
            &package,
            &["conaninfo.txt", "conan_package.tgz", "conan_package.tzst"][..],
        ),
    ] {
        for file in files {
            let path = format!("{list}/{file}");
            let plan = plan_of(&path, Some("x=1"));
            assert_eq!(plan.class, Class::Immutable, "{path}");
            assert_eq!(plan.key.as_str(), path);
            assert_eq!(url(&plan), format!("https://center2.conan.io{path}"));
            assert!(!plan.rewrite, "{path}");
            assert!(!conan().compressible(&plan), "{path}");
            assert_eq!(plan.group.as_deref(), Some("zlib"));
            assert_eq!(
                conan().artefact_version(&request(Method::Get, &path, None), &plan),
                Some(("zlib".to_owned(), "1.3.1".to_owned()))
            );
        }
        // A manifest is checked against its revision, a hash of its files.
        let manifest = plan(&format!("{list}/conanmanifest.txt"));
        assert_eq!(manifest.class, Class::Immutable);
        assert!(manifest.rewrite);
        assert!(!conan().compressible(&manifest));
    }
    // A revision from git (`revision_mode = "scm"`) names no manifest.
    let scm = format!(
        "{RECIPE}/revisions/0123456789abcdef0123456789abcdef01234567/files/conanmanifest.txt"
    );
    assert!(!plan(&scm).rewrite);
    // Lists and searches are no version's download.
    let latest = format!("{RECIPE}/latest");
    assert_eq!(
        conan().artefact_version(&request(Method::Get, &latest, None), &plan(&latest)),
        None
    );
}

#[test]
fn a_manifest_is_served_only_under_its_own_revision() {
    let manifest = "1765284693\n\
        conandata.yml: 7388d3b9c983326938e00bcdaadb8533\n\
        conanfile.py: 373b2b3b570caa67d7fcce21b9d484c1\n\
        export_source/patches/1.3.1/0001-fix-cmake.patch: 258ad7382f40ea5933cd48a5501f843d\n";
    let document = || Document {
        headers: Headers::new(),
        body: Bytes::from_static(manifest.as_bytes()),
    };
    let path = format!("{RECIPE}/revisions/{RREV}/files/conanmanifest.txt");
    let served = conan()
        .rewrite(&request(Method::Get, &path, None), document())
        .unwrap();
    assert_eq!(served, document());
    let other =
        format!("{RECIPE}/revisions/b8bc2603263cf7eccbd6e17e66b0ed76/files/conanmanifest.txt");
    let refused = conan().rewrite(&request(Method::Get, &other, None), document());
    assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
    let not_a_manifest = format!("{RECIPE}/revisions/{RREV}/files/conanfile.py");
    assert!(
        conan()
            .rewrite(&request(Method::Get, &not_a_manifest, None), document())
            .is_err()
    );
}

#[test]
fn a_file_is_verified_against_the_digests_its_answer_names() {
    let file = plan(&format!("{RECIPE}/revisions/{RREV}/files/conan_export.tgz"));
    let mut headers = Headers::new();
    headers.append("X-Checksum-Md5", "9bd0bfa6948517429756adadaaad62ff");
    headers.append(
        "X-Checksum-Sha1",
        "fa63d1d1cea3dcf1f54e9a68286bca86a367ad06",
    );
    headers.append(
        "X-Checksum-Sha256",
        "bb601d357a2089d7d65427982630d523ea5b1224ca33424be12375509f6e06e0",
    );
    let checksums = conan().answer_checksums(&file, &headers);
    let algorithms: Vec<Algorithm> = checksums.iter().map(|c| c.algorithm).collect();
    assert_eq!(algorithms, [Algorithm::Sha256, Algorithm::Sha1]);
    // A field that is not its algorithm's digest names nothing.
    let mut wrong = Headers::new();
    wrong.append(
        "x-checksum-sha256",
        "fa63d1d1cea3dcf1f54e9a68286bca86a367ad06",
    );
    assert_eq!(conan().answer_checksums(&file, &wrong), Vec::new());
    // A list is not checked by them.
    let list = plan(&format!("{RECIPE}/revisions/{RREV}/files"));
    assert_eq!(conan().answer_checksums(&list, &headers), Vec::new());
}

/// zlib 1.3.1's recipe manifest, as in `manifest`'s tests.
const MANIFEST: &str = "1765284693\n\
    conandata.yml: 7388d3b9c983326938e00bcdaadb8533\n\
    conanfile.py: 373b2b3b570caa67d7fcce21b9d484c1\n\
    export_source/patches/1.3.1/0001-fix-cmake.patch: 258ad7382f40ea5933cd48a5501f843d\n";

#[test]
fn a_file_the_manifest_lists_is_verified_against_its_md5_on_any_remote() {
    let files = format!("{RECIPE}/revisions/{RREV}/files");
    let path = format!("{files}/conanfile.py");
    let file = plan(&path);
    // MD5 is asked for only for such a file, beside the remote's own digests.
    assert_eq!(
        conan().checksum_algorithms(&file),
        [Algorithm::Sha1, Algorithm::Sha256, Algorithm::Md5]
    );
    let documents = conan().checksum_documents(&request(Method::Get, &path, None), &file);
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0].path, format!("{files}/conanmanifest.txt"));
    assert!(documents[0].fetch, "fetched through the cache, so checked");
    // The manifest's MD5 of the file: what a remote without digest fields is checked by.
    let read = |path: &str, body: &str| {
        conan().document_checksums(
            &request(Method::Get, path, None),
            &documents[0],
            Document {
                headers: Headers::new(),
                body: Bytes::from(body.to_owned()),
            },
        )
    };
    let named = read(&path, MANIFEST);
    assert_eq!(named.len(), 1);
    assert_eq!(named[0].algorithm, Algorithm::Md5);
    assert_eq!(
        named[0],
        Checksum::md5_from_hex("373b2b3b570caa67d7fcce21b9d484c1").unwrap()
    );
    // A package's `conaninfo.txt`, the same way.
    let info = format!("{RECIPE}/revisions/{RREV}/packages/{PACKAGE}/revisions/{PREV}/files");
    let package = read(
        &format!("{info}/conaninfo.txt"),
        "1\nconaninfo.txt: d41d8cd98f00b204e9800998ecf8427e\n",
    );
    assert_eq!(package.len(), 1);
    // A file the manifest does not list is not checked by it.
    assert_eq!(
        read(
            &path,
            "1\nconandata.yml: 7388d3b9c983326938e00bcdaadb8533\n"
        ),
        []
    );
    // Never the manifest itself, its archives (whose members it lists), its metadata or a list.
    for name in [
        "conanmanifest.txt",
        "conan_export.tgz",
        "conan_sources.tgz",
        "metadata/logs/build.log",
    ] {
        let path = format!("{files}/{name}");
        let other = plan(&path);
        assert_eq!(
            conan().checksum_documents(&request(Method::Get, &path, None), &other),
            [],
            "{name}"
        );
        assert_eq!(
            conan().checksum_algorithms(&other),
            Algorithm::STRONG,
            "{name}"
        );
    }
    let package = format!("{info}/conan_package.tzst");
    assert_eq!(
        conan().checksum_documents(&request(Method::Get, &package, None), &plan(&package)),
        []
    );
    assert_eq!(
        conan().checksum_documents(&request(Method::Get, &files, None), &plan(&files)),
        []
    );
}

#[test]
fn ping_claims_revisions_alone_and_login_hands_back_the_token() {
    let ping = plan("/v1/ping");
    assert_eq!(ping.class, Class::Synthesised);
    assert_eq!(ping.upstreams, Vec::new());
    let answer = conan()
        .synthesise(&request(Method::Get, "/v1/ping", None))
        .unwrap();
    assert_eq!(
        answer.headers.get("x-conan-server-capabilities"),
        Some("revisions")
    );
    assert!(answer.body.is_empty());

    let mut login = request(Method::Get, "/v2/users/authenticate", None);
    assert_eq!(plan("/v2/users/authenticate").class, Class::Synthesised);
    assert!(matches!(
        conan().synthesise(&login),
        Err(Error::Unauthenticated(_))
    ));
    // `ci:s3cr3t:x`, the password holding a colon.
    login
        .headers
        .append("authorization", "Basic Y2k6czNjcjN0Ong=");
    let token = conan().synthesise(&login).unwrap();
    assert_eq!(token.body.as_ref(), b"s3cr3t:x");
    assert_eq!(token.headers.get("cache-control"), Some("no-store"));
    // A user name alone is the token.
    let mut bare = request(Method::Get, "/v2/users/authenticate", None);
    bare.headers.append("authorization", "basic dG9rZW4=");
    assert_eq!(conan().synthesise(&bare).unwrap().body.as_ref(), b"token");
    let mut bearer = request(Method::Get, "/v2/users/authenticate", None);
    bearer.headers.append("authorization", "Bearer token");
    assert!(conan().synthesise(&bearer).is_err());

    let check = conan()
        .synthesise(&request(Method::Get, "/v2/users/check_credentials", None))
        .unwrap();
    assert!(check.body.is_empty());
}

#[test]
fn writes_are_refused_and_other_paths_are_not_found() {
    for method in [Method::Put, Method::Post] {
        let path = format!("{RECIPE}/revisions/{RREV}/files/conanfile.py");
        let refused = conan().classify(&request(method, &path, None));
        assert!(matches!(refused, Err(Error::Unsupported(_))), "{refused:?}");
    }
    for path in [
        "/",
        "/v2/ping",
        "/v1/conans/zlib/1.3.1/_/_/download_urls",
        "/v2/conans/zlib/1.3.1/_",
        "/v2/conans/zlib/1.3.1/_/_",
        "/v2/conans/zlib/1.3.1/_/_/",
        "/v2/conans/zlib/1.3.1/_/_/revisions/",
        "/v2/conans/zlib/1.3.1/_/_/revisions/abc",
        "/v2/conans/zlib/1.3.1/_/_/revisions/abc/files/",
        "/v2/conans/zlib/1.3.1/_/_/revisions/abc/files/../x",
        "/v2/conans/zlib/1.3.1/_/_/revisions/abc/files/a//b",
        "/v2/conans/zlib/1.3.1/_/_/revisions/abc/packages",
        "/v2/conans/zlib/1.3.1/_/_/revisions/abc/packages/id",
        "/v2/conans/zlib/1.3.1/_/_/revisions/abc/packages/id/revisions/p",
        "/v2/conans/zlib/1.3.1/_/_/revisions/abc/packages/id/revisions/p/other",
        "/v2/conans/../1.3.1/_/_/latest",
        "/v2/conans/zl%2Fib/1.3.1/_/_/latest",
        "/v2/conans/zlib/1.3.1/_/_/revisions/a b/files",
        "/v2/users/login",
    ] {
        let found = conan().classify(&request(Method::Get, path, None));
        assert!(matches!(found, Err(Error::NotFound)), "{path}: {found:?}");
    }
    assert!(matches!(
        conan().synthesise(&request(Method::Get, "/v2/conans/search", None)),
        Err(Error::NotFound)
    ));
}

#[test]
fn a_private_remote_is_reached_below_its_path() {
    let config: ConanConfig = toml::from_str(
        "upstream = 'https://artifactory.example.org/artifactory/api/conan/conan-remote/'",
    )
    .unwrap();
    let private = Conan::new(config);
    let path = format!("{RECIPE}/latest");
    let plan = private
        .classify(&request(Method::Head, &path, None))
        .unwrap();
    assert_eq!(
        url(&plan),
        format!("https://artifactory.example.org/artifactory/api/conan/conan-remote{path}")
    );
    assert_eq!(private.negative_ttl(), Duration::from_mins(1));
}
