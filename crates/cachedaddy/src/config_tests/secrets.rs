//! Secrets read from files: which keys may name one, the file's permissions, and a reload
//! that sees a changed file.

use super::{dummy_cache, loaded, problems, secret_file};
use crate::config::{render, restart_only_changes};
#[cfg(all(feature = "coord-pg", feature = "blob-fs", feature = "meta-redb"))]
use {super::vars, crate::config::parse};

#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and files, which Miri's isolation refuses"
)]
fn secrets_are_read_from_files() {
    let dir = tempfile::tempdir().unwrap();
    let header = secret_file(&dir, "authorization", "Bearer from-a-file\n", 0o400);
    let token = secret_file(&dir, "token", "cache-token\r\n", 0o440);
    let exporter = secret_file(&dir, "exporter", "exporter-token", 0o600);
    let text = dummy_cache(&format!(
        "token_file = {token:?}\nfetch = {{ headers = {{ authorization_file = {header:?} }} }}\n\n[[exporter]]\ntype = \"dummy\""
    ));
    let config = loaded(
        &text,
        &[("CACHEDADDY_EXPORTER__DUMMY__TOKEN_FILE", &exporter)],
    )
    .config;
    let authorization = &config.cache[0].common.fetch.headers["authorization"];
    assert_eq!(
        authorization.expose(),
        "Bearer from-a-file",
        "one newline trimmed"
    );
    assert_eq!(authorization.file(), Some(std::path::Path::new(&header)));
    let rendered = render(&config).unwrap();
    for (path, secret) in [
        (&header, "from-a-file"),
        (&token, "cache-token"),
        (&exporter, "exporter-token"),
    ] {
        assert!(!rendered.contains(secret), "{rendered}");
        assert!(
            rendered.contains(&format!("\"<redacted, read from {path}>\"")),
            "{rendered}"
        );
    }
    assert!(
        rendered.contains(&format!(
            "authorization = \"<redacted, read from {header}>\""
        )),
        "printed under the secret's own key: {rendered}"
    );
}

/// The PostgreSQL coordinator's section adds keys of its own to the connection's: its `ca_file`
/// is a path, as `[metadata]`'s is, not a secret read from a file into `ca`, and its
/// `password_file` is one.
#[cfg(all(feature = "coord-pg", feature = "blob-fs", feature = "meta-redb"))]
#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and files, which Miri's isolation refuses"
)]
fn the_coordinators_ca_file_is_a_path_and_its_password_file_a_secret() {
    let dir = tempfile::tempdir().unwrap();
    let password = secret_file(&dir, "password", "hunter2", 0o400);
    let text = format!(
        "[blob]\ntype = \"fs\"\npath = \"/var/lib/x\"\n[metadata]\ntype = \"redb\"\npath = \"/var/lib/x.redb\"\n[coordination]\ntype = \"postgres\"\nca_file = \"/etc/cachedaddy/db-ca.pem\"\npassword_file = {password:?}\nowner = \"replica-1:9465\"\n"
    );
    let config = parse(&text, vars(&[]), &crate::registry::Registry::compiled_in())
        .unwrap_or_else(|problems| panic!("{problems:#?}"))
        .config;
    let rendered = render(&config).unwrap();
    assert!(
        rendered.contains("ca_file = \"/etc/cachedaddy/db-ca.pem\""),
        "{rendered}"
    );
    assert!(!rendered.contains("hunter2"), "{rendered}");
    assert!(
        rendered.contains(&format!("\"<redacted, read from {password}>\"")),
        "{rendered}"
    );
}

#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and files, which Miri's isolation refuses"
)]
fn a_secret_file_is_refused_when_others_may_use_it_or_it_is_unusable() {
    let dir = tempfile::tempdir().unwrap();
    let open = secret_file(&dir, "open", "s3cret", 0o644);
    let writable = secret_file(&dir, "writable", "s3cret", 0o602);
    let empty = secret_file(&dir, "empty", "\n", 0o400);
    let missing = dir.path().join("missing");
    let missing = missing.to_str().unwrap();
    let advice = "make it readable by the server's user or group alone, such as 0400 or 0440";
    for (value, expected) in [
        (
            format!("{open:?}"),
            format!("{open} is readable by other users (mode 0644); {advice}"),
        ),
        (
            format!("{writable:?}"),
            format!("{writable} is writable by other users (mode 0602); {advice}"),
        ),
        (format!("{empty:?}"), format!("{empty} is empty")),
        (
            format!("{missing:?}"),
            format!("cannot read {missing}: No such file or directory (os error 2)"),
        ),
        (
            "\"relative/token\"".to_owned(),
            "\"relative/token\" is not an absolute path".to_owned(),
        ),
    ] {
        assert_eq!(
            problems(&dummy_cache(&format!("token_file = {value}")), &[]),
            [format!("cache.npm: token_file: {expected}")]
        );
    }
    assert_eq!(
        problems(&dummy_cache("token_file = 1"), &[]),
        ["cache.npm: token_file: expected the path of the file that holds `token`"]
    );
}

#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and files, which Miri's isolation refuses"
)]
fn a_secret_is_given_once_and_only_a_secret_comes_from_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let token = secret_file(&dir, "token", "s3cret", 0o400);
    let both = "cache.npm: both `token` and `token_file` are set; set one";
    assert_eq!(
        problems(
            &dummy_cache(&format!("token = \"inline\"\ntoken_file = {token:?}")),
            &[]
        ),
        [both]
    );
    assert_eq!(
        problems(
            &dummy_cache("token = \"inline\""),
            &[("CACHEDADDY_CACHE__NPM__TOKEN_FILE", &token)]
        ),
        [both]
    );
    assert_eq!(
        problems(&dummy_cache(&format!("upstream_file = {token:?}")), &[]),
        ["cache.npm.upstream: upstream_file: only a secret can be read from a file"]
    );
}

#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and files, which Miri's isolation refuses"
)]
fn a_reload_counts_a_changed_secret_file_of_a_restart_only_section() {
    let dir = tempfile::tempdir().unwrap();
    let token = secret_file(&dir, "token", "first", 0o600);
    let text = format!(
        "[blob]\ntype = \"dummy\"\ntoken_file = {token:?}\n\n[metadata]\ntype = \"dummy\"\n"
    );
    let running = loaded(&text, &[]).config;
    assert_eq!(
        restart_only_changes(&running, &loaded(&text, &[]).config),
        Vec::<&str>::new()
    );
    std::fs::write(&token, "second").unwrap();
    assert_eq!(
        restart_only_changes(&running, &loaded(&text, &[]).config),
        ["blob"],
        "the file is read again, and what it holds counts"
    );
}
