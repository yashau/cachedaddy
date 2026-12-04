//! Client authentication: job-token validators, `[[auth]]` schemes and the caches and admin
//! listener that name them, anonymous prefixes, and static principals' secrets.

use std::time::Duration;

use cachedaddy_api::HumanDuration;

use super::{FULL, MINIMAL, loaded, problems};
use crate::config::{Loaded, render};
#[cfg(feature = "auth-static")]
use {super::vars, crate::config::parse, crate::dummy};

#[test]
fn a_cache_names_its_job_token_validator() {
    let text = FULL.replace(
        "[[cache]]\nname = \"npm\"",
        "[[cache]]\nname = \"actions\"\ntype = \"dummy\"\nhosts = [\"actions.cache.example.org\"]\n\n[cache.job_token]\ntype = \"dummy\"\nttl = \"1m\"\n\n[[cache]]\nname = \"npm\"",
    );
    let loaded = loaded(&text, &[]);
    let actions = &loaded.config.cache[0];
    assert_eq!(actions.common.name.as_str(), "actions");
    assert_eq!(actions.job_token.as_ref().unwrap().type_name, "dummy");
    assert!(loaded.config.cache[1].job_token.is_none());
    let names: Vec<&str> = loaded
        .plugins
        .validators
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(names, ["actions"]);
    // It prints back with the configuration.
    assert!(
        render(&loaded.config)
            .unwrap()
            .contains("[cache.job_token]")
    );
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
    let (route, _) = table
        .route(
            loaded.config.listener[0].address,
            "actions.cache.example.org",
            "/twirp",
        )
        .unwrap();
    assert!(route.validator.is_some(), "the route verifies with it");
    let (route, _) = table
        .route(
            loaded.config.listener[0].address,
            "npm.cache.example.org",
            "/",
        )
        .unwrap();
    assert!(route.validator.is_none());
    assert_eq!(instances.validators.len(), 1);

    let wrong = FULL.replace(
        "[[cache]]\nname = \"npm\"",
        "[[cache]]\nname = \"actions\"\ntype = \"dummy\"\nhosts = [\"actions.cache.example.org\"]\njob_token = { type = \"nope\", audience = \"x\" }\n\n[[cache]]\nname = \"npm\"",
    );
    let found = problems(&wrong, &[]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("cache.actions.job_token.type: "),
        "{found:?}"
    );
    let bad_key = FULL.replace(
        "[[cache]]\nname = \"npm\"",
        "[[cache]]\nname = \"actions\"\ntype = \"dummy\"\nhosts = [\"actions.cache.example.org\"]\njob_token = { type = \"dummy\", audience = \"x\" }\n\n[[cache]]\nname = \"npm\"",
    );
    let found = problems(&bad_key, &[]);
    assert!(
        found[0].starts_with("cache.actions.job_token.audience"),
        "{found:?}"
    );
}

/// Two caches naming `[[auth]]` schemes.
const AUTH: &str = r#"
[[listener]]
address = "127.0.0.1:8080"
auth_failures = { max = 5, per = "10m" }

[[auth]]
name = "local"
type = "dummy"
token = "a-secret"

[[auth]]
type = "dummy"

[[cache]]
name = "npm"
type = "dummy"
hosts = ["npm.example.org"]
auth = ["local", "dummy"]

[[cache]]
name = "open"
type = "dummy"
hosts = ["open.example.org"]

[blob]
type = "dummy"

[metadata]
type = "dummy"
"#;

