use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{
    Aged, Algorithm, Artefact, CacheKey, Checksum, ChecksumDocument, Class, Document, Error,
    Headers, Method, Protocol, Released, Request, Source,
};

use crate::shards::tests::{index, shard, zstd};
use crate::{Conda, CondaConfig};

fn conda(extra: &str) -> Conda {
    let config: CondaConfig =
        toml::from_str(&format!("upstream = 'https://conda.anaconda.org'\n{extra}")).unwrap();
    Conda::new(config)
}

fn get(path: &str) -> Request {
    Request {
        method: Method::Get,
        path: path.to_owned(),
        query: None,
        headers: Headers::new(),
        base_url: "https://cache.example.org/conda".to_owned(),
        body: Bytes::new(),
    }
}

fn document(body: Vec<u8>) -> Document {
    Document {
        headers: Headers::new(),
        body: body.into(),
    }
}

const HASH: &str = "d7bba98d05f73dd7fdfb798e12b9c2de9eac2e1b1d1845056b94cff641778fa7";
const FILE: &str = "numpy-2.3.0-py312h_0.conda";

#[test]
fn repodata_is_mutable_and_packages_and_shards_are_kept() {
    let conda = conda("");
    let mutable = |minutes| Class::Mutable {
        ttl: Duration::from_mins(minutes),
    };
    for (path, class, compressible) in [
        ("/conda-forge/linux-64/repodata.json", mutable(10), true),
        (
            "/conda-forge/linux-64/repodata.json.zst",
            mutable(10),
            false,
        ),
        (
            "/conda-forge/linux-64/repodata.json.bz2",
            mutable(10),
            false,
        ),
        (
            "/conda-forge/noarch/current_repodata.json",
            mutable(10),
            true,
        ),
        ("/conda-forge/noarch/run_exports.json", mutable(10), true),
        ("/conda-forge/linux-64/repodata.jlap", mutable(10), false),
        ("/conda-forge/channeldata.json", mutable(10), true),
        ("/pkgs/main/linux-64/repodata.json", mutable(10), true),
        (
            "/conda-forge/linux-64/repodata_shards.msgpack.zst",
            mutable(1),
            false,
        ),
        (
            "/conda-forge/linux-64/numpy-2.3.0-py312h_0.conda",
            Class::Immutable,
            false,
        ),
        (
            "/conda-forge/label/broken/win-64/vs2015_runtime-14.0-0.tar.bz2",
            Class::Immutable,
            false,
        ),
    ] {
        let plan = conda.classify(&get(path)).unwrap();
        assert_eq!(plan.class, class, "{path}");
        assert_eq!(plan.key, CacheKey::new(path));
        assert_eq!(plan.upstreams.len(), 1);
        assert_eq!(
            plan.upstreams[0].url,
            format!("https://conda.anaconda.org{path}")
        );
        assert_eq!(plan.expected_digest, None, "{path}");
        assert!(!plan.rewrite);
        assert_eq!(conda.compressible(&plan), compressible, "{path}");
    }
    let package = conda
        .classify(&get(
            "/conda-forge/linux-64/python-dateutil-2.9.0-pyhd8ed1ab_1.conda",
        ))
        .unwrap();
    assert_eq!(package.group.as_deref(), Some("python-dateutil"));
    // A shard is named by its digest, in either layout.
    for path in [
        format!("/conda-forge/linux-64/{HASH}.msgpack.zst"),
        format!("/conda-forge/linux-64/shards/{HASH}.msgpack.zst"),
    ] {
        let plan = conda.classify(&get(&path)).unwrap();
        assert_eq!(plan.class, Class::Immutable);
        assert_eq!(plan.expected_digest, Some(HASH.parse().unwrap()));
        assert_eq!(
            plan.upstreams[0].url,
            format!("https://conda.anaconda.org{path}")
        );
    }
    // The cache's own path of a package's shard is planned from the shard index.
    let own = conda
        .classify(&get("/conda-forge/linux-64/_shard/numpy"))
        .unwrap();
    assert_eq!(own.class, Class::Dependent);
    assert_eq!(own.upstreams, Vec::new());
    assert_eq!(
        conda
            .dependency(&get("/conda-forge/linux-64/_shard/numpy"))
            .unwrap(),
        "/conda-forge/linux-64/repodata_shards.msgpack.zst"
    );
}

