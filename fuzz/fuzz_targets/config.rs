//! The configuration: TOML text and the `CACHEDADDY_*` environment overrides, validated against
//! every compiled-in plugin, as `cachedaddy serve` and `check-config` load it.
//!
//! Input: the TOML text, then a line `--`, then one override per line, `NAME=value`, which the
//! target prefixes with `CACHEDADDY_` (so `CACHE__NPM__UPSTREAM=https://a.example`). A seed is a
//! real configuration file.
//!
//! Invariants: loading never panics; a configuration that loads renders (`check-config`'s
//! output, which only a bug fails to write); and a rendered configuration that loads again
//! renders the same, so `check-config`'s output is a fixed point.

#![no_main]

use std::ffi::OsString;
use std::sync::LazyLock;

use cachedaddy::config;
use cachedaddy::registry::Registry;
use cachedaddy_fuzz::split_at;

static REGISTRY: LazyLock<Registry> = LazyLock::new(Registry::compiled_in);

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let (text, vars) = split_at(data, b"\n--\n");
    let (Ok(text), Ok(vars)) = (std::str::from_utf8(text), std::str::from_utf8(vars)) else {
        return;
    };
    let vars: Vec<(OsString, OsString)> = vars
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (format!("CACHEDADDY_{name}").into(), value.into()))
        .collect();
    let Ok(loaded) = config::parse(text, vars, &REGISTRY) else {
        return;
    };
    let rendered = config::render(&loaded.config)
        .unwrap_or_else(|error| panic!("a loaded configuration does not render: {error}"));
    if let Ok(again) = config::parse(&rendered, Vec::new(), &REGISTRY) {
        let twice = config::render(&again.config).expect("a reloaded configuration renders");
        assert_eq!(
            twice, rendered,
            "check-config's output is not a fixed point"
        );
    }
});
