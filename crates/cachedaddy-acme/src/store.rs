//! ACME's state in the metadata store, so it is in the data directory on a single node (redb)
//! and shared by every replica on PostgreSQL:
//!
//! | Key | Document (JSON) |
//! |---|---|
//! | `acme/account/<SHA-256 of the directory URL>` | the account's credentials: its URL and private key |
//! | `acme/certificate/<name>` | a [`Stored`] certificate: what was ordered, the chain and its key |
//! | `acme/failures/<name>` | [`Failures`]: the failed orders in a row, the last one's time and error |
//!
//! Private keys are stored as the metadata store stores everything: protect its file (redb) or
//! database (PostgreSQL) as a secret.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use cachedaddy_api::{MetadataStore, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::cert::Stored;

/// The failed orders of one certificate since its last success.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failures {
    /// How many in a row.
    pub count: u32,
    /// When the last one ended, in seconds since the Unix epoch.
    pub at: u64,
    /// Why it failed.
    pub error: String,
}

impl Failures {
    /// When the last one ended.
    #[must_use]
    pub fn time(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.at)
    }
}

/// ACME's documents in a metadata store.
#[derive(Debug, Clone)]
pub struct State {
    metadata: Arc<dyn MetadataStore>,
}

fn account_key(directory: &str) -> String {
    format!(
        "acme/account/{}",
        hex(&Sha256::digest(directory.as_bytes()))
    )
}

/// Bytes as lowercase hexadecimal.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, b| {
        let _ = write!(text, "{b:02x}");
        text
    })
}

impl State {
    /// ACME's state in `metadata`.
    #[must_use]
    pub fn new(metadata: Arc<dyn MetadataStore>) -> Self {
        Self { metadata }
    }

    async fn get<T: DeserializeOwned>(&self, key: String) -> Result<Option<T>> {
        match self.metadata.state(key.clone()).await? {
            None => Ok(None),
            Some(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|error| {
                cachedaddy_api::Error::Invalid(format!("the stored {key} does not parse: {error}"))
            }),
        }
    }

    async fn put<T: Serialize>(&self, key: String, value: &T) -> Result<()> {
        let bytes = serde_json::to_vec(value)
            .map_err(|error| cachedaddy_api::Error::Other(Box::new(error)))?;
        self.metadata.put_state(key, Bytes::from(bytes)).await
    }

    /// The account credentials stored for `directory`, as instant-acme serialises them.
    ///
    /// # Errors
    ///
    /// The metadata store's error, or a document that does not parse.
    pub async fn account(&self, directory: &str) -> Result<Option<serde_json::Value>> {
        self.get(account_key(directory)).await
    }

    /// Stores the account credentials for `directory`.
    ///
    /// # Errors
    ///
    /// The metadata store's error.
    pub async fn put_account(
        &self,
        directory: &str,
        credentials: &serde_json::Value,
    ) -> Result<()> {
        self.put(account_key(directory), credentials).await
    }

    /// The certificate stored under `name`.
    ///
    /// # Errors
    ///
    /// The metadata store's error, or a document that does not parse.
    pub async fn certificate(&self, name: &str) -> Result<Option<Stored>> {
        self.get(format!("acme/certificate/{name}")).await
    }

    /// Stores a certificate under `name`.
    ///
    /// # Errors
    ///
    /// The metadata store's error.
    pub async fn put_certificate(&self, name: &str, stored: &Stored) -> Result<()> {
        self.put(format!("acme/certificate/{name}"), stored).await
    }

    /// The failed orders of `name` since its last success.
    ///
    /// # Errors
    ///
    /// The metadata store's error, or a document that does not parse.
    pub async fn failures(&self, name: &str) -> Result<Failures> {
        Ok(self
            .get(format!("acme/failures/{name}"))
            .await?
            .unwrap_or_default())
    }

    /// Records the failed orders of `name`.
    ///
    /// # Errors
    ///
    /// The metadata store's error.
    pub async fn put_failures(&self, name: &str, failures: &Failures) -> Result<()> {
        self.put(format!("acme/failures/{name}"), failures).await
    }
}

#[cfg(test)]
mod tests {
    use super::account_key;

    #[test]
    fn accounts_are_keyed_by_their_directory() {
        let staging = account_key(crate::config::LETS_ENCRYPT_STAGING);
        assert!(staging.starts_with("acme/account/"));
        assert_eq!(staging.len(), "acme/account/".len() + 64);
        assert_ne!(staging, account_key(crate::config::LETS_ENCRYPT));
    }
}