#[test]
fn a_head_of_repodata_is_passed_through_and_fills_nothing() {
    let conda = conda("");
    let head = |path: &str| Request {
        method: Method::Head,
        ..get(path)
    };
    for path in [
        "/conda-forge/linux-64/repodata.json.zst",
        "/conda-forge/linux-64/repodata.json",
        "/conda-forge/noarch/current_repodata.json.bz2",
    ] {
        let plan = conda.classify(&head(path)).unwrap();
        assert_eq!(plan.class, Class::PassThrough, "{path}");
        assert_eq!(plan.upstreams[0].method, Method::Head);
        assert_eq!(
            plan.upstreams[0].url,
            format!("https://conda.anaconda.org{path}")
        );
    }
    // Everything else is answered from the cache, as a `GET` is.
    for path in [
        "/conda-forge/linux-64/repodata_shards.msgpack.zst",
        "/conda-forge/channeldata.json",
        "/conda-forge/linux-64/numpy-2.3.0-py312h_0.conda",
    ] {
        assert_eq!(
            conda.classify(&head(path)).unwrap(),
            conda.classify(&get(path)).unwrap(),
            "{path}"
        );
    }
}

#[test]
fn only_reads_of_known_files_of_served_channels_are_answered() {
    let some = conda("channels = ['conda-forge']");
    assert!(
        some.classify(&get("/conda-forge/linux-64/repodata.json"))
            .is_ok()
    );
    assert!(
        some.classify(&get("/conda-forge/label/rc/linux-64/repodata.json"))
            .is_ok()
    );
    for path in [
        "/bioconda/linux-64/repodata.json",
        "/conda-forge/linux-64/index.html",
        "/conda-forge/linux-64/",
        "/conda-forge/linux-64/numpy-1.0.whl",
    ] {
        assert!(
            matches!(some.classify(&get(path)), Err(Error::NotFound)),
            "{path}"
        );
    }
    let mut query = get("/conda-forge/linux-64/repodata.json");
    query.query = Some("x=1".to_owned());
    assert!(matches!(some.classify(&query), Err(Error::NotFound)));
    let mut post = get("/conda-forge/linux-64/repodata.json");
    post.method = Method::Post;
    assert!(matches!(some.classify(&post), Err(Error::Unsupported(_))));
    assert!(
        conda("")
            .classify(&get("/bioconda/linux-64/repodata.json"))
            .is_ok()
    );
}

#[test]
fn a_packages_shard_is_found_through_the_shard_index() {
    let conda = conda("");
    let hash = [0xd7; 32];
    let hex = "d7".repeat(32);
    let request = get("/conda-forge/linux-64/_shard/numpy");
    // Beside the index, as conda.anaconda.org has it (no `shards_base_url`).
    for (base, path) in [
        (None, format!("/conda-forge/linux-64/{hex}.msgpack.zst")),
        (Some(""), format!("/conda-forge/linux-64/{hex}.msgpack.zst")),
        (
            Some("./shards/"),
            format!("/conda-forge/linux-64/shards/{hex}.msgpack.zst"),
        ),
        (
            Some("https://conda.anaconda.org/conda-forge/linux-64/shards/"),
            format!("/conda-forge/linux-64/shards/{hex}.msgpack.zst"),
        ),
        (
            Some("/conda-forge/linux-64/"),
            format!("/conda-forge/linux-64/{hex}.msgpack.zst"),
        ),
    ] {
        let index = zstd(&index(base, &[("python", [1; 32]), ("numpy", hash)]));
        let plan = conda.resolve(&request, document(index)).unwrap();
        assert_eq!(plan.key, CacheKey::new(&path), "{base:?}");
        assert_eq!(plan.class, Class::Immutable);
        assert_eq!(plan.expected_digest, Some(hex.parse().unwrap()));
        assert_eq!(
            plan.upstreams[0].url,
            format!("https://conda.anaconda.org{path}")
        );
    }
    // Shards elsewhere, a package the index does not name, or no index at all.
    for base in [
        "https://cdn.example.org/shards/",
        "https://conda.anaconda.org.example.org/",
        "../../../../",
        "../other/",
    ] {
        let index = zstd(&index(Some(base), &[("numpy", hash)]));
        assert!(
            matches!(
                conda.resolve(&request, document(index)),
                Err(Error::NotFound)
            ),
            "{base}"
        );
    }
    let without = zstd(&index(None, &[("python", hash)]));
    assert!(matches!(
        conda.resolve(&request, document(without)),
        Err(Error::NotFound)
    ));
    for garbage in [b"not zstd".to_vec(), zstd(b"\xc1")] {
        assert!(matches!(
            conda.resolve(&request, document(garbage)),
            Err(Error::Invalid(_))
        ));
    }
}

