//! The factory every plugin crate exports, one per plugin.

use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{BoxFuture, Result};

/// Builds one kind of plugin from its configuration table. The binary registers each factory
/// under [`Factory::TYPE`]; a configuration section with `type = "<TYPE>"` is handed to it.
///
/// Building happens in two steps, so a whole configuration is validated before anything starts:
/// the binary deserialises [`Factory::Config`] from the section's own keys when it loads the
/// configuration (`check-config` stops there), and calls [`Factory::build`] only when serving.
///
/// ```ignore
/// pub struct Factory;
///
/// impl cachedaddy_api::Factory for Factory {
///     type Plugin = dyn cachedaddy_api::Protocol;
///     type Config = NpmConfig;
///     const TYPE: &'static str = "npm";
///
///     fn build(&self, config: NpmConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
///         Box::pin(async move { Ok(Arc::new(Npm::new(config)) as Arc<Self::Plugin>) })
///     }
/// }
/// ```
pub trait Factory: Send + Sync + 'static {
    /// The trait object it builds: `dyn Protocol`, `dyn BlobStore`, and so on.
    type Plugin: ?Sized + Send + Sync + 'static;

    /// Its configuration: the section's keys other than the core's. It should deny unknown
    /// fields, so a typo is an error, and hold secrets as [`crate::Secret`], since `check-config`
    /// prints the configuration by serialising it.
    type Config: DeserializeOwned + Serialize + Send + 'static;

    /// The configuration `type` that selects it: `"npm"`, `"fs"`, `"redb"`.
    const TYPE: &'static str;

    /// A protocol's: the HTTP versions its caches offer TLS clients by ALPN when the cache sets
    /// no `http_version`, over the listener's `tls.http_version`; `None` (the default) leaves
    /// the listener's. For clients that the other choice serves worse, such as one that caps
    /// its connections per host and so gains from HTTP/2's multiplexing. Other kinds of plugin
    /// leave it.
    const HTTP_VERSION: Option<crate::HttpVersion> = None;

    /// Builds one instance; opening files or connections happens here, not in deserialisation.
    ///
    /// # Errors
    ///
    /// Whatever stops the instance from starting: a directory that cannot be created, a backend
    /// that does not answer.
    fn build(&self, config: Self::Config) -> BoxFuture<'static, Result<Arc<Self::Plugin>>>;
}
