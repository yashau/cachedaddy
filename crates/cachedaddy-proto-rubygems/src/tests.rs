//! `classify`, the gem file names, the checksums and the minimum release age.

use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Bytes, Checksum, ChecksumDocument, Class, ClientBase, Document, Error, Headers, Method,
    Plan, Protocol as _, Released, Request, Source,
};

use crate::path::{Split, splits};
use crate::{RubyGems, RubyGemsConfig, index};

const BASE: &str = "https://gems.cache.example.org";

const CHECKSUM: &str = "abe94507c54cb18f872777b16bdca4aad32b1abdc4c52fe843f1c80fbdf992b8";

/// An info file in RubyGems.org's format (version 2): a plain gem and two platforms of one
/// version, the last released 2026-11-02, and an older line in version 1's format.
const INFO: &str = concat!(
    "---\n",
    "1.0.0 |checksum:b1147fd2991884dfbac9b101b0c88a0f0fc71abbd1bd24fb29cde3fdfc8ebd77\n",
    "1.19.7-x86_64-linux-gnu racc:~> 1.4|checksum:25865ccb462f714e712fdf8906fde07849cb6704a808e3d629d75baa5af5dd3b,ruby:< 4.1.dev&>= 3.2,rubygems:>= 3.3.22,created_at:2026-11-02T18:22:52Z\n",
    "1.19.7 mini_portile2:~> 2.8.2,racc:~> 1.4|checksum:abe94507c54cb18f872777b16bdca4aad32b1abdc4c52fe843f1c80fbdf992b8,ruby:>= 3.2,created_at:2026-11-02T18:22:56Z\n",
);

fn gems(text: &str) -> RubyGems {
    RubyGems::new(toml::from_str::<RubyGemsConfig>(text).unwrap())
}

fn request(method: Method, target: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut headers = Headers::new();
    // Fields Bundler sends; none may shape what is fetched for everyone.
    headers.append("user-agent", "bundler/v2.4.20 rubygems/v3.4.20");
    headers.append("authorization", "Basic Y2k6Y2xpZW50LXRva2Vu");
    headers.append("range", "bytes=100-");
    headers.append("if-none-match", "\"aa\"");
    Request {
        method,
        path: path.to_owned(),
        query,
        headers,
        base_url: BASE.to_owned(),
        body: Bytes::new(),
    }
}

fn get(gems: &RubyGems, target: &str) -> Result<Plan, Error> {
    gems.classify(&request(Method::Get, target))
}

fn url(plan: &Plan) -> &str {
    assert_eq!(plan.upstreams.len(), 1);
    assert!(plan.upstreams[0].headers.iter().next().is_none());
    &plan.upstreams[0].url
}

const MINUTE: Class = Class::Mutable {
    ttl: Duration::from_mins(1),
};

const FIVE_MINUTES: Class = Class::Mutable {
    ttl: Duration::from_mins(5),
};

fn info_document(body: &str) -> Document {
    let mut headers = Headers::new();
    headers.append("content-type", "text/plain; charset=utf-8");
    headers.append("etag", "\"842211a0b65af82e789354b6cfaac542\"");
    headers.append(
        "repr-digest",
        "sha-256=\"/tfbuLIdD7jPnw71yym7ue5PxSeLxvyQCiHG6WlKL0M=\"",
    );
    headers.append(
        "digest",
        "sha-256=\"/tfbuLIdD7jPnw71yym7ue5PxSeLxvyQCiHG6WlKL0M=\"",
    );
    Document {
        headers,
        body: Bytes::from(body.to_owned()),
    }
}

