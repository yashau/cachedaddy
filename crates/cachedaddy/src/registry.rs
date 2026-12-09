//! The plugin registry: every compiled-in factory, by configuration `type`.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use cachedaddy_api::{
    AuthScheme, BlobStore, BoxFuture, Coordinator, Dns01Provider, Exporter, Factory, HttpVersion,
    JobTokenValidator, MetadataStore, Protocol, Result, Secret,
};
use toml::{Table, Value};

use crate::secrets::Files;

/// Every factory compiled into this binary, one slot per plugin kind the configuration
/// instantiates.
#[derive(Debug)]
pub struct Registry {
    /// Protocols, one per `[[cache]]`.
    pub protocol: Slot<dyn Protocol>,
    /// Blob stores, for `[blob]`.
    pub blob: Slot<dyn BlobStore>,
    /// Metadata stores, for `[metadata]`.
    pub metadata: Slot<dyn MetadataStore>,
    /// Coordinators, for `[coordination]`.
    pub coordinator: Slot<dyn Coordinator>,
    /// Exporters, one per `[[exporter]]`.
    pub exporter: Slot<dyn Exporter>,
    /// DNS-01 providers, one per `[[dns]]`.
    pub dns: Slot<dyn Dns01Provider>,
    /// Job-token validators, one per cache that names one (`[cache.job_token]`).
    pub validator: Slot<dyn JobTokenValidator>,
    /// Client auth schemes, one per `[[auth]]`.
    pub auth: Slot<dyn AuthScheme>,
}

