use std::fmt::Write as _;
use std::time::Duration;

use cachedaddy_api::{
    Algorithm, Bytes, Checksum, ChecksumDocument, Class, Document, Error, Headers, Method, Plan,
    Protocol, Request,
};

use crate::checksums::sha256;
use crate::layout::{Kind, distribution, kind, reuploadable};
use crate::{Cpan, CpanConfig};

const CONFIG: &str = r#"
    [[repository]]
    path = "/cpan"
    upstream = ["https://www.cpan.org", "http://mirror.example.org/CPAN/"]

    [[repository]]
    path = "/darkpan"
    upstream = "https://darkpan.example.org/pan"
    index_ttl = "30s"
"#;

/// The protocol of every test, built once (Miri runs these too).
fn cpan() -> &'static Cpan {
    static CPAN: std::sync::LazyLock<Cpan> =
        std::sync::LazyLock::new(|| Cpan::new(toml::from_str::<CpanConfig>(CONFIG).unwrap()));
    &CPAN
}

fn request(method: Method, base: &str, path: &str) -> Request {
    Request {
        method,
        path: path.to_owned(),
        query: None,
        headers: Headers::new(),
        base_url: base.to_owned(),
        body: Bytes::new(),
    }
}

fn get(path: &str) -> Request {
    request(Method::Get, "http://cache.test", path)
}

fn plan(path: &str) -> Plan {
    cpan()
        .classify(&get(path))
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn urls(plan: &Plan) -> Vec<&str> {
    plan.upstreams.iter().map(|u| u.url.as_str()).collect()
}

fn segments(path: &str) -> Vec<String> {
    path.split('/').map(str::to_owned).collect()
}

const FIVE_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(5),
};

const DIST: &str = "/cpan/authors/id/M/MI/MIYAGAWA/App-cpanminus-1.7048.tar.gz";

#[test]
fn indexes_and_checksums_are_mutable() {
    for path in [
        "/cpan/modules/02packages.details.txt.gz",
        "/cpan/modules/02packages.details.txt",
        "/cpan/modules/03modlist.data.gz",
        "/cpan/modules/06perms.txt.gz",
        "/cpan/authors/01mailrc.txt.gz",
        "/cpan/authors/id/M/MI/MIYAGAWA/CHECKSUMS",
    ] {
        let index = plan(path);
        assert_eq!(index.class, FIVE_MINUTES, "{path}");
        assert_eq!(index.key.as_str(), path);
        assert!(!index.rewrite, "{path}: served as upstream wrote it");
        assert_eq!(index.expected_digest, None);
        assert_eq!(index.group.as_deref(), Some("cpan"), "{path}");
    }
    let index = plan("/cpan/modules/02packages.details.txt.gz");
    assert_eq!(
        urls(&index),
        [
            "https://www.cpan.org/modules/02packages.details.txt.gz",
            "http://mirror.example.org/CPAN/modules/02packages.details.txt.gz",
        ]
    );
    let darkpan = plan("/darkpan/modules/02packages.details.txt.gz");
    assert_eq!(
        darkpan.class,
        Class::Mutable {
            ttl: Duration::from_secs(30)
        }
    );
    assert_eq!(
        urls(&darkpan),
        ["https://darkpan.example.org/pan/modules/02packages.details.txt.gz"]
    );
    assert_eq!(darkpan.group.as_deref(), Some("darkpan"));
}

