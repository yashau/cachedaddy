//! The conda protocol of cachedaddy (`type = "conda"`): a read-only pull-through cache of the
//! conda channels below one upstream (`https://conda.anaconda.org` for conda-forge, bioconda and
//! the other community channels, `https://repo.anaconda.com` for Anaconda's `defaults`). Clients
//! reach it as a channel alias (`channel_alias` in `.condarc`), as the `default_channels`, or by
//! a channel's full URL; pixi through a mirror.
//!
//! The cache's own layout, below its prefix (a channel may be several segments: `pkgs/main`,
//! `conda-forge/label/broken`):
//!
//! | Path | What | Class |
//! |---|---|---|
//! | `/<channel>/<subdir>/repodata.json`, `current_repodata.json`, `run_exports.json` | repodata | mutable, `repodata_ttl` (10 minutes), may travel coded |
//! | the same with `.zst` or `.bz2`, and `repodata.jlap` | compressed repodata, its patch log | mutable, `repodata_ttl` |
//! | a `HEAD` of any of those | a client's probe for a form | passed through, nothing stored |
//! | `/<channel>/channeldata.json` | the channel's summary | mutable, `repodata_ttl`, may travel coded |
//! | `/<channel>/<subdir>/repodata_shards.msgpack.zst` | the shard index (CEP 16) | mutable, `shard_index_ttl` (1 minute) |
//! | `/<channel>/<subdir>/<sha256>.msgpack.zst`, or below `shards/` | a shard | immutable, verified against its name |
//! | `/<channel>/<subdir>/_shard/<name>` | one package's shard, found through the shard index (the cache's own path) | planned from the shard index |
//! | `/<channel>/<subdir>/<name>-<version>-<build>.conda` or `.tar.bz2` | a package | immutable, verified against its shard's `sha256` |
//!
//! Everything else is 404. Repodata names its packages by file name relative to the subdir, so
//! no document is rewritten. A package is verified with no lookup of its own: its plan names its
//! shard (`_shard/<name>`) as the document its digest is in, which the core fetches beside it,
//! through the subdir's shard index, and caches as clients' own requests for both would be.

mod config;
mod describe;
mod msgpack;
mod path;
mod shards;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Aged, Algorithm, Artefact, BoxFuture, CacheKey, Checksum, ChecksumDocument, Class, Document,
    Error, Headers, Method, Plan, Released, Releases, Request, Result, Source, Sourced,
    UpstreamRequest,
};

pub use config::CondaConfig;

use crate::path::{SHARD_INDEX, SHARD_OF, Target};

/// The factory, registered as `type = "conda"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Factory;

impl cachedaddy_api::Factory for Factory {
    type Plugin = dyn cachedaddy_api::Protocol;
    type Config = CondaConfig;
    const TYPE: &'static str = "conda";

    fn build(&self, config: CondaConfig) -> BoxFuture<'static, Result<Arc<Self::Plugin>>> {
        Box::pin(async move { Ok(Arc::new(Conda::new(config)) as Arc<Self::Plugin>) })
    }
}

/// One `conda` cache.
#[derive(Debug)]
pub struct Conda {
    config: CondaConfig,
}

/// The cache's path of one package's shard in `channel`'s `subdir`.
fn shard_of(channel: &str, subdir: &str, name: &str) -> String {
    format!("/{channel}/{subdir}/{SHARD_OF}/{name}")
}

/// `/<dir>/<relative>` with `.` and `..` segments resolved; `None` when `..` climbs out.
fn joined(dir: &str, relative: &str) -> Option<String> {
    let mut segments: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            _ => segments.push(segment),
        }
    }
    let mut path = String::new();
    for segment in segments {
        path.push('/');
        path.push_str(segment);
    }
    Some(path)
}

impl Conda {
    /// A cache with these settings.
    #[must_use]
    pub fn new(config: CondaConfig) -> Self {
        Self { config }
    }