impl Registry {
    /// A registry with no plugins.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            protocol: Slot::new("cache"),
            blob: Slot::new("blob store"),
            metadata: Slot::new("metadata store"),
            coordinator: Slot::new("coordinator"),
            exporter: Slot::new("exporter"),
            dns: Slot::new("DNS provider"),
            validator: Slot::new("job-token validator"),
            auth: Slot::new("auth scheme"),
        }
    }

    /// Every plugin this build has. Each plugin crate adds one line here, behind the Cargo feature
    /// of the same name, which the default build enables:
    ///
    /// ```ignore
    /// #[cfg(feature = "proto-npm")]
    /// registry.protocol.add(cachedaddy_proto_npm::Factory);
    /// ```
    ///
    #[must_use]
    pub fn compiled_in() -> Self {
        let mut registry = Self::empty();
        // Built into the core: every build has it, and it is the default.
        registry.coordinator.add(cachedaddy_core::InProcessFactory);
        #[cfg(feature = "auth-github")]
        registry.validator.add(cachedaddy_auth_github::Factory);
        #[cfg(feature = "auth-jwt")]
        registry.auth.add(cachedaddy_auth_jwt::Factory);
        #[cfg(feature = "auth-static")]
        registry.auth.add(cachedaddy_auth_static::Factory);
        #[cfg(feature = "blob-fs")]
        registry.blob.add(cachedaddy_blob_fs::Factory);
        #[cfg(feature = "blob-s3")]
        registry.blob.add(cachedaddy_blob_s3::Factory);
        #[cfg(feature = "export-loki")]
        registry.exporter.add(cachedaddy_export_loki::Factory);
        #[cfg(feature = "export-otlp")]
        registry.exporter.add(cachedaddy_export_otlp::Factory);
        #[cfg(feature = "export-sentry")]
        registry.exporter.add(cachedaddy_export_sentry::Factory);
        #[cfg(feature = "meta-pg")]
        registry.metadata.add(cachedaddy_meta_pg::Factory);
        #[cfg(feature = "meta-redb")]
        registry.metadata.add(cachedaddy_meta_redb::Factory);
        #[cfg(feature = "coord-pg")]
        registry.coordinator.add(cachedaddy_coord_pg::Factory);
        #[cfg(feature = "dns-acmedns")]
        registry.dns.add(cachedaddy_dns_acmedns::Factory);
        #[cfg(feature = "dns-cloudflare")]
        registry.dns.add(cachedaddy_dns_cloudflare::Factory);
        #[cfg(feature = "dns-rfc2136")]
        registry.dns.add(cachedaddy_dns_rfc2136::Factory);
        #[cfg(feature = "dns-route53")]
        registry.dns.add(cachedaddy_dns_route53::Factory);
        #[cfg(feature = "proto-actions")]
        registry.protocol.add(cachedaddy_proto_actions::Factory);
        #[cfg(feature = "proto-apk")]
        registry.protocol.add(cachedaddy_proto_apk::Factory);
        #[cfg(feature = "proto-apt")]
        registry.protocol.add(cachedaddy_proto_apt::Factory);
        #[cfg(feature = "proto-arch")]
        registry.protocol.add(cachedaddy_proto_arch::Factory);
        #[cfg(feature = "proto-chef")]
        registry.protocol.add(cachedaddy_proto_chef::Factory);
        #[cfg(feature = "proto-composer")]
        registry.protocol.add(cachedaddy_proto_composer::Factory);
        #[cfg(feature = "proto-conan")]
        registry.protocol.add(cachedaddy_proto_conan::Factory);
        #[cfg(feature = "proto-conda")]
        registry.protocol.add(cachedaddy_proto_conda::Factory);
        #[cfg(feature = "proto-cpan")]
        registry.protocol.add(cachedaddy_proto_cpan::Factory);
        #[cfg(feature = "proto-crates")]
        registry.protocol.add(cachedaddy_proto_crates::Factory);
        #[cfg(feature = "proto-cran")]
        registry.protocol.add(cachedaddy_proto_cran::Factory);
        #[cfg(feature = "proto-freebsd")]
        registry.protocol.add(cachedaddy_proto_freebsd::Factory);
        #[cfg(feature = "proto-galaxy")]
        registry.protocol.add(cachedaddy_proto_galaxy::Factory);
        #[cfg(feature = "proto-git")]
        registry.protocol.add(cachedaddy_proto_git::Factory);
        #[cfg(feature = "proto-go")]
        registry.protocol.add(cachedaddy_proto_go::Factory);
        #[cfg(feature = "proto-helm")]
        registry.protocol.add(cachedaddy_proto_helm::Factory);
        #[cfg(feature = "proto-hex")]
        registry.protocol.add(cachedaddy_proto_hex::Factory);
        #[cfg(feature = "proto-http")]
        registry.protocol.add(cachedaddy_proto_http::Factory);
        #[cfg(feature = "proto-huggingface")]
        registry.protocol.add(cachedaddy_proto_huggingface::Factory);
        #[cfg(feature = "proto-maven")]
        registry.protocol.add(cachedaddy_proto_maven::Factory);
        #[cfg(feature = "proto-npm")]
        registry.protocol.add(cachedaddy_proto_npm::Factory);
        #[cfg(feature = "proto-nuget")]
        registry.protocol.add(cachedaddy_proto_nuget::Factory);
        #[cfg(feature = "proto-oci")]
        registry.protocol.add(cachedaddy_proto_oci::Factory);
        #[cfg(feature = "proto-pub")]
        registry.protocol.add(cachedaddy_proto_pub::Factory);
        #[cfg(feature = "proto-pypi")]
        registry.protocol.add(cachedaddy_proto_pypi::Factory);
        #[cfg(feature = "proto-rpm")]
        registry.protocol.add(cachedaddy_proto_rpm::Factory);
        #[cfg(feature = "proto-rubygems")]
        registry.protocol.add(cachedaddy_proto_rubygems::Factory);
        #[cfg(feature = "proto-swift")]
        registry.protocol.add(cachedaddy_proto_swift::Factory);
        #[cfg(feature = "proto-terraform")]
        registry.protocol.add(cachedaddy_proto_terraform::Factory);
        #[cfg(feature = "proto-tuf")]
        registry.protocol.add(cachedaddy_proto_tuf::Factory);
        registry
    }
}

