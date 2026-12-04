//! `[[cache]] type = "actions"`: the plugin's keys.

use std::time::Duration;

use cachedaddy_api::{ByteSize, Error, HumanDuration, Result, Secret};
use serde::{Deserialize, Serialize};

/// GitHub's results service, where the calls the cache does not implement (artifacts) go.
pub const GITHUB_RESULTS: &str = "https://results-receiver.actions.githubusercontent.com";

/// The plugin's settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionsConfig {
    /// The key the cache signs its upload and download URLs with: at least 32 bytes, the same on
    /// every replica. A secret.
    pub signing_key: Secret,
    /// How long an upload URL works: an upload of a large cache over a slow link must finish in
    /// it.
    #[serde(default = "default_upload_ttl")]
    pub upload_url_ttl: HumanDuration,
    /// How long a download URL works (a client asks for a new one when one stops working).
    #[serde(default = "default_download_ttl")]
    pub download_url_ttl: HumanDuration,
    /// The largest single cache entry.
    #[serde(default = "default_max_entry")]
    pub max_entry_size: ByteSize,
    /// The most one repository's entries may hold; its least recently used go past it.
    #[serde(default = "default_per_repository")]
    pub max_size_per_repository: ByteSize,
    /// Entries unused for longer go, unless the cache's own `max_idle` is set.
    #[serde(default = "default_idle")]
    pub idle: HumanDuration,
    /// The share, in per cent, of the cache's `max_size` and of `max_size_per_repository` that
    /// uploads in progress may hold. Eviction leaves an upload in progress alone, so without a
    /// cap uploads could hold more than the limits; past it a new upload is refused (the client
    /// saves nothing and says why). From 1 to 100.
    #[serde(default = "default_uploads_share")]
    pub uploads_share: u8,
    /// Whether the global budget (`[limits] max_size`) may evict this cache too. Its data cannot
    /// be refetched, so by default only its own limits do.
    #[serde(default)]
    pub in_global_budget: bool,
    /// GitHub's results service, where every other twirp call goes (artifacts), with the job's
    /// runtime token: an `https` URL on GitHub's `actions.githubusercontent.com`, the one host
    /// the token may be sent to.
    #[serde(default = "default_results")]
    pub results_upstream: String,
}

const fn default_upload_ttl() -> HumanDuration {
    HumanDuration(Duration::from_hours(6))
}

const fn default_download_ttl() -> HumanDuration {
    HumanDuration(Duration::from_hours(1))
}

const fn default_max_entry() -> ByteSize {
    ByteSize(10 << 30)
}

const fn default_per_repository() -> ByteSize {
    ByteSize(10 << 30)
}

const fn default_uploads_share() -> u8 {
    50
}

const fn default_idle() -> HumanDuration {
    HumanDuration(Duration::from_hours(7 * 24))
}

fn default_results() -> String {
    GITHUB_RESULTS.to_owned()
}

impl ActionsConfig {
    /// Checks what serde cannot.
    ///
    /// # Errors
    ///
    /// A signing key shorter than 32 bytes; an `uploads_share` outside 1 to 100; a results
    /// upstream that is not `https` on `actions.githubusercontent.com`.
    pub fn check(&self) -> Result<()> {
        if self.signing_key.expose().len() < 32 {
            return Err(Error::Invalid(
                "signing_key: must be at least 32 bytes".to_owned(),
            ));
        }
        if !(1..=100).contains(&self.uploads_share) {
            return Err(Error::Invalid(format!(
                "uploads_share: must be from 1 to 100 (per cent), not {}",
                self.uploads_share
            )));
        }
        let host = self
            .results_upstream
            .strip_prefix("https://")
            .map_or("", |rest| rest.split(['/', ':']).next().unwrap_or(""));
        if !host.ends_with(".actions.githubusercontent.com") {
            return Err(Error::Invalid(format!(
                "results_upstream: must be an https URL on GitHub's actions.githubusercontent.com, \
                 the only host a job's runtime token is sent to, not {:?}",
                self.results_upstream
            )));
        }
        Ok(())
    }
}