#[test]
fn caches_name_their_auth_schemes() {
    let loaded = loaded(AUTH, &[]);
    let config = &loaded.config;
    let names: Vec<&str> = config.auth.iter().map(|a| a.name.as_str()).collect();
    // An unnamed scheme is named by its type.
    assert_eq!(names, ["local", "dummy"]);
    let npm: Vec<&str> = config.cache[0]
        .common
        .auth
        .iter()
        .map(cachedaddy_api::InstanceName::as_str)
        .collect();
    assert_eq!(npm, ["local", "dummy"]);
    assert_eq!(config.cache[1].common.auth, []);
    assert_eq!(config.listener[0].auth_failures.max, 5);
    assert_eq!(
        config.listener[0].auth_failures.per,
        HumanDuration(Duration::from_mins(10))
    );
    let printed = render(config).unwrap();
    assert!(printed.contains("[[auth]]"), "{printed}");
    assert!(
        printed.contains("auth = [\"local\", \"dummy\"]"),
        "{printed}"
    );
    assert!(!printed.contains("a-secret"), "{printed}");
    // Defaults: ten refusals a minute.
    let text = format!("[[listener]]\naddress = \"127.0.0.1:8080\"\n{MINIMAL}");
    let default = loaded_with(&text).config.listener[0].auth_failures;
    assert_eq!(default.max, 10);
    assert_eq!(default.per, HumanDuration(Duration::from_mins(1)));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let instances = runtime.block_on(loaded.plugins.build()).unwrap();
    assert_eq!(instances.auth.len(), 2);
    let table = crate::serve::routes(
        config,
        &instances.caches,
        &instances.validators,
        &instances.auth,
    )
    .unwrap();
    let (npm, _) = table
        .route(config.listener[0].address, "npm.example.org", "/")
        .unwrap();
    assert_eq!(npm.auth.len(), 2, "the route checks with both");
    let (open, _) = table
        .route(config.listener[0].address, "open.example.org", "/")
        .unwrap();
    assert_eq!(open.auth.len(), 0);
    assert_eq!(npm.anonymous_from, []);
}

#[test]
fn anonymous_prefixes_go_with_auth() {
    let text = AUTH.replace(
        "auth = [\"local\", \"dummy\"]",
        "auth = [\"local\", \"dummy\"]\nanonymous_from = [\"10.0.0.0/8\", \"2001:db8::/32\"]",
    );
    let loaded = loaded(&text, &[]);
    let printed = render(&loaded.config).unwrap();
    assert!(
        printed.contains("anonymous_from = [\"10.0.0.0/8\", \"2001:db8::/32\"]"),
        "{printed}"
    );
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
    let (npm, _) = table
        .route(loaded.config.listener[0].address, "npm.example.org", "/")
        .unwrap();
    let inside: std::net::IpAddr = "10.1.2.3".parse().unwrap();
    assert!(npm.anonymous_from.iter().any(|p| p.contains(inside)));
    assert_eq!(npm.anonymous_from.len(), 2);
    // A cache without auth admits everyone already: the setting would mean nothing.
    let found = problems(
        &AUTH.replace(
            "hosts = [\"open.example.org\"]",
            "hosts = [\"open.example.org\"]\nanonymous_from = [\"10.0.0.0/8\"]",
        ),
        &[],
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("cache.open.anonymous_from: a cache without `auth`"),
        "{found:?}"
    );
    let found = problems(
        &AUTH.replace(
            "hosts = [\"open.example.org\"]",
            "hosts = [\"open.example.org\"]\nanonymous_from = [\"not-a-prefix\"]",
        ),
        &[],
    );
    assert!(
        found[0].starts_with("cache.open.anonymous_from"),
        "{found:?}"
    );
}

fn loaded_with(text: &str) -> Loaded {
    loaded(text, &[])
}

#[test]
fn auth_problems_are_named_by_their_key() {
    let found = problems(
        &AUTH
            .replace(
                "auth = [\"local\", \"dummy\"]",
                "auth = [\"local\", \"nobody\"]",
            )
            .replace("max = 5, per = \"10m\"", "max = 0, per = \"0s\""),
        &[],
    );
    assert_eq!(
        found,
        [
            "listener[0].auth_failures.max: must be at least 1",
            "listener[0].auth_failures.per: must be longer than 0ms",
            "cache.npm.auth[1]: no `[[auth]]` is named \"nobody\"; there are local, dummy",
        ]
    );
    let found = problems(&AUTH.replace("name = \"local\"", "name = \"dummy\""), &[]);
    assert_eq!(
        found,
        [
            "auth.dummy.name: another auth scheme is named \"dummy\"",
            "cache.npm.auth[0]: no `[[auth]]` is named \"local\"; there are dummy, dummy",
        ]
    );
    // A scheme whose settings are wrong is reported once, not again for each cache naming it.
    let found = problems(&AUTH.replace("token = \"a-secret\"", "secret = 1"), &[]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("auth.local.secret: unknown field `secret`"),
        "{found:?}"
    );
    let found = problems(
        &AUTH.replace("type = \"dummy\"\ntoken", "type = \"ldap\"\ntoken"),
        &[],
    );
    assert!(found[0].starts_with("auth.local.type: "), "{found:?}");
}

