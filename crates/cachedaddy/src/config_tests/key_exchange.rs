//! `tls.key_exchange` on listeners and `[outbound] key_exchange`.

use cachedaddy_tls::KeyExchange;

use super::{MINIMAL, loaded, problems};
use crate::config::restart_only_changes;

#[test]
fn key_exchange_is_read_with_its_defaults() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [[listener]]
        address = "[::]:443"
        tls = { cert = "/etc/cert.pem", key = "/etc/key.pem" }

        [[listener]]
        address = "[::]:8443"
        tls = { cert = "/etc/cert.pem", key = "/etc/key.pem", key_exchange = "pq-first" }
        "#
    );
    let config = loaded(&text, &[]).config;
    let kx = |i: usize| config.listener[i].tls.as_ref().unwrap().key_exchange;
    assert_eq!(kx(0), KeyExchange::PqOnly, "listeners default to pq-only");
    assert_eq!(kx(1), KeyExchange::PqFirst);
    assert_eq!(
        config.outbound.key_exchange,
        KeyExchange::PqFirst,
        "outbound defaults to pq-first"
    );
    let text = format!("{MINIMAL}\n[outbound]\nkey_exchange = \"pq-only\"\n");
    assert_eq!(
        loaded(&text, &[]).config.outbound.key_exchange,
        KeyExchange::PqOnly
    );
    let env = [("CACHEDADDY_OUTBOUND__KEY_EXCHANGE", "pq-only")];
    assert_eq!(
        loaded(MINIMAL, &env).config.outbound.key_exchange,
        KeyExchange::PqOnly,
        "from the environment"
    );
}

#[test]
fn a_key_exchange_must_be_one_of_the_modes() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [outbound]
        key_exchange = "classical"

        [[listener]]
        address = "[::]:443"
        tls = { cert = "/etc/cert.pem", key = "/etc/key.pem", key_exchange = "pq" }
        "#
    );
    let found = problems(&text, &[]);
    assert_eq!(found.len(), 2, "{found:#?}");
    assert!(
        found.iter().any(|p| p.starts_with("outbound.key_exchange")
            && p.contains("`pq-only`")
            && p.contains("`pq-first`")),
        "{found:#?}"
    );
    assert!(
        found
            .iter()
            .any(|p| p.contains("tls.key_exchange") && p.contains("unknown variant `pq`")),
        "{found:#?}"
    );
}

#[test]
fn outbound_is_restart_only() {
    let running = loaded(MINIMAL, &[]).config;
    let text = format!("{MINIMAL}\n[outbound]\nkey_exchange = \"pq-only\"\n");
    let reloaded = loaded(&text, &[]).config;
    assert_eq!(restart_only_changes(&running, &reloaded), ["outbound"]);
}
