//! cachedaddy: an all-in-one, modular download cache.
//!
//! The binary's library: configuration loading, the plugin registry, logging, and turning a
//! configuration into what `cachedaddy-core` serves. The `cachedaddy` executable is a thin
//! command line over it.

pub mod config;
pub mod handover;
pub mod logging;
pub mod notify;
mod overrides;
pub mod registry;
mod secrets;
pub mod serve;

#[cfg(test)]
mod config_tests;
#[cfg(test)]
mod dummy;

/// The binary's name and version.
#[must_use]
pub fn banner() -> String {
    format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::banner;

    #[test]
    fn banner_is_name_then_version() {
        assert_eq!(banner(), concat!("cachedaddy ", env!("CARGO_PKG_VERSION")));
    }
}
