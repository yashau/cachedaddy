//! `classify` and the checksum hooks, on paths shaped as Maven Central, the Gradle plugin portal
//! and a SNAPSHOT repository serve them (checked 2026-11-29).

use std::time::Duration;

use cachedaddy_api::{
    Bytes, Checksum, ChecksumDocument, Class, Digest, Document, Error, Headers, Method, Plan,
    Protocol as _, Request,
};

use crate::{Maven, MavenConfig, read_checksum};

const CENTRAL: &str = "https://repo.maven.apache.org/maven2";
const SHA256: &str = "6c81adaaa016881aa4f1e26a6728d6601c785a8fb4411b3b76fe28cfc7ffa71f";

const METADATA: Class = Class::Mutable {
    ttl: Duration::from_mins(10),
};
const SNAPSHOT: Class = Class::Mutable {
    ttl: Duration::from_mins(10),
};

fn cache(text: &str) -> Maven {
    Maven::new(toml::from_str::<MavenConfig>(text).unwrap())
}

fn request(method: Method, target: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut headers = Headers::new();
    headers.append("authorization", "Basic dXNlcjpwYXNz");
    headers.append("cache-control", "no-cache, no-store");
    Request {
        method,
        path: path.to_owned(),
        query,
        headers,
        base_url: "https://cache.example.org/maven".to_owned(),
        body: Bytes::new(),
    }
}

fn plan(maven: &Maven, target: &str) -> Result<Plan, Error> {
    maven.classify(&request(Method::Get, target))
}

#[test]
fn release_files_their_checksums_and_signatures_are_immutable() {
    let maven = cache("");
    for target in [
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.pom",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.module",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre-sources.jar",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre-javadoc.jar",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar.sha1",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar.md5",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar.sha256",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar.sha512",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar.asc",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar.asc.sha1",
        "/junit/junit/4.13.2/junit-4.13.2.jar",
        "/androidx/core/core/1.15.0/core-1.15.0.aar",
        "/org/apache/maven/apache-maven/3.9.12/apache-maven-3.9.12-bin.tar.gz",
        // A Gradle plugin's marker, as the plugin portal serves it.
        "/org/jetbrains/kotlin/jvm/org.jetbrains.kotlin.jvm.gradle.plugin/2.1.0/org.jetbrains.kotlin.jvm.gradle.plugin-2.1.0.pom",
    ] {
        let plan = plan(&maven, target).unwrap();
        assert_eq!(plan.class, Class::Immutable, "{target}");
        assert_eq!(plan.key.as_str(), target);
        assert_eq!(plan.upstreams.len(), 1);
        assert_eq!(plan.upstreams[0].url, format!("{CENTRAL}{target}"));
        assert_eq!(plan.upstreams[0].method, Method::Get);
        // No client field goes upstream, the client's credentials least of all.
        assert_eq!(plan.upstreams[0].headers.iter().count(), 0);
        assert_eq!(plan.expected_digest, None);
        assert!(!plan.rewrite);
    }
    let guava = plan(
        &maven,
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar",
    )
    .unwrap();
    assert_eq!(guava.group.as_deref(), Some("com.google.guava:guava"));
    let junit = plan(&maven, "/junit/junit/4.13.2/junit-4.13.2.jar").unwrap();
    assert_eq!(junit.group.as_deref(), Some("junit:junit"));
}

