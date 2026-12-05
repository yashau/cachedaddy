//! The multi-ecosystem example (`docs/examples/cache-host.toml`): one host serving every
//! ecosystem by its own name under one wildcard, one ACME certificate through a delegated
//! challenge zone, HTTPS everywhere and plain HTTP for apt alone. Checked as every shipped
//! example is: the binary's `check-config` accepts it and prints it resolved.
#![cfg(all(
    feature = "proto-actions",
    feature = "proto-apk",
    feature = "proto-apt",
    feature = "proto-arch",
    feature = "proto-composer",
    feature = "proto-cpan",
    feature = "proto-crates",
    feature = "proto-cran",
    feature = "proto-go",
    feature = "proto-http",
    feature = "proto-npm",
    feature = "proto-oci",
    feature = "proto-pypi",
    feature = "dns-cloudflare",
    feature = "blob-fs",
    feature = "meta-redb"
))]

/// The shipped example configuration is valid, and check-config prints it resolved.
#[test]
fn check_config_accepts_the_example() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/cache-host.toml"
    );
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_cachedaddy"))
        .args(["check-config", "--config", example])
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
        r#"type = "arch""#,
        r#"type = "cran""#,
        r#"type = "cpan""#,
        // The Go vulnerability database's preset, expanded.
        r#"upstream = ["https://vuln.go.dev"]"#,
    ] {
        assert!(stdout.contains(printed), "{printed} not in:\n{stdout}");
    }
}