#[test]
fn the_compact_index_is_mutable_uncoded_and_asked_for_as_it_is() {
    let gems = gems("");
    for (path, class, group) in [
        ("/versions", FIVE_MINUTES, None),
        ("/names", FIVE_MINUTES, None),
        ("/info/rails", MINUTE, Some("rails")),
        ("/info/RedCloth", MINUTE, Some("RedCloth")),
        (
            "/info/net-http_persistent.2",
            MINUTE,
            Some("net-http_persistent.2"),
        ),
        ("/specs.4.8.gz", FIVE_MINUTES, None),
        ("/latest_specs.4.8.gz", FIVE_MINUTES, None),
        ("/prerelease_specs.4.8.gz", FIVE_MINUTES, None),
    ] {
        let plan = get(&gems, path).unwrap();
        assert_eq!(plan.key.as_str(), path);
        assert_eq!(plan.class, class, "{path}");
        assert_eq!(url(&plan), format!("https://rubygems.org{path}"));
        assert_eq!(plan.group.as_deref(), group, "{path}");
        assert!(!plan.rewrite);
        assert_eq!(plan.expected_digest, None);
        // Served by range from the cache's own copy: never coded.
        assert!(!gems.compressible(&plan), "{path}");
        // Revalidated by what was appended: the compact index's appended files alone.
        assert_eq!(
            gems.append_only(&plan),
            path == "/versions" || path.starts_with("/info/"),
            "{path}"
        );
    }
    let gem = get(&gems, "/gems/rack-3.1.8.gem").unwrap();
    assert!(!gems.append_only(&gem));
    // A query changes nothing a gem server answers.
    assert_eq!(
        get(&gems, "/versions?x=1").unwrap().key.as_str(),
        "/versions"
    );
    // The whole file's digests go with every answer, a range of it too.
    assert_eq!(gems.stored_fields(), ["repr-digest", "digest"]);
}

#[test]
fn gems_and_gemspecs_are_immutable_and_grouped_by_their_gem() {
    let gems = gems("upstream = 'http://gems.example.org:9292/private/'");
    for (path, group) in [
        ("/gems/rails-7.1.3.2.gem", "rails"),
        ("/gems/nokogiri-1.19.7-x86_64-linux-gnu.gem", "nokogiri"),
        ("/gems/example-gem-1.0.0-78be552b.gem", "example-gem"),
        ("/quick/Marshal.4.8/rack-3.1.8.gemspec.rz", "rack"),
    ] {
        let plan = get(&gems, path).unwrap();
        assert_eq!(plan.key.as_str(), path);
        assert_eq!(plan.class, Class::Immutable);
        assert_eq!(
            url(&plan),
            format!("http://gems.example.org:9292/private{path}")
        );
        assert_eq!(plan.group.as_deref(), Some(group), "{path}");
        assert!(!gems.compressible(&plan));
    }
    let head = gems
        .classify(&request(Method::Head, "/gems/rack-3.1.8.gem"))
        .unwrap();
    assert_eq!(head.upstreams[0].method, Method::Get);
}

#[test]
fn writes_are_405_and_other_paths_404() {
    let gems = gems("");
    for (method, path) in [
        (Method::Post, "/api/v1/gems"),
        (Method::Put, "/api/v1/gems/rack/owners"),
        (Method::Post, "/versions"),
        (Method::Put, "/gems/rack-3.1.8.gem"),
    ] {
        assert!(
            matches!(
                gems.classify(&request(method, path)),
                Err(Error::Unsupported(_))
            ),
            "{method:?} {path}"
        );
    }
    for path in [
        "/",
        "/api/v1/dependencies",
        "/api/v1/gems/rack.json",
        "/versions/",
        "/info/",
        "/info/..",
        "/info/a/b",
        "/info/a%2Fb",
        "/info/r%C3%A9",
        "/gems/.gem",
        "/gems/rack-3.1.8.tgz",
        "/gems/a/../b.gem",
        "/quick/Marshal.4.8/rack-3.1.8.gemspec",
        "/quick/rack-3.1.8.gemspec.rz",
        "/specs.4.8",
        "/Marshal.4.8.Z",
    ] {
        assert!(
            matches!(get(&gems, path), Err(Error::NotFound)),
            "{path} was not 404"
        );
    }
}

