use std::sync::Arc;
use std::sync::atomic::Ordering;

use cachedaddy_api::{AuthDecision, AuthScheme as _, Credential};

use super::{Config, Static, hash_password, new_token, token_sha256};

const CI_TOKEN: &str = "ci-0123456789abcdef";
const BOT_TOKEN: &str = "bot-fedcba9876543210";

fn config(text: &str) -> Result<Config, String> {
    toml::from_str::<Config>(text).map_err(|error| error.message().to_owned())
}

fn token(token: &str) -> Credential {
    Credential::Token(token.to_owned())
}

fn basic(user: &str, password: &str) -> Credential {
    Credential::Password {
        user: user.to_owned(),
        password: password.to_owned(),
    }
}

async fn who(scheme: &Static, credential: &Credential) -> Option<String> {
    match scheme.authenticate(credential).await {
        AuthDecision::Allow(principal) => {
            assert!(principal.configured);
            Some(principal.name)
        }
        AuthDecision::Deny => None,
        AuthDecision::Unavailable(reason) => panic!("unavailable: {reason}"),
    }
}

/// `ci` by token, `bot` by its token's SHA-256, `alice` by an Argon2 password, `bob` by a bcrypt
/// one and `carol` by both a token and a password.
fn scheme() -> Static {
    let alice = hash_password("alice's password").unwrap();
    let bob = bcrypt::hash("bob's password", 4).unwrap();
    let carol = hash_password("carol's password").unwrap();
    let text = format!(
        r#"
        [[principals]]
        name = "ci"
        token = "{CI_TOKEN}"

        [[principals]]
        name = "bot"
        token_sha256 = "{bot}"

        [[principals]]
        name = "alice"
        password_hash = "{alice}"

        [[principals]]
        name = "bob"
        password_hash = "{bob}"

        [[principals]]
        name = "carol@example.org"
        token = "carol-token-0123456"
        password_hash = "{carol}"
        "#,
        bot = token_sha256(BOT_TOKEN),
    );
    Static::new(&config(&text).unwrap()).unwrap()
}

#[tokio::test]
async fn tokens_are_taken_as_bearer_bare_and_basic() {
    let scheme = scheme();
    for (credential, expected) in [
        (token(CI_TOKEN), Some("ci")),
        (token(BOT_TOKEN), Some("bot")),
        (token("carol-token-0123456"), Some("carol@example.org")),
        // Basic with a user name no principal has: the password is the token...
        (basic("__token__", CI_TOKEN), Some("ci")),
        // ... or, with no password, the user name is.
        (basic(BOT_TOKEN, ""), Some("bot")),
        // With the principal's own name.
        (basic("ci", CI_TOKEN), Some("ci")),
        (
            basic("carol@example.org", "carol-token-0123456"),
            Some("carol@example.org"),
        ),
        // Another principal's name with this token.
        (basic("bot", CI_TOKEN), None),
        (basic("alice", CI_TOKEN), None),
        (token("ci-0123456789abcdeX"), None),
        (token(""), None),
        (basic("__token__", ""), None),
        (basic("", ""), None),
        // A token's hash is not the token.
        (token(&token_sha256(BOT_TOKEN)), None),
    ] {
        assert_eq!(
            who(&scheme, &credential).await.as_deref(),
            expected,
            "{credential:?}"
        );
    }
}

#[tokio::test]
async fn passwords_are_checked_against_their_principal_hash() {
    let scheme = scheme();
    for (credential, expected) in [
        (basic("alice", "alice's password"), Some("alice")),
        (basic("bob", "bob's password"), Some("bob")),
        (
            basic("carol@example.org", "carol's password"),
            Some("carol@example.org"),
        ),
        (basic("alice", "alice's passwor"), None),
        (basic("alice", ""), None),
        (basic("bob", "alice's password"), None),
        (basic("Alice", "alice's password"), None),
        // A password is never a token.
        (token("alice's password"), None),
        (basic("__token__", "alice's password"), None),
    ] {
        assert_eq!(
            who(&scheme, &credential).await.as_deref(),
            expected,
            "{credential:?}"
        );
    }
}