    /// The target of `request`'s path, if the cache serves it.
    fn target<'a>(&self, request: &'a Request) -> Option<Target<'a>> {
        path::target(&request.path).filter(|target| self.config.serves(target.channel()))
    }

    /// The path below the cache's prefix of a shard the index of `channel`'s `subdir` puts at
    /// `base` + `<sha256>.msgpack.zst` (CEP 16: `shards_base_url`, relative to the index, or a
    /// URL); `None` for one outside the upstream.
    fn shard_path(&self, channel: &str, subdir: &str, base: &str, sha256: &str) -> Option<String> {
        let file = format!("{base}{sha256}.msgpack.zst");
        if file.contains("://") {
            let rest = file.strip_prefix(&self.config.upstream)?;
            return rest.starts_with('/').then(|| rest.to_owned());
        }
        if file.starts_with('/') {
            // A path on the upstream's host: below the upstream's own path, if it has one.
            let origin_end = self
                .config
                .upstream
                .find("://")
                .map(|at| at + 3)
                .and_then(|at| self.config.upstream[at..].find('/').map(|end| at + end));
            let prefix = origin_end.map_or("", |end| &self.config.upstream[end..]);
            return file.strip_prefix(prefix).map(str::to_owned);
        }
        joined(&format!("/{channel}/{subdir}"), &file)
    }

    fn upstream(&self, path: &str) -> Vec<UpstreamRequest> {
        vec![UpstreamRequest {
            method: Method::Get,
            url: format!("{}{path}", self.config.upstream),
            headers: Headers::new(),
        }]
    }
}

/// A plan for the object at `path`.
fn plan(path: &str, class: Class, upstreams: Vec<UpstreamRequest>) -> Plan {
    Plan {
        key: CacheKey::new(path),
        class,
        upstreams,
        expected_digest: None,
        rewrite: false,
        group: None,
        fresh_after: Vec::new(),
    }
}

impl cachedaddy_api::Protocol for Conda {
    fn describe(&self, base: &cachedaddy_api::ClientBase) -> cachedaddy_api::Description {
        describe::describe(base, &self.config.upstream)
    }

    fn classify(&self, request: &Request) -> Result<Plan> {
        if !matches!(request.method, Method::Get | Method::Head) {
            return Err(Error::Unsupported(
                "this conda channel cache is read-only".to_owned(),
            ));
        }
        if request.query.is_some() {
            return Err(Error::NotFound);
        }
        let target = self.target(request).ok_or(Error::NotFound)?;
        let path = request.path.as_str();
        let repodata = Class::Mutable {
            ttl: self.config.repodata_ttl.0,
        };
        Ok(match target {
            // A `HEAD` of repodata is a client's probe for a form (mamba and micromamba ask
            // whether `repodata.json.zst` exists): answered by the upstream, so it never fills
            // the cache with tens of megabytes no one asked for.
            Target::Index { .. } if request.method == Method::Head => {
                let mut upstreams = self.upstream(path);
                upstreams[0].method = Method::Head;
                plan(path, Class::PassThrough, upstreams)
            }
            Target::ChannelData { .. } | Target::Index { .. } => {
                plan(path, repodata, self.upstream(path))
            }
            Target::ShardIndex { .. } => plan(
                path,
                Class::Mutable {
                    ttl: self.config.shard_index_ttl.0,
                },
                self.upstream(path),
            ),
            Target::Shard { sha256, .. } => Plan {
                expected_digest: Some(sha256.parse()?),
                ..plan(path, Class::Immutable, self.upstream(path))
            },
            Target::ShardOf { name, .. } => Plan {
                group: Some(name.to_owned()),
                ..plan(path, Class::Dependent, Vec::new())
            },
            Target::Package { name, .. } => Plan {
                group: Some(name.to_owned()),
                ..plan(path, Class::Immutable, self.upstream(path))
            },
        })
    }

    /// A package's shard is found through its subdir's shard index.
    fn dependency(&self, request: &Request) -> Result<String> {
        match self.target(request) {
            Some(Target::ShardOf {
                channel, subdir, ..
            }) => Ok(format!("/{channel}/{subdir}/{SHARD_INDEX}")),
            _ => Err(Error::NotFound),
        }
    }