#[test]
fn a_gem_file_name_splits_the_likeliest_way_first() {
    let split = |name, version| Split { name, version };
    for (file, expected) in [
        ("rack-3.1.8", vec![split("rack", "3.1.8")]),
        ("rails-7.1.3.2", vec![split("rails", "7.1.3.2")]),
        ("rails-8.0.0.rc1", vec![split("rails", "8.0.0.rc1")]),
        (
            "nokogiri-1.19.7-x86_64-linux-gnu",
            vec![split("nokogiri", "1.19.7-x86_64-linux-gnu")],
        ),
        (
            "pg-1.5.9-x64-mingw-ucrt",
            vec![split("pg", "1.5.9-x64-mingw-ucrt")],
        ),
        (
            "jruby-openssl-0.15.0-java",
            vec![split("jruby-openssl", "0.15.0-java")],
        ),
        (
            "example-gem-1.0.0-78be552b",
            vec![split("example-gem", "1.0.0-78be552b")],
        ),
        // A platform with a number of its own: the version is the first one.
        (
            "ffi-1.17.0-arm64-darwin-23",
            vec![
                split("ffi", "1.17.0-arm64-darwin-23"),
                split("ffi-1.17.0-arm64-darwin", "23"),
            ],
        ),
        // A name with a number in it: no platform starts with `rails`, nor with a digit.
        (
            "bootstrap-4-rails-4.0.0",
            vec![
                split("bootstrap-4-rails", "4.0.0"),
                split("bootstrap", "4-rails-4.0.0"),
            ],
        ),
        ("x25519-1.0.10", vec![split("x25519", "1.0.10")]),
        ("foo-2-1.0", vec![split("foo-2", "1.0")]),
        ("net-http-0.6.0", vec![split("net-http", "0.6.0")]),
        // Nothing that is a version.
        ("rack", vec![]),
        ("rack-", vec![]),
        ("-1.0", vec![]),
        ("rack-1.0-", vec![]),
        ("rack-1..0", vec![]),
        // A name may hold dots: gem `rack-1.0` at 1.0 (`1.0` is no platform).
        ("rack-1.0-1.0", vec![split("rack-1.0", "1.0")]),
        ("rack-v1.0", vec![]),
    ] {
        assert_eq!(splits(file), expected, "{file}");
    }
}

#[test]
fn a_gem_is_verified_against_its_info_file_fetched_through_the_cache() {
    let gems = gems("");
    let gem = request(Method::Get, "/gems/nokogiri-1.19.7.gem");
    let plan = gems.classify(&gem).unwrap();
    let sources = gems.checksum_documents(&gem, &plan);
    assert_eq!(
        sources,
        [ChecksumDocument {
            path: "/info/nokogiri".to_owned(),
            headers: Headers::new(),
            fetch: true,
        }]
    );
    let read = |request: &Request, source: &ChecksumDocument| {
        gems.document_checksums(request, source, info_document(INFO))
    };
    assert_eq!(
        read(&gem, &sources[0]),
        [Checksum::from_hex(CHECKSUM).unwrap()]
    );
    // A platform's own line.
    let platform = request(Method::Get, "/gems/nokogiri-1.19.7-x86_64-linux-gnu.gem");
    assert_eq!(
        read(&platform, &sources[0]),
        [
            Checksum::from_hex("25865ccb462f714e712fdf8906fde07849cb6704a808e3d629d75baa5af5dd3b")
                .unwrap()
        ]
    );
    // A platform the file does not list, a version it does not list: nothing to verify by.
    for path in [
        "/gems/nokogiri-1.19.7-java.gem",
        "/gems/nokogiri-9.9.9.gem",
        "/quick/Marshal.4.8/nokogiri-1.19.7.gemspec.rz",
    ] {
        assert!(
            read(&request(Method::Get, path), &sources[0]).is_empty(),
            "{path}"
        );
    }
    // A gemspec has no published digest.
    let gemspec = request(Method::Get, "/quick/Marshal.4.8/nokogiri-1.19.7.gemspec.rz");
    let plan = gems.classify(&gemspec).unwrap();
    assert_eq!(gems.checksum_documents(&gemspec, &plan), Vec::new());
    // An ambiguous name: the likeliest info file is fetched, the other read only if cached.
    let ambiguous = request(Method::Get, "/gems/bootstrap-4-rails-4.0.0.gem");
    let plan = gems.classify(&ambiguous).unwrap();
    let sources = gems.checksum_documents(&ambiguous, &plan);
    assert_eq!(
        sources
            .iter()
            .map(|source| (source.path.as_str(), source.fetch))
            .collect::<Vec<_>>(),
        [
            ("/info/bootstrap-4-rails", true),
            ("/info/bootstrap", false)
        ]
    );
    let other = format!("---\n4-rails-4.0.0 |checksum:{CHECKSUM}\n");
    assert_eq!(
        gems.document_checksums(&ambiguous, &sources[1], info_document(&other)),
        [Checksum::from_hex(CHECKSUM).unwrap()]
    );
}