#[tokio::test]
async fn a_verified_password_is_hashed_once() {
    let scheme = Arc::new(scheme());
    let hashed = || scheme.hashed.load(Ordering::Relaxed);
    let tasks: Vec<_> = (0..16)
        .map(|_| {
            let scheme = Arc::clone(&scheme);
            tokio::spawn(async move { who(&scheme, &basic("alice", "alice's password")).await })
        })
        .collect();
    for task in tasks {
        assert_eq!(task.await.unwrap().as_deref(), Some("alice"));
    }
    assert_eq!(hashed(), 1);
    // A wrong password is hashed every time, and does not forget the right one.
    assert_eq!(who(&scheme, &basic("alice", "guess")).await, None);
    assert_eq!(who(&scheme, &basic("alice", "guess")).await, None);
    assert_eq!(hashed(), 3);
    assert!(
        who(&scheme, &basic("alice", "alice's password"))
            .await
            .is_some()
    );
    assert_eq!(hashed(), 3);
    // Tokens never hash.
    assert!(who(&scheme, &token(CI_TOKEN)).await.is_some());
    assert!(
        who(&scheme, &basic("carol@example.org", "carol-token-0123456"))
            .await
            .is_some()
    );
    assert_eq!(hashed(), 3);
}

#[test]
fn principals_are_checked_when_the_configuration_loads() {
    let hash = hash_password("pw").unwrap();
    let cases = [
        ("principals = []", "list at least one principal"),
        (
            "[[principals]]\nname = 'a b'\ntoken = 'x123456789abcdefg'",
            "a name is 1 to 64",
        ),
        (
            "[[principals]]\nname = 'a:b'\ntoken = 'x123456789abcdefg'",
            "a name is 1 to 64",
        ),
        (
            "[[principals]]\nname = 'a'\ntoken = 'x123456789abcdefg'\n[[principals]]\nname = 'a'\ntoken = 'y123456789abcdefg'",
            "principals[1] (\"a\"): another principal has this name",
        ),
        (
            "[[principals]]\nname = 'anonymous'\ntoken = 'x123456789abcdefg'",
            "principals[0] (\"anonymous\"): \"anonymous\" is reserved",
        ),
        (
            "[[principals]]\nname = 'a'\ntoken = 'short'",
            "a token has at least 16 characters",
        ),
        (
            "[[principals]]\nname = 'a'\ntoken = 'has a space in it ok'",
            "and no spaces",
        ),
        (
            "[[principals]]\nname = 'a'\ntoken = 'x123456789abcdefg'\ntoken_sha256 = 'ab'",
            "not both",
        ),
        (
            "[[principals]]\nname = 'a'\ntoken_sha256 = 'abc'",
            "64 hex digits",
        ),
        (
            "[[principals]]\nname = 'a'\ntoken = 'x123456789abcdefg'\n[[principals]]\nname = 'b'\ntoken = 'x123456789abcdefg'",
            "principal \"a\" has the same token",
        ),
        (
            "[[principals]]\nname = 'a'\npassword_hash = 'hunter2'",
            "not a password hash",
        ),
        (
            "[[principals]]\nname = 'a'\npassword_hash = '$argon2id$v=19$m=131072,t=2,p=1$c2FsdHNhbHQ$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA'",
            "at most 65536 KiB",
        ),
        (
            "[[principals]]\nname = 'a'\npassword_hash = '$2y$15$abcdefghijklmnopqrstuuABCDEFGHIJKLMNOPQRSTUVWXYZ01234'",
            "outside 4 to 14",
        ),
        (
            "[[principals]]\nname = 'a'\npassword_hash = '$2y$05$short'",
            "not a bcrypt hash",
        ),
        ("[[principals]]\nname = 'a'", "give it a `token`"),
        (
            "[[principals]]\nname = 'a'\npassword = 'pw'",
            "unknown field `password`",
        ),
    ];
    for (text, expected) in cases {
        let error = config(text).unwrap_err();
        assert!(error.contains(expected), "{text}: {error}");
    }
    let good = format!(
        "[[principals]]\nname = 'a'\ntoken = 'x123456789abcdefg'\n[[principals]]\nname = 'b'\npassword_hash = '{hash}'"
    );
    let parsed = config(&good).unwrap();
    // Printed back, secrets and hashes are redacted.
    let printed = toml::to_string(&parsed).unwrap();
    assert!(!printed.contains("x123456789abcdefg"), "{printed}");
    assert!(!printed.contains("argon2"), "{printed}");
    assert!(printed.contains("<redacted>"), "{printed}");
}

#[test]
fn helpers_make_what_the_configuration_takes() {
    let (token, digest) = new_token().unwrap();
    assert_eq!(token.len(), 64);
    assert_eq!(digest, token_sha256(&token));
    assert_ne!(new_token().unwrap().0, token);
    // printf %s abc | sha256sum
    assert_eq!(
        token_sha256("abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let hash = hash_password("pw").unwrap();
    assert!(
        hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
        "{hash}"
    );
    assert_ne!(hash_password("pw").unwrap(), hash);
}
