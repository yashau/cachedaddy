//! A test-only plugin of every kind the configuration instantiates, to exercise the registry and
//! configuration without real plugins.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::SystemTime;

use cachedaddy_api::{
    self as api, BlobSummary, BoxFuture, BoxStream, ByteRange, ByteStream, CacheKey, CacheName,
    Digest, Entry, EntryKey, EntrySummary, Error, EvictionView, Factory, HumanDuration, Orphan,
    Plan, Request, Result, Secret, Stream, Touch, Victims,
};
use serde::{Deserialize, Serialize};

use crate::registry::Registry;

/// A registry holding the dummy plugin in every slot, as type `dummy`.
pub(crate) fn registry() -> Registry {
    let mut registry = Registry::empty();
    registry.protocol.add(Protocol);
    registry.protocol.add(Http2);
    registry.blob.add(Blob);
    registry.metadata.add(Metadata);
    registry.coordinator.add(cachedaddy_core::InProcessFactory);
    registry.exporter.add(Exporter);
    registry.dns.add(Dns);
    registry.validator.add(Validator);
    registry.auth.add(Auth);
    registry
}

/// Its settings, all optional; unknown keys are refused.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upstream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ttl: Option<HumanDuration>,
    /// As a DNS provider's or an auth scheme's own: an exporter's are the core's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout: Option<HumanDuration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ca_file: Option<String>,
}

/// The plugin: it does nothing.
#[derive(Debug)]
pub(crate) struct Dummy(#[expect(dead_code, reason = "read only through Debug")] Settings);

/// A dummy metadata store: a shared one, as PostgreSQL is (not [`api::MetadataStore::exclusive`]).
/// For the handover tests, which need the redb store too.
#[cfg(feature = "meta-redb")]
pub(crate) fn shared() -> Dummy {
    Dummy(Settings {
        upstream: None,
        path: None,
        token: None,
        ttl: None,
        timeout: None,
        ca_file: None,
    })
}

fn fail<T: Send + 'static>() -> BoxFuture<'static, Result<T>> {
    Box::pin(async { Err(Error::Unavailable("dummy".to_owned())) })
}

fn nothing<T: Send + 'static>() -> BoxStream<'static, Result<T>> {
    struct Empty<T>(std::marker::PhantomData<T>);
    impl<T> Stream for Empty<T> {
        type Item = Result<T>;
        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<T>>> {
            Poll::Ready(None)
        }
    }
    Box::pin(Empty(std::marker::PhantomData))
}

impl api::Protocol for Dummy {
    fn classify(&self, _: &Request) -> Result<Plan> {
        Err(Error::NotFound)
    }
}

impl api::BlobStore for Dummy {
    fn put(&self, _: Digest, _: u64, _: ByteStream) -> BoxFuture<'_, Result<()>> {
        fail()
    }
    fn get(&self, _: Digest, _: ByteRange) -> BoxFuture<'_, Result<ByteStream>> {
        fail()
    }
    fn head(&self, _: Digest) -> BoxFuture<'_, Result<Option<u64>>> {
        fail()
    }
    fn delete(&self, _: Digest) -> BoxFuture<'_, Result<()>> {
        fail()
    }
    fn list(&self, _: String) -> BoxStream<'_, Result<Digest>> {
        nothing()
    }
}

impl EvictionView for Dummy {
    fn cache_size(&self, _: CacheName) -> BoxFuture<'_, Result<u64>> {
        fail()
    }
    fn total_size(&self) -> BoxFuture<'_, Result<u64>> {
        fail()
    }
    fn orphaned_size(&self) -> BoxFuture<'_, Result<u64>> {
        fail()
    }
    fn entries_by_last_used(&self, _: CacheName) -> BoxStream<'_, Result<EntrySummary>> {
        nothing()
    }
    fn blobs_by_last_used(&self) -> BoxStream<'_, Result<BlobSummary>> {
        nothing()
    }
    fn blob_caches(&self, _: Digest) -> BoxFuture<'_, Result<Vec<CacheName>>> {
        fail()
    }
}