#[test]
fn metadata_at_every_level_and_its_checksums_are_mutable() {
    let maven = cache("");
    for (target, group) in [
        (
            "/com/google/guava/guava/maven-metadata.xml",
            Some("com.google.guava:guava"),
        ),
        (
            "/com/google/guava/guava/maven-metadata.xml.sha1",
            Some("com.google.guava:guava"),
        ),
        (
            "/com/google/guava/guava/maven-metadata.xml.md5",
            Some("com.google.guava:guava"),
        ),
        (
            "/org/apache/maven/plugins/maven-metadata.xml",
            Some("org.apache.maven:plugins"),
        ),
        ("/junit/junit/maven-metadata.xml", Some("junit:junit")),
        ("/junit/maven-metadata.xml", None),
        (
            "/org/example/lib/1.0-SNAPSHOT/maven-metadata.xml",
            Some("org.example:lib"),
        ),
        (
            "/org/example/lib/1.0-SNAPSHOT/maven-metadata.xml.sha256",
            Some("org.example:lib"),
        ),
        ("/archetype-catalog.xml", None),
        ("/archetype-catalog.xml.sha1", None),
        ("/.meta/prefixes.txt", None),
    ] {
        let plan = plan(&maven, target).unwrap();
        assert_eq!(plan.class, METADATA, "{target}");
        assert_eq!(plan.group.as_deref(), group, "{target}");
    }
    let fast = cache("metadata_ttl = '1m'");
    assert_eq!(
        plan(&fast, "/junit/junit/maven-metadata.xml")
            .unwrap()
            .class,
        Class::Mutable {
            ttl: Duration::from_mins(1)
        }
    );
}

#[test]
fn snapshot_files_plain_or_timestamped_are_mutable() {
    let maven = cache("snapshot_ttl = '10m'");
    for target in [
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-SNAPSHOT.jar",
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-20241123.081500-3.jar",
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-20241123.081500-3.pom",
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-20241123.081500-3-sources.jar",
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-20241123.081500-3.jar.sha1",
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-20241123.081500-3.jar.asc",
        // Maven's own rule takes `SNAPSHOT` in any case, with or without its `-`.
        "/org/example/lib/1.0-snapshot/lib-1.0-snapshot.jar",
        "/org/example/lib/2SNAPSHOT/lib-2SNAPSHOT.jar",
        // A directory named by a timestamped version.
        "/org/example/lib/1.0-20241123.081500-3/lib-1.0-20241123.081500-3.jar",
    ] {
        let plan = plan(&maven, target).unwrap();
        assert_eq!(plan.class, SNAPSHOT, "{target}");
        assert_eq!(plan.group.as_deref(), Some("org.example:lib"), "{target}");
    }
    let quick = cache("snapshot_ttl = '30s'");
    assert_eq!(
        plan(&quick, "/org/example/lib/1.0-SNAPSHOT/lib-1.0-SNAPSHOT.jar")
            .unwrap()
            .class,
        Class::Mutable {
            ttl: Duration::from_secs(30)
        }
    );
}

#[test]
fn the_version_policy_refuses_the_other_kind_without_asking_upstream() {
    let release = cache("versions = 'release'");
    for target in [
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-SNAPSHOT.jar",
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-20241123.081500-3.pom",
        "/org/example/lib/1.0-SNAPSHOT/maven-metadata.xml",
    ] {
        assert!(
            matches!(plan(&release, target), Err(Error::NotFound)),
            "{target}"
        );
    }
    assert!(plan(&release, "/org/example/lib/maven-metadata.xml").is_ok());
    assert!(plan(&release, "/org/example/lib/1.0/lib-1.0.jar").is_ok());
    let snapshot = cache("versions = 'snapshot'");
    assert!(matches!(
        plan(&snapshot, "/org/example/lib/1.0/lib-1.0.jar"),
        Err(Error::NotFound)
    ));
    assert!(
        plan(
            &snapshot,
            "/org/example/lib/1.0-SNAPSHOT/lib-1.0-SNAPSHOT.jar"
        )
        .is_ok()
    );
    assert!(plan(&snapshot, "/org/example/lib/maven-metadata.xml").is_ok());
}