#[test]
fn a_checksum_that_is_no_sha256_or_a_file_that_is_no_info_file_verifies_nothing() {
    for body in [
        "---\n1.19.7 |checksum:abcd\n",
        "1.19.7 |checksum:abe94507c54cb18f872777b16bdca4aad32b1abdc4c52fe843f1c80fbdf992b8\n",
        "---\n1.19.7 no requirements\n",
        "<html>not found</html>",
    ] {
        assert_eq!(index::checksum(body.as_bytes(), "1.19.7"), None, "{body}");
    }
}

#[test]
fn an_info_file_is_a_listing_and_a_gem_an_artefact_dated_by_it() {
    let gems = gems("");
    let aged = |target: &str| {
        let request = request(Method::Get, target);
        let plan = gems.classify(&request).unwrap();
        gems.aged(&request, &plan)
    };
    match aged("/info/nokogiri") {
        Some(Aged::Listing(listing)) => {
            assert_eq!(listing.package, "nokogiri");
            assert_eq!(listing.source, None);
            assert_eq!(listing.view, "");
        }
        other => panic!("{other:?}"),
    }
    for (path, version) in [
        (
            "/gems/nokogiri-1.19.7-x86_64-linux-gnu.gem",
            "1.19.7-x86_64-linux-gnu",
        ),
        ("/quick/Marshal.4.8/nokogiri-1.19.7.gemspec.rz", "1.19.7"),
    ] {
        match aged(path) {
            Some(Aged::Artefact(artefact)) => {
                assert_eq!(artefact.package, "nokogiri");
                assert_eq!(artefact.version, version);
                assert_eq!(artefact.released, None);
                assert_eq!(artefact.listing, Source::path("/info/nokogiri"));
            }
            other => panic!("{path}: {other:?}"),
        }
    }
    for path in ["/versions", "/names", "/specs.4.8.gz"] {
        assert_eq!(aged(path), None, "{path}");
    }
    // The denylist names a version on every platform.
    assert_eq!(gems.version_name("1.19.7-x86_64-linux-gnu"), "1.19.7");
    assert_eq!(gems.version_name("1.0.0-78be552b"), "1.0.0");
    assert_eq!(gems.version_name(" 1.19.7 "), "1.19.7");
}

#[test]
fn each_line_is_dated_by_its_created_at_or_unknown() {
    let at = |text| Released::At(cachedaddy_api::rfc3339(text).unwrap());
    let gems = gems("");
    let request = request(Method::Get, "/info/nokogiri");
    // The cutoff comes from the caller (and the plugin does not use it); a fixed one keeps the
    // test off the clock, which Miri's isolation refuses.
    let cutoff: SystemTime = cachedaddy_api::rfc3339("2026-12-01T00:00:00Z").unwrap();
    let releases = gems
        .release_times(&request, &info_document(INFO), &[], cutoff)
        .unwrap();
    assert_eq!(
        releases.versions,
        [
            ("1.0.0".to_owned(), Released::Unknown),
            (
                "1.19.7-x86_64-linux-gnu".to_owned(),
                at("2026-11-02T18:22:52Z")
            ),
            ("1.19.7".to_owned(), at("2026-11-02T18:22:56Z")),
        ]
    );
    assert_eq!(releases.more, Vec::new());
    for body in ["no head\n", "---\n1.0.0\n", "---\n|x\n", "\u{ff}"] {
        let document = Document {
            headers: Headers::new(),
            body: Bytes::copy_from_slice(body.as_bytes()),
        };
        assert!(
            matches!(
                gems.release_times(&request, &document, &[], cutoff),
                Err(Error::Invalid(_))
            ),
            "{body:?}"
        );
    }
}