#[test]
fn a_package_is_verified_against_its_shards_sha256() {
    let conda = conda("");
    let request = get(&format!("/conda-forge/linux-64/{FILE}"));
    let plan = conda.classify(&request).unwrap();
    let documents = conda.checksum_documents(&request, &plan);
    assert_eq!(
        documents,
        [ChecksumDocument {
            path: "/conda-forge/linux-64/_shard/numpy".to_owned(),
            headers: Headers::new(),
            fetch: true,
        }]
    );
    let shard = zstd(&shard(&[
        (FILE, [7; 32], Some(1_700_000_000_000)),
        ("numpy-2.3.0-py312h_0.tar.bz2", [8; 32], None),
    ]));
    assert_eq!(
        conda.document_checksums(&request, &documents[0], document(shard.clone())),
        [Checksum {
            algorithm: Algorithm::Sha256,
            value: vec![7; 32],
        }]
    );
    let old = get("/conda-forge/linux-64/numpy-2.3.0-py312h_0.tar.bz2");
    assert_eq!(
        conda.document_checksums(&old, &documents[0], document(shard.clone()))[0].value,
        vec![8; 32]
    );
    // A file the shard does not name, or no shard, names nothing.
    let other = get("/conda-forge/linux-64/numpy-2.4.0-py312h_0.conda");
    assert_eq!(
        conda.document_checksums(&other, &documents[0], document(shard)),
        Vec::new()
    );
    assert_eq!(
        conda.document_checksums(&request, &documents[0], document(b"x".to_vec())),
        Vec::new()
    );
    // Nothing else is checked against a shard.
    for path in [
        "/conda-forge/linux-64/repodata.json",
        "/conda-forge/linux-64/_shard/numpy",
    ] {
        let request = get(path);
        let plan = conda.classify(&request).unwrap();
        assert!(
            conda.checksum_documents(&request, &plan).is_empty(),
            "{path}"
        );
    }
}

