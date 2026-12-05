//! Listener names and the caches' `listeners`.

use super::{MINIMAL, loaded, problems};
use crate::config::render;

/// Plain HTTP on :80, HTTPS on :443, an unnamed local listener, and a cache with credentials.
const LISTENERS: &str = r#"
[[listener]]
name = "http"
address = "0.0.0.0:80"

[[listener]]
name = "https"
address = "[::]:443"
tls = { cert = "/etc/cachedaddy/cert.pem", key = "/etc/cachedaddy/key.pem" }

[[listener]]
address = "127.0.0.1:8080"

[[cache]]
name = "apt"
type = "dummy"
hosts = ["apt.example.org"]

[[cache]]
name = "npm"
type = "dummy"
hosts = ["npm.example.org"]
listeners = ["https"]

[[cache]]
name = "private"
type = "dummy"
hosts = ["private.example.org"]
listeners = ["https"]
auth = ["local"]

[[auth]]
name = "local"
type = "dummy"

[blob]
type = "dummy"

[metadata]
type = "dummy"
"#;

/// The line `private`'s `listeners` is on.
const PRIVATE: &str = "listeners = [\"https\"]\nauth";

fn warnings(text: &str) -> Vec<String> {
    loaded(text, &[])
        .warnings
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[test]
fn a_listener_is_named_by_its_name_or_else_its_address() {
    let loaded = loaded(LISTENERS, &[]);
    let names: Vec<String> = loaded
        .config
        .listener
        .iter()
        .map(cachedaddy_core::settings::Listener::name)
        .collect();
    assert_eq!(names, ["http", "https", "127.0.0.1:8080"]);
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
    // check-config prints each cache's listeners: those it names, or every one when left out.
    let printed = render(&loaded.config).unwrap();
    for expected in [
        "name = \"http\"\naddress = \"0.0.0.0:80\"",
        "name = \"apt\"\ntype = \"dummy\"\nhosts = [\"apt.example.org\"]\npath_prefix = \"/\"\n\
         listeners = [\"http\", \"https\", \"127.0.0.1:8080\"]",
        "name = \"npm\"\ntype = \"dummy\"\nhosts = [\"npm.example.org\"]\npath_prefix = \"/\"\n\
         listeners = [\"https\"]",
    ] {
        assert!(printed.contains(expected), "{expected}\n---\n{printed}");
    }
    // An unnamed listener is named by its address.
    let text = LISTENERS.replace(PRIVATE, "listeners = [\"127.0.0.1:8080\"]\nauth");
    let loaded = super::loaded(&text, &[]);
    assert_eq!(
        loaded.config.cache[2].common.listeners.as_deref(),
        Some(&["127.0.0.1:8080".to_owned()][..])
    );
}

#[test]
fn listener_names_are_unique_and_valid() {
    let found = problems(
        &LISTENERS.replace("name = \"https\"\naddress", "name = \"http\"\naddress"),
        &[],
    );
    // Then `https`, named by the caches, is gone too.
    assert_eq!(
        found[0],
        "listener.http.name: another listener is named \"http\""
    );
    let found = problems(
        &LISTENERS.replace("name = \"http\"\naddress", "name = \"Plain HTTP\"\naddress"),
        &[],
    );
    assert!(found[0].starts_with("listener[0].name: "), "{found:?}");
}

#[test]
fn a_caches_listeners_must_exist_and_reach_one() {
    let found = problems(
        &LISTENERS.replace(PRIVATE, "listeners = [\"https\", \"htps\"]\nauth"),
        &[],
    );
    assert_eq!(
        found,
        [
            "cache.private.listeners[1]: no [[listener]] is named \"htps\"; there are http, \
             https, 127.0.0.1:8080"
        ]
    );
    let found = problems(&LISTENERS.replace(PRIVATE, "listeners = []\nauth"), &[]);
    assert_eq!(
        found,
        [
            "cache.private.listeners: names no listener, so no client could reach the cache; \
             name at least one, or leave the key out for every listener"
        ]
    );
    let found = problems(
        &format!(
            "[[cache]]\nname = \"npm\"\ntype = \"dummy\"\nhosts = [\"npm.example.org\"]\n\
             listeners = [\"https\"]\n{MINIMAL}"
        ),
        &[],
    );
    assert_eq!(
        found,
        ["cache.npm.listeners[0]: no [[listener]] is named \"https\"; there are none"]
    );
}

#[test]
fn credentials_over_plain_http_are_a_warning() {
    // `auth` on every listener, the two plain ones among them.
    let text = LISTENERS.replace(PRIVATE, "auth");
    let found = warnings(&text);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(
        found[0].starts_with(
            "cache.private.listeners: it takes client credentials, by `auth`, and listener \
             \"http\" serves it over plain HTTP"
        ),
        "{found:?}"
    );
    assert!(
        found[1].contains("listener \"127.0.0.1:8080\""),
        "{found:?}"
    );
    // Behind a TLS-terminating proxy (`trusted_proxies`), a plain listener is not warned about.
    let proxied = text.replace(
        "address = \"0.0.0.0:80\"",
        "address = \"0.0.0.0:80\"\ntrusted_proxies = [\"192.0.2.1\"]",
    );
    let found = warnings(&proxied);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("listener \"127.0.0.1:8080\""),
        "{found:?}"
    );
    // The Actions cache's job tokens are credentials too.
    let actions = LISTENERS.replace(
        "[[cache]]\nname = \"npm\"",
        "[[cache]]\nname = \"actions\"\ntype = \"dummy\"\nhosts = [\"actions.example.org\"]\n\
         listeners = [\"http\", \"https\"]\n\n[cache.job_token]\ntype = \"dummy\"\nttl = \"1m\"\n\n\
         [[cache]]\nname = \"npm\"",
    );
    let found = warnings(&actions);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with(
            "cache.actions.listeners: it takes the Actions cache's job tokens, and listener \
             \"http\" serves it over plain HTTP"
        ),
        "{found:?}"
    );
}

#[test]
fn routes_answer_only_on_the_listeners_a_cache_names() {
    let loaded = loaded(LISTENERS, &[]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let instances = runtime.block_on(loaded.plugins.build()).unwrap();
    let table = crate::serve::routes(
        &loaded.config,
        &instances.caches,
        &instances.validators,
        &instances.auth,
    )
    .unwrap();
    let [http, https, local] = [0, 1, 2].map(|i| loaded.config.listener[i].address);
    // Left out: every listener, as before.
    for listener in [http, https, local] {
        assert!(table.route(listener, "apt.example.org", "/").is_some());
    }
    assert!(table.route(http, "npm.example.org", "/").is_none());
    assert!(table.route(local, "npm.example.org", "/").is_none());
    assert!(table.route(https, "npm.example.org", "/").is_some());
    // The TLS listeners, where a plain listener's `redirect_to_https` sends a client.
    assert_eq!(table.secure(), [https]);
}