#[test]
fn paths_outside_the_layout_are_404_unless_permissive() {
    let strict = cache("");
    let permissive = cache("layout = 'permissive'");
    for target in [
        "/",
        "/com/google/guava/guava/",
        "/com/google/guava/guava/33.3.1-jre/",
        "/robots.txt",
        "/.index/nexus-maven-repository-index.gz",
        // The file is not the directory's artefact.
        "/com/google/guava/guava/33.3.1-jre/other-33.3.1-jre.jar",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.0-jre.jar",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jrex.jar",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre-.jar",
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-2024.jar",
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-20241123.081500-.jar",
        // Too short for a group, an artifact and a version.
        "/guava/33.3.1-jre/guava-33.3.1-jre.jar",
        "/maven-metadata.xml",
        "/com/google/guava/guava/maven-metadata.xml.asc",
    ] {
        assert!(
            matches!(plan(&strict, target), Err(Error::NotFound)),
            "{target} was served"
        );
        assert_eq!(
            plan(&permissive, target).unwrap().class,
            METADATA,
            "{target}"
        );
    }
    assert_eq!(
        plan(&permissive, "/com/google/guava/guava/")
            .unwrap()
            .key
            .as_str(),
        "/com/google/guava/guava/"
    );
}

#[test]
fn writes_are_405_and_queries_are_ignored() {
    let maven = cache("");
    for method in [Method::Put, Method::Post] {
        let refused = maven.classify(&request(method, "/org/example/lib/1.0/lib-1.0.jar"));
        assert!(matches!(refused, Err(Error::Unsupported(_))), "{method:?}");
    }
    let head = maven
        .classify(&request(Method::Head, "/org/example/lib/1.0/lib-1.0.jar"))
        .unwrap();
    assert_eq!(head.upstreams[0].method, Method::Get);
    let queried = plan(&maven, "/org/example/lib/1.0/lib-1.0.jar?x=1").unwrap();
    assert_eq!(queried.key.as_str(), "/org/example/lib/1.0/lib-1.0.jar");
    assert_eq!(
        queried.upstreams[0].url,
        format!("{CENTRAL}/org/example/lib/1.0/lib-1.0.jar")
    );
}

#[test]
fn escapes_are_one_key_and_bad_paths_are_400() {
    let maven = cache("");
    let plain = plan(&maven, "/org/example/lib/1.0+b1/lib-1.0+b1.jar").unwrap();
    let encoded = plan(&maven, "/org/example/lib/1.0%2Bb1/lib-1.0%2bb1.jar").unwrap();
    assert_eq!(plain.key, encoded.key);
    assert_eq!(plain.upstreams, encoded.upstreams);
    assert_eq!(
        plain.upstreams[0].url,
        format!("{CENTRAL}/org/example/lib/1.0+b1/lib-1.0+b1.jar")
    );
    let spaced = plan(&maven, "/org/example/lib/1.0%20b/lib-1.0%20b.jar").unwrap();
    assert_eq!(spaced.key.as_str(), "/org/example/lib/1.0 b/lib-1.0 b.jar");
    assert_eq!(
        spaced.upstreams[0].url,
        format!("{CENTRAL}/org/example/lib/1.0%20b/lib-1.0%20b.jar")
    );
    for target in [
        "/org/example/../lib/1.0/lib-1.0.jar",
        "/org/example/%2e%2E/1.0/lib-1.0.jar",
        "/org/example/./lib/1.0/lib-1.0.jar",
        "/org//example/lib/1.0/lib-1.0.jar",
        "/org/example%2Flib/1.0/lib-1.0.jar",
        "/org/example%5Clib/1.0/lib-1.0.jar",
        "/org/example\\lib/1.0/lib-1.0.jar",
        "/org/example/lib/1.0/lib-1.0.jar%00",
        "/org/example/lib/1.0/lib-1.0.jar%",
        "/org/example/lib/1.0/lib-1.0.jar%zz",
        "/org/example/lib/1.0/lib-%ff.jar",
    ] {
        assert!(
            matches!(plan(&maven, target), Err(Error::Invalid(_))),
            "{target} was not refused"
        );
    }
}