#[test]
fn distributions_are_immutable_and_grouped_by_name() {
    let dist = plan(DIST);
    assert_eq!(dist.class, Class::Immutable);
    assert_eq!(dist.key.as_str(), DIST);
    assert_eq!(
        urls(&dist),
        [
            "https://www.cpan.org/authors/id/M/MI/MIYAGAWA/App-cpanminus-1.7048.tar.gz",
            "http://mirror.example.org/CPAN/authors/id/M/MI/MIYAGAWA/App-cpanminus-1.7048.tar.gz",
        ]
    );
    assert_eq!(dist.group.as_deref(), Some("cpan/App-cpanminus"));
    let meta = plan("/cpan/authors/id/M/MI/MIYAGAWA/App-cpanminus-1.7048.meta");
    assert_eq!(meta.class, Class::Immutable);
    // In a subdirectory of the author's.
    let sub = plan("/darkpan/authors/id/E/EX/EXAMPLE/Perl6/Foo-Bar-v1.2.3.tgz");
    assert_eq!(sub.class, Class::Immutable);
    assert_eq!(sub.group.as_deref(), Some("darkpan/Foo-Bar"));
}

#[test]
fn documentation_an_author_may_upload_again_is_mutable() {
    for file in [
        "App-cpanminus-1.7048.readme",
        "README",
        "Changes.txt",
        "notes.html",
        "META.json",
        "META.yml",
        "doc.pod",
        "manual.PDF",
        "README.gz",
        "list.xml.bz2",
    ] {
        let path = format!("/cpan/authors/id/M/MI/MIYAGAWA/{file}");
        let document = plan(&path);
        assert_eq!(document.class, FIVE_MINUTES, "{file}");
    }
    let readme = plan("/cpan/authors/id/M/MI/MIYAGAWA/App-cpanminus-1.7048.readme");
    assert_eq!(readme.group.as_deref(), Some("cpan/App-cpanminus"));
}

#[test]
fn the_layout() {
    assert_eq!(
        kind(&segments("modules/02packages.details.txt.gz")),
        Some(Kind::Index)
    );
    assert_eq!(kind(&segments("authors/00whois.xml")), Some(Kind::Index));
    assert_eq!(
        kind(&segments("authors/id/A/AB/ABC/CHECKSUMS")),
        Some(Kind::Checksums)
    );
    assert_eq!(
        kind(&segments("authors/id/A/AB/ABC/Foo-1.0.tar.gz")),
        Some(Kind::Distribution("Foo".to_owned()))
    );
    for outside in [
        "modules",
        "modules/by-module/Foo/Foo-1.0.tar.gz",
        "authors",
        "authors/id",
        "authors/id/Foo-1.0.tar.gz",
        "src/5.0/perl-5.40.1.tar.gz",
        "index.html",
        "ports/index.html",
    ] {
        assert_eq!(kind(&segments(outside)), None, "{outside}");
    }
    assert!(reuploadable("README"));
    assert!(reuploadable("Foo-1.0.readme"));
    assert!(reuploadable("x.TXT.GZ"));
    assert!(!reuploadable("Foo-1.0.tar.gz"));
    assert!(!reuploadable("Foo-1.0.meta"));
    assert!(!reuploadable("Foo-1.0.zip"));
}

#[test]
fn distribution_names() {
    for (file, name) in [
        ("App-cpanminus-1.7048.tar.gz", "App-cpanminus"),
        ("libwww-perl-6.81.tar.gz", "libwww-perl"),
        ("Foo-Bar-v1.2.3.tgz", "Foo-Bar"),
        ("Moose-2.4000-TRIAL.tar.gz", "Moose"),
        ("Foo-1.0.zip", "Foo"),
        ("Foo-1.0.meta", "Foo"),
        ("Foo.tar.gz", "Foo"),
        ("-1.0.tar.gz", "-1.0"),
        ("README", "README"),
    ] {
        assert_eq!(distribution(file), name, "{file}");
    }
}