    fn resolve(&self, request: &Request, dependency: Document) -> Result<Plan> {
        let Some(Target::ShardOf {
            channel,
            subdir,
            name,
        }) = self.target(request)
        else {
            return Err(Error::NotFound);
        };
        let index = shards::unzstd(&dependency.body)
            .map_err(|why| Error::Invalid(format!("the shard index is {why}")))?;
        let located = shards::locate(&index, name)
            .map_err(|why| Error::Invalid(format!("the shard index is {why}")))?
            .ok_or(Error::NotFound)?;
        let path = self
            .shard_path(channel, subdir, &located.base, &located.sha256)
            .ok_or(Error::NotFound)?;
        let shard = Request {
            path,
            query: None,
            ..request.clone()
        };
        // Only a shard of the cache's own, named by the digest the index gives.
        match self.target(&shard) {
            Some(Target::Shard { sha256, .. }) if sha256 == located.sha256 => self.classify(&shard),
            _ => Err(Error::NotFound),
        }
    }

    fn negative_ttl(&self) -> Duration {
        self.config.negative_ttl.0
    }

    /// Plain JSON documents; the `.zst`, `.bz2` and msgpack forms are compressed already,
    /// and packages are archives.
    fn compressible(&self, plan: &Plan) -> bool {
        matches!(
            path::target(plan.key.as_str()),
            Some(Target::ChannelData { .. } | Target::Index { json: true, .. })
        )
    }

    /// A package is checked against its shard's `sha256`, the shard fetched (through the shard
    /// index) beside it.
    fn checksum_documents(&self, request: &Request, _plan: &Plan) -> Vec<ChecksumDocument> {
        match self.target(request) {
            Some(Target::Package {
                channel,
                subdir,
                name,
                ..
            }) => vec![ChecksumDocument {
                path: shard_of(channel, subdir, name),
                headers: Headers::new(),
                fetch: true,
            }],
            _ => Vec::new(),
        }
    }

    fn document_checksums(
        &self,
        request: &Request,
        _source: &ChecksumDocument,
        document: Document,
    ) -> Vec<Checksum> {
        let Some(Target::Package { file, .. }) = self.target(request) else {
            return Vec::new();
        };
        let Ok(shard) = shards::unzstd(&document.body) else {
            return Vec::new();
        };
        shards::find(&shard, file)
            .ok()
            .flatten()
            .and_then(|record| record.sha256)
            .and_then(|hex| Checksum::from_hex(&hex))
            .filter(|checksum| checksum.algorithm == Algorithm::Sha256)
            .into_iter()
            .collect()
    }

    /// A package is one file of a package's build, dated by its record in its shard. Repodata
    /// is left alone: it lists every package of a subdir, hundreds of megabytes of it (see
    /// design.md, *Conda*).
    fn aged(&self, request: &Request, _plan: &Plan) -> Option<Aged> {
        match self.target(request)? {
            Target::Package {
                channel,
                subdir,
                name,
                file,
                ..
            } => Some(Aged::Artefact(Artefact {
                package: name.to_ascii_lowercase(),
                version: file.to_owned(),
                released: None,
                listing: Source::path(shard_of(channel, subdir, name)),
            })),
            _ => None,
        }
    }

    /// Each file of the shard, at its `timestamp`; a record without one is of unknown time.
    fn release_times(
        &self,
        _request: &Request,
        document: &Document,
        _sources: &[Sourced],
        _cutoff: SystemTime,
    ) -> Result<Releases> {
        let shard = shards::unzstd(&document.body)
            .map_err(|why| Error::Invalid(format!("the shard is {why}")))?;
        let records =
            shards::records(&shard).map_err(|why| Error::Invalid(format!("the shard is {why}")))?;
        Ok(Releases {
            versions: records
                .into_iter()
                .map(|(file, record)| {
                    let released = record.timestamp.map_or(Released::Unknown, Released::At);
                    (file, released)
                })
                .collect(),
            more: Vec::new(),
        })
    }

    fn package_name(&self, name: &str) -> String {
        name.to_ascii_lowercase()
    }

    /// The version a package file names (`numpy-2.3.0-py312h_0.conda` is `2.3.0`), lowercase,
    /// as conda compares versions; a version on its own stays as it is, lowercase.
    fn version_name(&self, version: &str) -> String {
        path::package(version)
            .map_or(version, |(_, version)| version)
            .trim()
            .to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests;