#[test]
fn mirrors_are_tried_in_order() {
    let maven = cache(
        "upstream = ['https://repo.maven.apache.org/maven2/', 'https://repo1.maven.org/maven2']",
    );
    let plan = plan(&maven, "/junit/junit/4.13.2/junit-4.13.2.pom").unwrap();
    let urls: Vec<&str> = plan.upstreams.iter().map(|u| u.url.as_str()).collect();
    assert_eq!(
        urls,
        [
            "https://repo.maven.apache.org/maven2/junit/junit/4.13.2/junit-4.13.2.pom",
            "https://repo1.maven.org/maven2/junit/junit/4.13.2/junit-4.13.2.pom",
        ]
    );
}

#[test]
fn the_checksum_fields_are_kept_and_name_the_answers_digests() {
    let maven = cache("");
    assert!(maven.stored_fields().contains(&"x-checksum-sha1"));
    assert!(maven.stored_fields().contains(&"x-checksum-md5"));
    assert_eq!(maven.negative_ttl(), Duration::from_mins(2));
    let plan = plan(&maven, "/org/example/lib/1.0/lib-1.0.pom").unwrap();
    let mut headers = Headers::new();
    headers.append(
        "x-checksum-sha1",
        "5982501ade69454365a21174d638b193a388f91d",
    );
    let sha1 = Checksum::from_hex("5982501ade69454365a21174d638b193a388f91d").unwrap();
    assert_eq!(
        maven.answer_checksums(&plan, &headers),
        std::slice::from_ref(&sha1)
    );
    headers.append("x-checksum-sha256", format!(" {} ", SHA256.to_uppercase()));
    assert_eq!(
        maven.answer_checksums(&plan, &headers),
        [sha1, Checksum::from(SHA256.parse::<Digest>().unwrap())]
    );
    let mut bad = Headers::new();
    bad.append("x-checksum-sha256", "not-a-digest");
    // A digest of another algorithm under a field is no digest of that field's.
    bad.append("x-checksum-sha512", SHA256);
    assert_eq!(maven.answer_checksums(&plan, &bad), []);
}

fn checksum_document(path: &str) -> ChecksumDocument {
    ChecksumDocument {
        path: path.to_owned(),
        headers: Headers::new(),
        fetch: true,
    }
}

fn get(path: &str) -> Request {
    Request {
        method: Method::Get,
        path: path.to_owned(),
        query: None,
        headers: Headers::new(),
        base_url: "http://cache.test".to_owned(),
        body: Bytes::new(),
    }
}

#[test]
fn checksum_files_are_named_for_release_artefacts_in_the_order_configured() {
    let documents = |maven: &Maven, path: &str| {
        let request = get(path);
        let plan = maven.classify(&request).unwrap();
        maven.checksum_documents(&request, &plan)
    };
    let pom = "/androidx/core/core/1.15.0/core-1.15.0.pom";
    let central = cache("");
    assert_eq!(
        documents(&central, pom),
        [checksum_document(&format!("{pom}.sha512"))]
    );
    // Another repository checks none unless told to.
    assert_eq!(
        documents(&cache("upstream = 'https://plugins.gradle.org/m2'"), pom),
        []
    );
    let google = cache(
        "upstream = 'https://dl.google.com/dl/android/maven2'\nchecksum_files = ['sha256', 'sha1']",
    );
    assert_eq!(
        documents(&google, pom),
        [
            checksum_document(&format!("{pom}.sha256")),
            checksum_document(&format!("{pom}.sha1")),
        ]
    );
    // Each one is a release file of its own, fetched like any.
    let request = get(&format!("{pom}.sha256"));
    assert_eq!(google.classify(&request).unwrap().class, Class::Immutable);
    assert_eq!(documents(&cache("checksum_files = []"), pom), []);
    for target in [
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-SNAPSHOT.jar",
        "/org/example/lib/1.0-SNAPSHOT/lib-1.0-20250101.120000-1.jar",
        "/androidx/core/core/1.15.0/core-1.15.0.pom.sha1",
        "/androidx/core/core/1.15.0/core-1.15.0.pom.sha512",
        "/androidx/core/core/1.15.0/core-1.15.0.pom.asc",
        "/androidx/core/core/maven-metadata.xml",
        "/archetype-catalog.xml",
    ] {
        assert_eq!(documents(&google, target), [], "{target}");
    }
}