/// The factories of one plugin kind, by `type` name.
pub struct Slot<P: ?Sized> {
    kind: &'static str,
    factories: BTreeMap<&'static str, Box<dyn Prepare<P>>>,
}

impl<P: ?Sized + 'static> Slot<P> {
    fn new(kind: &'static str) -> Self {
        Self {
            kind,
            factories: BTreeMap::new(),
        }
    }

    /// Registers a factory under its [`Factory::TYPE`].
    ///
    /// # Panics
    ///
    /// If this kind already has a factory of that type: two plugin crates claim one name, which is
    /// a build mistake.
    pub fn add<F: Factory<Plugin = P>>(&mut self, factory: F) {
        let previous = self
            .factories
            .insert(F::TYPE, Box::new(Erased(Arc::new(factory))));
        assert!(
            previous.is_none(),
            "two {} plugins have the type {:?}",
            self.kind,
            F::TYPE
        );
    }

    /// The registered type names, sorted.
    #[must_use]
    pub fn types(&self) -> Vec<&'static str> {
        self.factories.keys().copied().collect()
    }

    /// Deserialises `settings` for the factory of `type_name`: the resolved settings (secrets
    /// redacted) and a builder that starts the instance later.
    #[cfg(test)]
    pub(crate) fn prepare(
        &self,
        type_name: &str,
        settings: Table,
    ) -> Result<(Table, Builder<P>), PrepareError> {
        self.prepare_reading(type_name, settings, &mut Vec::new())
    }

    /// [`Slot::prepare`], reading each secret given as `<key>_file` and adding its file and what
    /// it held to `read`.
    pub(crate) fn prepare_reading(
        &self,
        type_name: &str,
        settings: Table,
        read: &mut Vec<(String, Secret)>,
    ) -> Result<(Table, Builder<P>), PrepareError> {
        let factory = self.factories.get(type_name).ok_or_else(|| {
            let types = self.types();
            PrepareError::UnknownType(format!(
                "unknown {} type {type_name:?}; this build has: {}",
                self.kind,
                if types.is_empty() {
                    "none".to_owned()
                } else {
                    types.join(", ")
                }
            ))
        })?;
        factory.prepare(settings, read)
    }
}

impl<P: ?Sized> fmt::Debug for Slot<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Slot")
            .field("kind", &self.kind)
            .field("types", &self.factories.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Why a plugin section was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrepareError {
    /// No factory of that type is compiled in; the message lists those that are.
    UnknownType(String),
    /// The settings did not deserialise: the key path within them, and the message.
    Settings { path: String, message: String },
}

/// Starts one configured plugin instance: what [`Factory::build`] returns, for its configuration.
pub struct Builder<P: ?Sized> {
    type_name: &'static str,
    http_version: Option<HttpVersion>,
    build: Box<dyn FnOnce() -> BoxFuture<'static, Result<Arc<P>>> + Send>,
}

impl<P: ?Sized> Builder<P> {
    /// The plugin's `type`.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        self.type_name
    }

    /// The HTTP versions the plugin's caches offer by default ([`Factory::HTTP_VERSION`]).
    #[must_use]
    pub fn http_version(&self) -> Option<HttpVersion> {
        self.http_version
    }

    /// Builds the instance.
    ///
    /// # Errors
    ///
    /// The plugin's error from [`Factory::build`].
    pub async fn build(self) -> Result<Arc<P>> {
        (self.build)().await
    }
}

impl<P: ?Sized> fmt::Debug for Builder<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Builder")
            .field("type", &self.type_name)
            .finish_non_exhaustive()
    }
}

/// A factory with its configuration type erased.
trait Prepare<P: ?Sized>: Send + Sync {
    fn prepare(
        &self,
        settings: Table,
        read: &mut Vec<(String, Secret)>,
    ) -> Result<(Table, Builder<P>), PrepareError>;
}

struct Erased<F>(Arc<F>);