#[test]
fn a_package_is_dated_by_its_shard_and_an_undated_one_is_let_through() {
    let conda = conda("");
    let request = get(&format!("/conda-forge/linux-64/{FILE}"));
    let plan = conda.classify(&request).unwrap();
    assert_eq!(
        conda.aged(&request, &plan),
        Some(Aged::Artefact(Artefact {
            package: "numpy".to_owned(),
            version: FILE.to_owned(),
            released: None,
            listing: Source::path("/conda-forge/linux-64/_shard/numpy"),
        }))
    );
    for path in [
        "/conda-forge/linux-64/run_exports.json",
        "/conda-forge/channeldata.json",
    ] {
        let request = get(path);
        let plan = conda.classify(&request).unwrap();
        assert_eq!(conda.aged(&request, &plan), None, "{path}");
    }
    let at = 1_700_000_000_000;
    // The cutoff comes from the caller (and the plugin does not use it); a fixed one keeps the
    // test off the clock, which Miri's isolation refuses.
    let cutoff = SystemTime::UNIX_EPOCH + Duration::from_millis(at);
    let shard = zstd(&shard(&[
        (FILE, [7; 32], Some(at)),
        ("numpy-1.10.4-py27_0.tar.bz2", [8; 32], None),
    ]));
    let releases = conda
        .release_times(
            &get("/conda-forge/linux-64/_shard/numpy"),
            &document(shard),
            &[],
            cutoff,
        )
        .unwrap();
    assert_eq!(releases.more, Vec::<Source>::new());
    let mut versions = releases.versions;
    versions.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        versions,
        [
            (
                "numpy-1.10.4-py27_0.tar.bz2".to_owned(),
                Released::At(SystemTime::UNIX_EPOCH)
            ),
            (
                FILE.to_owned(),
                Released::At(SystemTime::UNIX_EPOCH + Duration::from_millis(at))
            ),
        ]
    );
    assert!(matches!(
        conda.release_times(&request, &document(b"x".to_vec()), &[], cutoff),
        Err(Error::Invalid(_))
    ));
    // The denylist names versions; a file's is read out of its name.
    assert_eq!(conda.version_name(FILE), "2.3.0");
    assert_eq!(conda.version_name("2.3.0RC1"), "2.3.0rc1");
    assert_eq!(conda.package_name("PyYAML"), "pyyaml");
    assert_eq!(
        conda.artefact_version(&request, &plan),
        Some(("numpy".to_owned(), FILE.to_owned()))
    );
}

#[test]
fn clients_are_told_their_settings() {
    let base = cachedaddy_api::ClientBase::new("https", "cache.example.org", "/conda");
    let community = conda("").describe(&base);
    assert_eq!(community.reference, "ecosystems/conda");
    assert_eq!(
        community.clients[0].setting,
        "channel_alias: https://cache.example.org/conda"
    );
    assert_eq!(
        community.clients[1].setting,
        "[mirrors]\n\"https://conda.anaconda.org\" = [\"https://cache.example.org/conda\"]"
    );
    let defaults: CondaConfig = toml::from_str("upstream = 'https://repo.anaconda.com'").unwrap();
    let base = cachedaddy_api::ClientBase::new("https", "cache.example.org", "/anaconda");
    assert_eq!(
        Conda::new(defaults).describe(&base).clients[0].setting,
        "default_channels:\n  - https://cache.example.org/anaconda/pkgs/main\n  - https://cache.example.org/anaconda/pkgs/r"
    );
}

/// A subdir's repodata: one undated file, one old, two new (one of another package).
const REPODATA: &str = r#"{"info":{"subdir":"linux-64"},"packages":{"numpy-1.10.4-py27_0.tar.bz2":{"name":"numpy"}},"packages.conda":{"numpy-2.2.0-py312h_0.conda":{"timestamp":1600000000000},"numpy-2.3.0-py312h_0.conda":{"timestamp":1700000100000},"SciPy-1.0-0.conda":{"timestamp":1700000200000}},"repodata_version":1}"#;