#[test]
fn the_admin_listener_names_auth_schemes() {
    let text = format!("{AUTH}\n[admin]\nauth = [\"local\"]\nauth_failures = {{ max = 3 }}\n");
    let loaded = loaded_with(&text);
    let admin = &loaded.config.admin;
    assert_eq!(admin.auth.len(), 1);
    assert_eq!(admin.auth[0].as_str(), "local");
    assert_eq!(admin.auth_failures.max, 3);
    assert!(
        render(&loaded.config)
            .unwrap()
            .contains("auth = [\"local\"]")
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let instances = runtime.block_on(loaded.plugins.build()).unwrap();
    let spec = crate::serve::spec_of(&loaded.config, &instances).unwrap();
    assert_eq!(
        spec.admin_auth.len(),
        1,
        "the admin listener checks with it"
    );
    // Unset, as before: no schemes, `allow` alone.
    let instances = runtime.block_on(loaded_with(AUTH).plugins.build()).unwrap();
    let spec = crate::serve::spec_of(&loaded_with(AUTH).config, &instances).unwrap();
    assert!(spec.admin_auth.is_empty());

    let found = problems(
        &format!("{AUTH}\n[admin]\nauth = [\"nobody\"]\nauth_failures = {{ max = 0 }}\n"),
        &[],
    );
    assert_eq!(
        found,
        [
            "admin.auth_failures.max: must be at least 1",
            "admin.auth[0]: no `[[auth]]` is named \"nobody\"; there are local, dummy",
        ]
    );
}

/// The static scheme's secrets come from files and the environment like every secret.
#[cfg(feature = "auth-static")]
#[test]
#[cfg_attr(
    miri,
    ignore = "makes a temporary directory and a file, which Miri's isolation refuses"
)]
fn static_principals_take_secrets_from_files_and_the_environment() {
    use std::os::unix::fs::PermissionsExt as _;

    let scratch = tempfile::tempdir().unwrap();
    let token = scratch.path().join("ci-token");
    std::fs::write(&token, "file-token-0123456789\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let text = format!(
        "[[auth]]\nname = 'local'\ntype = 'static'\n\n[[auth.principals]]\nname = 'ci'\ntoken_file = '{}'\n\n[[auth.principals]]\nname = 'bot'\ntoken = 'placeholder-0123456789'\n{MINIMAL}",
        token.display()
    );
    let mut registry = dummy::registry();
    registry.auth.add(cachedaddy_auth_static::Factory);
    let parsed = parse(
        &text,
        vars(&[(
            "CACHEDADDY_AUTH__LOCAL__PRINCIPALS__BOT__TOKEN",
            "env-token-0123456789",
        )]),
        &registry,
    )
    .unwrap();
    let printed = render(&parsed.config).unwrap();
    assert!(
        printed.contains(&format!(
            "token = \"<redacted, read from {}>\"",
            token.display()
        )),
        "{printed}"
    );
    assert!(!printed.contains("token-0123456789"), "{printed}");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let instances = runtime.block_on(parsed.plugins.build()).unwrap();
    let scheme = &instances.auth[0].1;
    let who = |token: &str| {
        let credential = cachedaddy_api::Credential::Token(token.to_owned());
        match runtime.block_on(scheme.authenticate(&credential)) {
            cachedaddy_api::AuthDecision::Allow(principal) => Some(principal.name),
            cachedaddy_api::AuthDecision::Deny | cachedaddy_api::AuthDecision::Unavailable(_) => {
                None
            }
        }
    };
    assert_eq!(who("file-token-0123456789").as_deref(), Some("ci"));
    assert_eq!(who("env-token-0123456789").as_deref(), Some("bot"));
    assert_eq!(who("placeholder-0123456789"), None);
    // A weak token is refused when the configuration loads, keyed by the scheme.
    let weak = text.replace("placeholder-0123456789", "short");
    let found = match parse(&weak, vars(&[]), &registry) {
        Ok(_) => panic!("accepted"),
        Err(problems) => problems.iter().map(ToString::to_string).collect::<Vec<_>>(),
    };
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("auth.local: principals[1] (\"bot\"): a token has at least 16"),
        "{found:?}"
    );
}