impl<F: Factory> Prepare<F::Plugin> for Erased<F> {
    fn prepare(
        &self,
        settings: Table,
        read: &mut Vec<(String, Secret)>,
    ) -> Result<(Table, Builder<F::Plugin>), PrepareError> {
        let config: F::Config =
            serde_path_to_error::deserialize(Files::new(Value::Table(settings), read)).map_err(
                |error| PrepareError::Settings {
                    path: error.path().to_string(),
                    message: error.inner().message().to_owned(),
                },
            )?;
        let resolved = match Value::try_from(&config) {
            Ok(Value::Table(resolved)) => resolved,
            Ok(_) => Table::new(),
            Err(error) => {
                return Err(PrepareError::Settings {
                    path: ".".to_owned(),
                    message: format!("the plugin's settings cannot be printed: {error}"),
                });
            }
        };
        let factory = Arc::clone(&self.0);
        let builder = Builder {
            type_name: F::TYPE,
            http_version: F::HTTP_VERSION,
            build: Box::new(move || factory.build(config)),
        };
        Ok((resolved, builder))
    }
}

#[cfg(test)]
mod tests {
    use toml::Table;

    use super::{PrepareError, Registry};
    use crate::dummy;

    fn settings(text: &str) -> Table {
        text.parse().unwrap()
    }

    #[test]
    fn a_registered_type_prepares_and_builds() {
        let registry = dummy::registry();
        let (resolved, builder) = registry
            .protocol
            .prepare("dummy", settings("upstream = 'https://example.org/'"))
            .unwrap();
        assert_eq!(resolved, settings("upstream = 'https://example.org/'"));
        assert_eq!(builder.type_name(), "dummy");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let protocol = runtime.block_on(builder.build()).unwrap();
        assert!(format!("{protocol:?}").contains("https://example.org/"));
    }

    #[test]
    fn an_unknown_type_lists_the_compiled_in_types() {
        let mut registry = dummy::registry();
        registry.protocol.add(dummy::Other);
        let error = registry
            .protocol
            .prepare("npm", Table::new())
            .err()
            .unwrap();
        assert_eq!(
            error,
            PrepareError::UnknownType(
                "unknown cache type \"npm\"; this build has: dummy, dummy-h2, other".to_owned()
            )
        );
    }

    #[test]
    fn an_empty_build_says_it_has_none() {
        let error = Registry::empty()
            .blob
            .prepare("fs", Table::new())
            .err()
            .unwrap();
        assert_eq!(
            error,
            PrepareError::UnknownType(
                "unknown blob store type \"fs\"; this build has: none".to_owned()
            )
        );
    }

    #[test]
    fn settings_errors_carry_the_key_path() {
        let error = dummy::registry()
            .protocol
            .prepare("dummy", settings("upstream = 1"))
            .err()
            .unwrap();
        let PrepareError::Settings { path, message } = error else {
            panic!("{error:?}");
        };
        assert_eq!(path, "upstream");
        assert!(message.contains("expected a string"), "{message}");
    }

    #[test]
    #[cfg(all(feature = "blob-fs", feature = "blob-s3", feature = "meta-redb"))]
    fn the_default_build_has_the_storage_plugins() {
        let registry = Registry::compiled_in();
        assert_eq!(registry.blob.types(), ["fs", "s3"]);
        assert!(registry.metadata.types().contains(&"redb"));
        let (resolved, _) = registry
            .metadata
            .prepare(
                "redb",
                settings("path = '/var/lib/cachedaddy/metadata.redb'"),
            )
            .unwrap();
        assert_eq!(
            resolved,
            settings("path = '/var/lib/cachedaddy/metadata.redb'\ncache_size = '64MiB'")
        );
        let error = registry
            .blob
            .prepare("fs", settings("path = '/x'\nsize = 1"))
            .err()
            .unwrap();
        assert!(matches!(error, PrepareError::Settings { .. }), "{error:?}");
        let (resolved, _) = registry
            .blob
            .prepare(
                "s3",
                settings(
                    "bucket = 'cache'\nprefix = 'a'\naccess_key_id = 'k'\nsecret_access_key = 's'",
                ),
            )
            .unwrap();
        assert_eq!(
            resolved,
            settings(
                "bucket = 'cache'\nprefix = 'a/'\naccess_key_id = '<redacted>'\nsecret_access_key = '<redacted>'\nurl_style = 'path'\npart_size = '16MiB'\nupload_memory = '64MiB'\nupload_parts = 4\nabort_uploads_after = '1d'\nconnect_timeout = '10s'\nread_timeout = '30s'"
            )
        );
    }