#[test]
fn a_held_version_s_line_is_left_out_and_the_digests_and_etag_are_the_new_file_s() {
    let gems = gems("");
    let request = request(Method::Get, "/info/nokogiri");
    let plan = gems.classify(&request).unwrap();
    // Nothing held: the document as upstream sent it, its digests included.
    let same = gems
        .withhold(&request, info_document(INFO), &[], &[])
        .unwrap();
    assert_eq!(same, info_document(INFO));
    let written = gems
        .withhold(
            &request,
            info_document(INFO),
            &[],
            &["1.19.7-x86_64-linux-gnu".to_owned()],
        )
        .unwrap();
    let expected = concat!(
        "---\n",
        "1.0.0 |checksum:b1147fd2991884dfbac9b101b0c88a0f0fc71abbd1bd24fb29cde3fdfc8ebd77\n",
        "1.19.7 mini_portile2:~> 2.8.2,racc:~> 1.4|checksum:abe94507c54cb18f872777b16bdca4aad32b1abdc4c52fe843f1c80fbdf992b8,ruby:>= 3.2,created_at:2026-11-02T18:22:56Z\n",
    );
    assert_eq!(std::str::from_utf8(&written.body).unwrap(), expected);
    // The digest of the file served, base64 of its SHA-256 (RFC 9530); upstream's go.
    assert_eq!(
        written.headers.iter().collect::<Vec<_>>(),
        [
            ("content-type", "text/plain; charset=utf-8"),
            ("etag", "\"842211a0b65af82e789354b6cfaac542\""),
            (
                "repr-digest",
                index::repr_digest(expected.as_bytes()).as_str()
            ),
        ]
    );
    assert_eq!(
        index::repr_digest(b""),
        "sha-256=:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=:"
    );
    // Its ETag is its MD5, as Bundler 2.4 checks it; RFC 1321's own test vectors.
    assert_eq!(index::etag(b""), "\"d41d8cd98f00b204e9800998ecf8427e\"");
    assert_eq!(index::etag(b"abc"), "\"900150983cd24fb0d6963f7d28e17f72\"");
    assert_eq!(
        gems.written_etag(&plan, b"abc").as_deref(),
        Some("\"900150983cd24fb0d6963f7d28e17f72\"")
    );
    // Lines without a final newline, and with CRLF, are kept as they are.
    let crlf = "---\r\n1.0 |checksum:aa\r\n2.0 |checksum:bb,created_at:2026-11-02T18:22:56Z";
    let written = gems
        .withhold(&request, info_document(crlf), &[], &["1.0".to_owned()])
        .unwrap();
    assert_eq!(
        written.body,
        "---\r\n2.0 |checksum:bb,created_at:2026-11-02T18:22:56Z"
    );
    // Only an info file's ETag is the protocol's.
    let versions = gems
        .classify(&self::request(Method::Get, "/versions"))
        .unwrap();
    assert_eq!(gems.written_etag(&versions, b"abc"), None);
}

#[test]
fn the_ttls_and_negative_ttl_are_configurable() {
    let gems = gems("index_ttl = '10s'\nfull_index_ttl = '1h'\nnegative_ttl = '0s'");
    assert_eq!(
        get(&gems, "/info/rack").unwrap().class,
        Class::Mutable {
            ttl: Duration::from_secs(10)
        }
    );
    assert_eq!(
        get(&gems, "/versions").unwrap().class,
        Class::Mutable {
            ttl: Duration::from_hours(1)
        }
    );
    assert_eq!(gems.negative_ttl(), Duration::ZERO);
}

#[test]
fn clients_are_told_the_mirror_the_source_and_the_gem_source() {
    let description =
        gems("").describe(&ClientBase::new("https", "cache.example.org", "/rubygems"));
    let settings: Vec<&str> = description
        .clients
        .iter()
        .map(|setting| setting.setting.as_str())
        .collect();
    assert_eq!(
        settings,
        [
            "bundle config set --global mirror.https://rubygems.org https://cache.example.org/rubygems/",
            "source \"https://cache.example.org/rubygems/\"",
            "gem sources --add https://cache.example.org/rubygems/ --remove https://rubygems.org/",
        ]
    );
    assert_eq!(description.reference, "ecosystems/rubygems");
    let gems = gems("");
    for path in &description.paths {
        let concrete = path
            .path
            .replace("{gem}", "rack")
            .replace("{file}", "rack-3.1.8.gem");
        let concrete = concrete.replace(
            "/quick/Marshal.4.8/rack-3.1.8.gem",
            "/quick/Marshal.4.8/rack-3.1.8.gemspec.rz",
        );
        assert!(get(&gems, &concrete).is_ok(), "{concrete}");
    }
}
