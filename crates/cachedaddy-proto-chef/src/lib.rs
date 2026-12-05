//! The chef protocol of cachedaddy (`type = "chef"`): a read-only pull-through cache of a Chef
//! Supermarket (supermarket.chef.io by default) as Berkshelf, Policyfiles (`chef install`) and
//! `knife supermarket` read it: the Supermarket API (docs.chef.io, *Supermarket API*).
//!
//! - **`/universe`** lists every version of every cookbook with its dependencies and its
//!   `location_path` and `download_url`. Mutable, fresh for `metadata_ttl`; its links are
//!   rewritten to the cache, so Berkshelf asks the cache for each version's document and a
//!   Policyfile for each archive.
//! - **`/api/v1/cookbooks/<cookbook>`** (a cookbook, linking each version) is mutable, fresh for
//!   `metadata_ttl`, rewritten as the universe is.
//! - **`/api/v1/cookbooks/<cookbook>/versions/<version>`** (one version, linking its archive as
//!   `file`) is mutable, fresh for `version_ttl` (`latest` for `metadata_ttl`), rewritten. The
//!   version may be written with dots or, as Berkshelf writes it, underscores (`1_2_3`): one
//!   entry for both.
//! - **`.../versions/<version>/download`**, the archive, is immutable, fetched from the
//!   Supermarket's download path, which redirects to its storage (for supermarket.chef.io, an S3
//!   bucket, named in [`Protocol::redirect_hosts`]). The Supermarket publishes no digest of an
//!   archive (a version's document gives its size alone), so archives are stored as fetched.
//! - **Writes** (sharing a cookbook: anything but `GET` and `HEAD`) are 405, without asking
//!   upstream; any other path is 404.
//!
//! [`Protocol::redirect_hosts`]: cachedaddy_api::Protocol::redirect_hosts

mod config;
mod describe;
mod links;
mod path;

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    BoxFuture, Bytes, CacheKey, Class, Document, Error, Headers, Method, Plan, Request, Result,
    UpstreamRequest,
};

pub use config::ChefConfig;

use links::Links;
use path::{Target, Version};

/// Where supermarket.chef.io keeps cookbook archives: its download path redirects there.
const PUBLIC_STORAGE: &str = "supermarket-production-cookbooks.s3.amazonaws.com";

/// The factory, registered as `type = "chef"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = ChefConfig;
    const TYPE: &'static str = "chef";

    fn build(&self, config: ChefConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Chef::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `chef` cache.
#[derive(Debug)]
pub struct Chef {
    config: ChefConfig,
    links: Links,
    /// The storage hosts the upstream's downloads redirect to: the public Supermarket's alone.
    redirect_hosts: Vec<String>,
}

impl Chef {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: ChefConfig) -> Self {
        let redirect_hosts = if config.upstream == config::DEFAULT_UPSTREAM {
            vec![PUBLIC_STORAGE.to_owned()]
        } else {
            Vec::new()
        };
        Self {
            links: Links::new(&config.upstream),
            config,
            redirect_hosts,
        }
    }

    /// The plan of `path` (below the cache and the upstream alike).
    fn plan(&self, path: String, class: Class, rewrite: bool, group: Option<&str>) -> Plan {
        Plan {
            upstreams: vec![UpstreamRequest {
                method: Method::Get,
                url: format!("{}{path}", self.config.upstream),
                headers: Headers::new(),
            }],
            key: CacheKey::new(path),
            class,
            expected_digest: None,
            rewrite,
            group: group.map(str::to_owned),
            fresh_after: Vec::new(),
            stats_type: None,
        }
    }

    const fn metadata(&self) -> Class {
        Class::Mutable {
            ttl: self.config.metadata_ttl.0,
        }
    }

    /// How a version's document or archive is held: `latest` moves with each release.
    fn version(&self, version: &Version<'_>, settled: Class) -> Class {
        if version.latest() {
            self.metadata()
        } else {
            settled
        }
    }
}

impl cachedaddy_api::Protocol for Chef {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "this Supermarket is a read-only cache: `knife supermarket share` goes to the \
                 Supermarket itself"
                    .to_owned(),
            ));
        }
        // The query is dropped: the API reads none on these paths.
        Ok(match path::target(&request.path)? {
            Target::Universe => self.plan("/universe".to_owned(), self.metadata(), true, None),
            Target::Cookbook(name) => self.plan(
                format!("{}/cookbooks/{name}", path::API),
                self.metadata(),
                true,
                Some(name),
            ),
            Target::Version(version) => {
                let ttl = self.config.version_ttl.0;
                let class = self.version(&version, Class::Mutable { ttl });
                self.plan(version.document(), class, true, Some(version.name))
            }
            Target::Download(version) => {
                let class = self.version(&version, Class::Immutable);
                let path = format!("{}/download", version.document());
                self.plan(path, class, false, Some(version.name))
            }
        })
    }

    fn rewrite(&self, request: &Request, document: Document) -> Result<Document> {
        if matches!(path::target(&request.path)?, Target::Download(_)) {
            return Err(Error::Invalid("an archive is never rewritten".to_owned()));
        }
        let body = self
            .links
            .rewrite(&document.body, &request.base_url)
            .map_err(|why| Error::Invalid(format!("the Supermarket's document: {why}")))?;
        Ok(Document {
            headers: document.headers,
            body: Bytes::from(body),
        })
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    fn redirect_hosts(&self, _upstream: &UpstreamRequest) -> &[String] {
        &self.redirect_hosts
    }

    /// The documents are JSON; an archive is a gzip file already.
    fn compressible(&self, plan: &Plan) -> bool {
        plan.rewrite
    }

    /// An archive is one version of its cookbook, for a cache's denylist.
    fn artefact_version(&self, request: &Request, _plan: &Plan) -> Option<(String, String)> {
        match path::target(&request.path).ok()? {
            Target::Download(version) if !version.latest() => {
                Some((version.name.to_owned(), version.version))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