impl api::MetadataStore for Dummy {
    fn cache_objects(&self, _: CacheName) -> BoxFuture<'_, Result<u64>> {
        fail()
    }
    fn top_groups(
        &self,
        _: Option<CacheName>,
        _: api::UsageOrder,
        _: usize,
    ) -> BoxFuture<'_, Result<Vec<api::GroupUsage>>> {
        fail()
    }
    fn group_usage(
        &self,
        _: Vec<(CacheName, String)>,
    ) -> BoxFuture<'_, Result<Vec<api::GroupUsage>>> {
        fail()
    }
    fn get_entry(&self, _: EntryKey) -> BoxFuture<'_, Result<Option<Entry>>> {
        fail()
    }
    fn put_entry(&self, _: EntryKey, _: Entry) -> BoxFuture<'_, Result<()>> {
        fail()
    }
    fn insert_entry(&self, _: EntryKey, _: Entry) -> BoxFuture<'_, Result<bool>> {
        fail()
    }
    fn entries_with_prefix(
        &self,
        _: CacheName,
        _: String,
    ) -> BoxStream<'_, Result<(CacheKey, Entry)>> {
        nothing()
    }
    fn touch(&self, _: Vec<Touch>) -> BoxFuture<'_, Result<()>> {
        fail()
    }
    fn evict(&self, _: Victims, _: SystemTime) -> BoxFuture<'_, Result<Vec<EntryKey>>> {
        fail()
    }
    fn orphans(&self, _: SystemTime) -> BoxStream<'_, Result<Orphan>> {
        nothing()
    }
    fn forget_orphan(&self, _: Digest) -> BoxFuture<'_, Result<bool>> {
        fail()
    }
    fn known_blobs(&self, _: Vec<Digest>) -> BoxFuture<'_, Result<Vec<bool>>> {
        fail()
    }
    fn adopt_orphans(&self, _: Vec<(Digest, u64)>, _: SystemTime) -> BoxFuture<'_, Result<u64>> {
        fail()
    }
    fn add_stats(&self, _: api::StatsFlush) -> BoxFuture<'_, Result<()>> {
        fail()
    }
    fn stats(&self, _: api::StatsQuery) -> BoxFuture<'_, Result<Vec<api::StatsRow>>> {
        fail()
    }
    fn prune_stats(&self, _: SystemTime, _: SystemTime) -> BoxFuture<'_, Result<u64>> {
        fail()
    }
    fn state(&self, _: String) -> BoxFuture<'_, Result<Option<api::Bytes>>> {
        fail()
    }
    fn put_state(&self, _: String, _: api::Bytes) -> BoxFuture<'_, Result<()>> {
        fail()
    }
    /// Grants whatever is asked, as a shared store with room would.
    fn take_budget(
        &self,
        take: api::BudgetTake,
    ) -> BoxFuture<'_, Result<Option<api::BudgetGrant>>> {
        Box::pin(async move {
            Ok(Some(api::BudgetGrant {
                granted: take.want,
                left: take.limit.saturating_sub(take.want),
                slot_left: take.window / 32,
                retry: std::time::Duration::ZERO,
            }))
        })
    }
}

impl api::Dns01Provider for Dummy {
    fn create(&self, _: api::TxtRecord) -> BoxFuture<'_, Result<api::RecordId>> {
        fail()
    }
    fn delete(&self, _: api::TxtRecord, _: api::RecordId) -> BoxFuture<'_, Result<()>> {
        fail()
    }
}

impl api::JobTokenValidator for Dummy {
    fn validate(&self, _: String) -> BoxFuture<'_, Result<api::JobScope>> {
        fail()
    }
}

/// Allows the token `dummy-token` as the principal `dummy`.
impl api::AuthScheme for Dummy {
    fn authenticate<'a>(
        &'a self,
        credential: &'a api::Credential,
    ) -> BoxFuture<'a, api::AuthDecision> {
        let allowed = *credential == api::Credential::Token("dummy-token".to_owned());
        Box::pin(async move {
            if allowed {
                api::AuthDecision::Allow(api::Principal::configured("dummy"))
            } else {
                api::AuthDecision::Deny
            }
        })
    }
}

impl api::Exporter for Dummy {
    fn takes(&self) -> api::Takes {
        api::Takes::default()
    }
    fn encode(&self, _: &api::Batch) -> Result<Vec<api::Push>> {
        Ok(Vec::new())
    }
}

/// Declares a factory building [`Dummy`] as `dyn $trait`, under `$type`.
macro_rules! factory {
    ($name:ident, $trait:ident, $type:literal) => {
        #[derive(Debug)]
        pub(crate) struct $name;

        impl Factory for $name {
            type Plugin = dyn api::$trait;
            type Config = Settings;
            const TYPE: &'static str = $type;

            fn build(&self, config: Settings) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
                Box::pin(async move { Ok(Arc::new(Dummy(config)) as Arc<Self::Plugin>) })
            }
        }
    };
}

factory!(Protocol, Protocol, "dummy");
factory!(Other, Protocol, "other");

/// A protocol that prefers HTTP/2 ([`Factory::HTTP_VERSION`]), as type `dummy-h2`.
#[derive(Debug)]
pub(crate) struct Http2;

impl Factory for Http2 {
    type Plugin = dyn api::Protocol;
    type Config = Settings;
    const TYPE: &'static str = "dummy-h2";
    const HTTP_VERSION: Option<api::HttpVersion> = Some(api::HttpVersion::Http2);

    fn build(&self, config: Settings) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Dummy(config)) as Arc<Self::Plugin>) })
    }
}
factory!(Blob, BlobStore, "dummy");
factory!(Metadata, MetadataStore, "dummy");
factory!(Exporter, Exporter, "dummy");
factory!(Dns, Dns01Provider, "dummy");
factory!(Validator, JobTokenValidator, "dummy");
factory!(Auth, AuthScheme, "dummy");
