//! The binary crate's in-process tests, as one test binary: each file here is a module, not a
//! binary of its own, so the tests link once and run together. A file that needs plugins says
//! so with its own `#![cfg(...)]`, which leaves its module out of a build without them.
//!
//! A new file here gets a `mod` line below (`every_file_is_a_module` fails until it has one); a
//! test file directly in `tests/` would be a binary of its own again.

mod actions;
mod apk;
mod apt;
mod arch;
mod auth;
mod cache_host;
mod chef;
mod composer;
mod conan;
mod conda;
mod cpan;
mod cran;
mod crates;
mod docs;
mod freebsd;
mod galaxy;
mod git;
mod github;
mod go;
mod govulndb;
mod helm;
mod hex;
mod homebrew;
mod http;
mod huggingface;
mod julia;
mod log_level;
mod maven;
mod min_age;
mod notify;
mod npm;
mod nuget;
mod oci;
mod patch_runner;
mod r#pub;
mod pypi;
mod replicas;
mod rpm;
mod rubygems;
mod startup;
mod swift;
mod terraform;
mod tuf;

// The shared helpers, built when a module that uses them is: a module using one adds its
// features here, or a feature set with only it would find the helper missing.
#[cfg(all(
    feature = "blob-fs",
    feature = "meta-redb",
    any(
        feature = "proto-composer",
        feature = "proto-conda",
        feature = "proto-crates",
        feature = "proto-git",
        feature = "proto-helm",
        feature = "proto-huggingface",
        feature = "proto-npm",
        feature = "proto-nuget",
    )
))]
mod common;
#[cfg(all(feature = "meta-redb", feature = "blob-fs", feature = "proto-http"))]
mod spawned;

/// Every `.rs` file in this directory is declared above, and no test file sits directly in
/// `tests/`: an undeclared file would never be compiled, and its tests would silently not run.
#[test]
fn every_file_is_a_module() {
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/it");
    let main = std::fs::read_to_string(here.join("main.rs")).unwrap();
    let declared: Vec<&str> = main
        .lines()
        .filter_map(|line| line.strip_prefix("mod ")?.strip_suffix(';'))
        .map(|name| name.trim_start_matches("r#"))
        .collect();
    let mut undeclared = Vec::new();
    for entry in std::fs::read_dir(&here).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_str().unwrap().to_owned();
        let module = if path.is_dir() {
            path.join("mod.rs").exists()
        } else {
            path.extension().is_some_and(|extension| extension == "rs") && name != "main"
        };
        if module && !declared.contains(&name.as_str()) {
            undeclared.push(name);
        }
    }
    assert!(
        undeclared.is_empty(),
        "not declared in main.rs: {undeclared:?}"
    );
    let outside: Vec<_> = std::fs::read_dir(here.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "rs"))
        .collect();
    assert!(
        outside.is_empty(),
        "test files outside tests/it, each a binary of its own: {outside:?}"
    );
}