#[test]
fn paths_outside_the_layout_are_not_found() {
    for path in [
        "/cpan/",
        "/cpan",
        "/cpan/authors/id/M/MI/MIYAGAWA/",
        "/cpan/src/5.0/perl-5.40.1.tar.gz",
        "/cpan/index.html",
        "/other/modules/02packages.details.txt.gz",
        "/modules/02packages.details.txt.gz",
    ] {
        assert!(
            matches!(cpan().classify(&get(path)), Err(Error::NotFound)),
            "{path}"
        );
    }
    assert!(matches!(
        cpan().classify(&get("/cpan/authors/id/M/%2e%2e/x.tar.gz")),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn only_reads_are_served() {
    assert!(
        cpan()
            .classify(&request(Method::Head, "http://cache.test", DIST))
            .is_ok()
    );
    for method in [Method::Put, Method::Post] {
        assert!(
            matches!(
                cpan().classify(&request(method, "http://cache.test", DIST)),
                Err(Error::Unsupported(_))
            ),
            "{method:?}"
        );
    }
}

#[test]
fn a_proxy_request_is_matched_by_the_upstreams_path() {
    let proxied = cpan()
        .classify(&request(
            Method::Get,
            "http://mirror.example.org",
            "/CPAN/modules/02packages.details.txt.gz",
        ))
        .unwrap();
    assert_eq!(
        proxied.key.as_str(),
        "/cpan/modules/02packages.details.txt.gz"
    );
}

const CHECKSUMS: &str = r"0&&<<''; # this PGP-signed message is also valid perl
-----BEGIN PGP SIGNED MESSAGE-----
Hash: SHA512

# CHECKSUMS file written on Fri Nov 27 14:53:40 2026 GMT by CPAN::Checksums (v2.14)
$cksum = {
  'App-cpanminus-1.7048.meta' => {
    'cpan_path' => 'M/MI/MIYAGAWA',
    'md5' => 'dd5ec39ee110021fb3601a759e7f6b96',
    'mtime' => '2024-04-29',
    'sha256' => '1111111111111111111111111111111111111111111111111111111111111111',
    'size' => 347
  },
  'App-cpanminus-1.7048.tar.gz' => {
    'cpan_path' => 'M/MI/MIYAGAWA',
    'md5' => 'b4a6616b43ee6268294a8e940cbe6cd6',
    'md5-ungz' => 'd60da8a395153a563f8a20849330c824',
    'mtime' => '2024-04-29',
    'sha256' => '59b60907ab9ff2ea2a3ff9e5c4a61e0e1c31d5ba5d46d65b9fd5b2fa0e0cf000',
    'sha256-ungz' => 'e5fac21a6f8c9291668048593a5a1375f8128ad6834f56079e1d074a778e11e6',
    'size' => 33537
  },
  'It\'s-1.0.tar.gz' => {
    'sha256' => '2222222222222222222222222222222222222222222222222222222222222222',
  },
  'Sub' => {
    'isdir' => 1
  },
  'Tail-1.0.tar.gz' => {
    'size' => 1
  }
};
__END__
-----BEGIN PGP SIGNATURE-----

iQIzBAEBCgAdFiEE
-----END PGP SIGNATURE-----
";

fn hex(checksum: Option<Checksum>) -> Option<String> {
    let checksum = checksum?;
    assert_eq!(checksum.algorithm, Algorithm::Sha256);
    Some(checksum.value.iter().fold(String::new(), |mut out, b| {
        write!(out, "{b:02x}").unwrap();
        out
    }))
}

#[test]
fn checksums_name_each_files_sha256() {
    let body = CHECKSUMS.as_bytes();
    assert_eq!(
        hex(sha256(body, "App-cpanminus-1.7048.tar.gz")).as_deref(),
        Some("59b60907ab9ff2ea2a3ff9e5c4a61e0e1c31d5ba5d46d65b9fd5b2fa0e0cf000"),
        "the sha256, not the sha256-ungz"
    );
    assert_eq!(
        hex(sha256(body, "App-cpanminus-1.7048.meta")).as_deref(),
        Some("1111111111111111111111111111111111111111111111111111111111111111")
    );
    assert_eq!(
        hex(sha256(body, "It's-1.0.tar.gz")).as_deref(),
        Some("2222222222222222222222222222222222222222222222222222222222222222")
    );
    for none in ["Tail-1.0.tar.gz", "Sub", "Missing-1.0.tar.gz", "CHECKSUMS"] {
        assert_eq!(sha256(body, none), None, "{none}");
    }
    // Windows line ends read the same.
    let crlf = CHECKSUMS.replace('\n', "\r\n");
    assert!(sha256(crlf.as_bytes(), "App-cpanminus-1.7048.tar.gz").is_some());
}

#[test]
fn a_checksums_file_of_another_shape_names_nothing() {
    let good = CHECKSUMS.as_bytes();
    let file = "App-cpanminus-1.7048.tar.gz";
    for broken in [
        String::new(),
        "not perl at all".to_owned(),
        CHECKSUMS.replace("'sha256' => '59b6", "'sha256' => '59"),
        CHECKSUMS.replace("'sha256' => '59b6", "'sha256' => 'zzb6"),
        CHECKSUMS.replace("$cksum = {", "$cksum = ["),
        CHECKSUMS.replace(
            "'App-cpanminus-1.7048.meta' =>",
            "'App-cpanminus-1.7048.meta' =",
        ),
        CHECKSUMS[..CHECKSUMS.find("'App-cpanminus-1.7048.tar.gz'").unwrap()].to_owned(),
        CHECKSUMS.replace(
            "'App-cpanminus-1.7048.tar.gz' =>",
            "'App-cpanminus-1.7048.tar.gz\\' =>",
        ),
    ] {
        assert_eq!(sha256(broken.as_bytes(), file), None, "{broken}");
    }
    assert!(sha256(good, file).is_some());
    assert_eq!(sha256(&[0xff, 0xfe, b'$'], file), None);
}

#[test]
fn a_distribution_is_checked_against_its_directorys_checksums() {
    let request = get(DIST);
    let plan = cpan().classify(&request).unwrap();
    let documents = cpan().checksum_documents(&request, &plan);
    assert_eq!(
        documents,
        [ChecksumDocument {
            path: "/cpan/authors/id/M/MI/MIYAGAWA/CHECKSUMS".to_owned(),
            headers: Headers::new(),
            fetch: true,
        }]
    );
    let document = Document {
        headers: Headers::new(),
        body: Bytes::from_static(CHECKSUMS.as_bytes()),
    };
    let read = cpan().document_checksums(&request, &documents[0], document.clone());
    assert_eq!(
        hex(read.into_iter().next()).as_deref(),
        Some("59b60907ab9ff2ea2a3ff9e5c4a61e0e1c31d5ba5d46d65b9fd5b2fa0e0cf000")
    );
    // Nothing else is checked: indexes, CHECKSUMS itself, documentation, writes.
    for path in [
        "/cpan/modules/02packages.details.txt.gz",
        "/cpan/authors/id/M/MI/MIYAGAWA/CHECKSUMS",
        "/cpan/authors/id/M/MI/MIYAGAWA/App-cpanminus-1.7048.readme",
    ] {
        let request = get(path);
        let plan = cpan().classify(&request).unwrap();
        assert_eq!(cpan().checksum_documents(&request, &plan), [], "{path}");
        assert_eq!(
            cpan().document_checksums(&request, &documents[0], document.clone()),
            [],
            "{path}"
        );
    }
    // A file the CHECKSUMS does not name is not verified by it.
    let other = get("/cpan/authors/id/M/MI/MIYAGAWA/Other-1.0.tar.gz");
    assert_eq!(
        cpan().document_checksums(&other, &documents[0], document),
        []
    );
}

#[test]
fn a_subdirectorys_checksums_are_its_own() {
    let request = get("/darkpan/authors/id/E/EX/EXAMPLE/sub/Foo-1.0.tar.gz");
    let plan = cpan().classify(&request).unwrap();
    assert_eq!(
        cpan().checksum_documents(&request, &plan)[0].path,
        "/darkpan/authors/id/E/EX/EXAMPLE/sub/CHECKSUMS"
    );
}

#[test]
fn the_negative_ttl_is_the_default() {
    assert_eq!(cpan().negative_ttl(), Duration::from_mins(1));
}