    #[test]
    #[cfg(all(feature = "meta-pg", feature = "coord-pg"))]
    fn the_default_build_has_the_postgres_plugins() {
        let registry = Registry::compiled_in();
        assert!(registry.metadata.types().contains(&"postgres"));
        assert_eq!(registry.coordinator.types(), ["in-process", "postgres"]);
        let (resolved, _) = registry
            .metadata
            .prepare("postgres", settings("host = 'db'\npassword = 'hunter2'"))
            .unwrap();
        assert_eq!(
            resolved,
            settings(
                "host = 'db'\npassword = '<redacted>'\nschema = 'cachedaddy'\ntls = 'verify-full'\n\
                 [pool]\nmax_connections = 16\nmin_connections = 0\nacquire_timeout = '10s'\n\
                 idle_timeout = '10m'\nmax_lifetime = '30m'\nstatement_timeout = '30s'"
            )
        );
        let (resolved, _) = registry
            .coordinator
            .prepare(
                "postgres",
                settings("url = 'postgres://u:hunter2@db/cache'\nlease = '20s'"),
            )
            .unwrap();
        assert_eq!(resolved["url"].as_str(), Some("<redacted>"));
        assert_eq!(resolved["lease"].as_str(), Some("20s"));
        // The coordinator reads its keys through a table of its own first: a secret file still
        // reaches its connection's password, for it and for the metadata store alike.
        let dir = tempfile::tempdir().unwrap();
        let password = dir.path().join("password");
        std::fs::write(&password, "hunter2\n").unwrap();
        std::fs::set_permissions(
            &password,
            std::os::unix::fs::PermissionsExt::from_mode(0o400),
        )
        .unwrap();
        let text = format!(
            "host = 'db'\npassword_file = {:?}",
            password.to_str().unwrap()
        );
        let shown = format!("<redacted, read from {}>", password.display());
        let mut read = Vec::new();
        let (resolved, _) = registry
            .coordinator
            .prepare_reading("postgres", settings(&text), &mut read)
            .unwrap();
        assert_eq!(resolved["password"].as_str(), Some(shown.as_str()));
        let (resolved, _) = registry
            .metadata
            .prepare_reading("postgres", settings(&text), &mut read)
            .unwrap();
        assert_eq!(resolved["password"].as_str(), Some(shown.as_str()));
        assert_eq!(read.len(), 2);
        assert!(read.iter().all(|(_, secret)| secret.expose() == "hunter2"));
        let error = registry
            .coordinator
            .prepare("postgres", settings("lease = '1s'\nhots = 'db'"))
            .err()
            .unwrap();
        assert!(matches!(error, PrepareError::Settings { .. }), "{error:?}");
    }

    #[test]
    #[cfg(feature = "proto-crates")]
    fn the_crates_protocol_prefers_http2() {
        let (_, builder) = Registry::compiled_in()
            .protocol
            .prepare("crates", Table::new())
            .unwrap();
        assert_eq!(
            builder.http_version(),
            Some(cachedaddy_api::HttpVersion::Http2)
        );
        let (_, builder) = dummy::registry()
            .protocol
            .prepare("dummy", Table::new())
            .unwrap();
        assert_eq!(
            builder.http_version(),
            None,
            "a protocol that declares none"
        );
    }

    #[test]
    #[should_panic(expected = "two cache plugins have the type \"dummy\"")]
    fn two_factories_cannot_share_a_type() {
        dummy::registry().protocol.add(dummy::Protocol);
    }
}