/// The repodata `form` is written in, and read back as JSON.
fn repodata_round_trip(form: crate::codec::Form) {
    use std::io::{Read as _, Write as _};
    let conda = conda("");
    let file = match form {
        crate::codec::Form::Plain => "repodata.json",
        crate::codec::Form::Zstd => "repodata.json.zst",
        crate::codec::Form::Bzip2 => "current_repodata.json.bz2",
    };
    let request = get(&format!("/conda-forge/linux-64/{file}"));
    let mut writer = form.writer(1 << 20).unwrap();
    writer.write_all(REPODATA.as_bytes()).unwrap();
    let body = writer.finish().unwrap();
    let cutoff = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let releases = conda
        .release_times(&request, &document(body.clone()), &[], cutoff)
        .unwrap();
    let new = |file: &str, ms| {
        (
            file.to_owned(),
            Released::At(SystemTime::UNIX_EPOCH + Duration::from_millis(ms)),
        )
    };
    // Only what is newer than the cutoff: the old and the undated cannot be held.
    assert_eq!(
        releases.versions,
        [
            new("numpy-2.3.0-py312h_0.conda", 1_700_000_100_000),
            new("SciPy-1.0-0.conda", 1_700_000_200_000),
        ]
    );
    // Nothing held: served as upstream sent it.
    let same = conda
        .withhold(&request, document(body.clone()), &[], &[])
        .unwrap();
    assert_eq!(same.body, body);
    let held = ["numpy-2.3.0-py312h_0.conda".to_owned()];
    let written = conda
        .withhold(&request, document(body), &[], &held)
        .unwrap();
    let mut text = String::new();
    form.reader(&written.body)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    let left: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut expected: serde_json::Value = serde_json::from_str(REPODATA).unwrap();
    expected["packages.conda"]
        .as_object_mut()
        .unwrap()
        .remove("numpy-2.3.0-py312h_0.conda");
    assert_eq!(left, expected, "{file}");
}

#[test]
fn repodata_is_a_listing_of_every_packages_files_and_held_ones_are_left_out() {
    let conda = conda("");
    for file in [
        "repodata.json",
        "repodata.json.zst",
        "repodata.json.bz2",
        "current_repodata.json",
        "current_repodata.json.zst",
        "current_repodata.json.bz2",
        "repodata.jlap",
        "repodata_shards.msgpack.zst",
    ] {
        let request = get(&format!("/conda-forge/linux-64/{file}"));
        let plan = conda.classify(&request).unwrap();
        assert_eq!(
            conda.aged(&request, &plan),
            Some(Aged::Listing(cachedaddy_api::Listing {
                package: String::new(),
                source: None,
                view: String::new(),
            })),
            "{file}"
        );
    }
    // A probe of a form is passed through: nothing to filter.
    let mut probe = get("/conda-forge/linux-64/repodata.json.zst");
    probe.method = Method::Head;
    let plan = conda.classify(&probe).unwrap();
    assert_eq!(conda.aged(&probe, &plan), None);
    // Each file is judged by its own package's age.
    assert_eq!(
        conda.version_package("SciPy-1.0-0.conda"),
        Some("scipy".to_owned())
    );
    assert_eq!(conda.version_package("not a file"), None);
    assert_eq!(conda.undated(), Released::At(SystemTime::UNIX_EPOCH));
    repodata_round_trip(crate::codec::Form::Plain);
    repodata_round_trip(crate::codec::Form::Bzip2);
    // Broken repodata cannot be read: 502, never served unfiltered.
    let request = get("/conda-forge/linux-64/repodata.json");
    assert!(matches!(
        conda.release_times(
            &request,
            &document(b"{\"packages\":".to_vec()),
            &[],
            SystemTime::UNIX_EPOCH
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        conda.withhold(
            &request,
            document(b"[]".to_vec()),
            &[],
            &["a-1-0.conda".to_owned()]
        ),
        Err(Error::Invalid(_))
    ));
}

#[test]
#[cfg_attr(miri, ignore = "zstd is a C library")]
fn zstd_repodata_is_written_again_as_zstd() {
    repodata_round_trip(crate::codec::Form::Zstd);
}

#[test]
fn the_shard_index_and_the_patch_log_are_withheld() {
    let conda = conda("");
    for file in ["repodata_shards.msgpack.zst", "repodata.jlap"] {
        let request = get(&format!("/conda-forge/linux-64/{file}"));
        let releases = conda
            .release_times(
                &request,
                &document(b"x".to_vec()),
                &[],
                SystemTime::UNIX_EPOCH,
            )
            .unwrap();
        assert_eq!(releases.versions, []);
        // Refused even with nothing held: a client falls back to repodata, which is filtered.
        assert!(matches!(
            conda.withhold(&request, document(b"x".to_vec()), &[], &[]),
            Err(Error::NotFound)
        ));
    }
}
