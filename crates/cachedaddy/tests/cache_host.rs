//! The multi-ecosystem example (`docs/examples/cache-host.toml`): one host serving every
//! ecosystem by its own name under one wildcard, one ACME certificate through a delegated
//! challenge zone, HTTPS everywhere and plain HTTP for apt alone. Checked as every shipped
//! example is: the binary's `check-config` accepts it and prints it resolved; and it has a cache
//! of every protocol the binary registers, so a new one cannot be left out.
#![cfg(all(
    feature = "proto-actions",
    feature = "proto-apk",
    feature = "proto-apt",
    feature = "proto-arch",
    feature = "proto-composer",
    feature = "proto-conda",
    feature = "proto-cpan",
    feature = "proto-crates",
    feature = "proto-cran",
    feature = "proto-freebsd",
    feature = "proto-git",
    feature = "proto-go",
    feature = "proto-helm",
    feature = "proto-hex",
    feature = "proto-http",
    feature = "proto-huggingface",
    feature = "proto-maven",
    feature = "proto-npm",
    feature = "proto-nuget",
    feature = "proto-oci",
    feature = "proto-pub",
    feature = "proto-pypi",
    feature = "proto-rpm",
    feature = "proto-rubygems",
    feature = "proto-swift",
    feature = "proto-terraform",
    feature = "proto-tuf",
    feature = "dns-cloudflare",
    feature = "blob-fs",
    feature = "meta-redb"
))]

use cachedaddy::registry::Registry;

const EXAMPLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/examples/cache-host.toml"
);

/// The shipped example configuration is valid, and check-config prints it resolved.
#[test]
fn check_config_accepts_the_example() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_cachedaddy"))
        .args(["check-config", "--config", EXAMPLE])
        .env_clear()
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for printed in [
        r#"certificate = "main""#,
        r#"names = ["cache.example.org", "*.cache.example.org"]"#,
        r#"default_registry = "docker.io""#,
        r#"path_prefix = "/whl/cpu""#,
        r#"max_size = "800GiB""#,
        r#"max_idle = "30d""#,
        r#"listeners = ["http", "https"]"#,
        // The Go vulnerability database's preset, expanded.
        r#"upstream = ["https://vuln.go.dev"]"#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}

/// Every protocol the binary registers has a cache in the example.
#[test]
fn the_example_has_a_cache_of_every_protocol() {
    let text = std::fs::read_to_string(EXAMPLE).unwrap();
    let example: toml::Table = toml::from_str(&text).unwrap();
    let types: Vec<&str> = example["cache"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|cache| cache.get("type")?.as_str())
        .collect();
    let missing: Vec<&str> = Registry::compiled_in()
        .protocol
        .types()
        .into_iter()
        .filter(|protocol| !types.contains(protocol))
        .collect();
    assert!(
        missing.is_empty(),
        "docs/examples/cache-host.toml has no cache of type {missing:?}"
    );
}