#[test]
fn a_checksum_file_counts_only_in_its_own_algorithm() {
    let maven = cache("");
    let request = get("/androidx/core/core/1.15.0/core-1.15.0.pom");
    let read = |extension: &str, body: &str| {
        maven.document_checksums(
            &request,
            &checksum_document(&format!("{}.{extension}", request.path)),
            Document {
                headers: Headers::new(),
                body: Bytes::from(body.to_owned()),
            },
        )
    };
    let sha256 = Checksum::from(SHA256.parse::<Digest>().unwrap());
    assert_eq!(
        read("sha256", &format!("{SHA256}  core-1.15.0.pom\n")),
        [sha256]
    );
    let sha512 = "ab".repeat(64);
    assert_eq!(
        read("sha512", &sha512),
        [Checksum::from_hex(&sha512).unwrap()]
    );
    assert_eq!(read("sha512", SHA256), []);
    assert_eq!(read("sha1", SHA256), []);
    assert_eq!(read("sha256", "<html>not found</html>"), []);
}

#[test]
fn checksum_files_are_read_in_every_common_form() {
    let digest: Digest = SHA256.parse().unwrap();
    for document in [
        SHA256.to_owned(),
        format!("{SHA256}\n"),
        format!("{}\r\n", SHA256.to_uppercase()),
        format!("{SHA256}  core-1.15.0.pom\n"),
        format!("{SHA256} *core-1.15.0.pom"),
        format!("SHA256 (core-1.15.0.pom) = {SHA256}\n"),
    ] {
        assert_eq!(
            read_checksum(document.as_bytes()),
            Some(Checksum::from(digest)),
            "{document:?}"
        );
    }
    for document in [
        "",
        "5982501ade69454365a21174d638b193a388f91",
        "<html>not found</html>",
        "\u{ff}",
    ] {
        assert_eq!(read_checksum(document.as_bytes()), None, "{document:?}");
    }
}

#[test]
fn a_denylist_reads_coordinates_and_the_base_version_and_compares_as_maven_does() {
    let maven = cache("");
    let artefact = |target: &str| {
        let request = request(Method::Get, target);
        let plan = maven.classify(&request).unwrap();
        maven.artefact_version(&request, &plan)
    };
    let guava = Some(("com.google.guava:guava".to_owned(), "33.3.1-jre".to_owned()));
    for target in [
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.pom",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar.sha1",
        "/com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre-sources.jar",
    ] {
        assert_eq!(artefact(target), guava, "{target}");
    }
    assert_eq!(
        artefact("/org/example/lib/1.0-SNAPSHOT/lib-1.0-20240101.120000-3.jar"),
        Some(("org.example:lib".to_owned(), "1.0-SNAPSHOT".to_owned()))
    );
    assert_eq!(artefact("/com/google/guava/guava/maven-metadata.xml"), None);
    // `ComparableVersion`'s equal spellings.
    for (spelling, form) in [
        ("1.0", "1"),
        ("1.0.0", "1"),
        ("1-FINAL", "1"),
        ("1.0.GA", "1"),
        ("1.0-release", "1"),
        ("2.10.0", "2.10"),
        ("33.3.1-jre", "33.3.1-jre"),
        ("1.0-SNAPSHOT", "1.0-snapshot"),
        ("0", "0"),
        ("1.0-0", "1"),
    ] {
        assert_eq!(maven.version_name(spelling), form, "{spelling}");
    }
}
