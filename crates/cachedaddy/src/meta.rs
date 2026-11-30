//! `cachedaddy meta export` and `cachedaddy meta import`: the portable metadata dump (R49).
//!
//! The commands are generic over the `[metadata]` backend: each backend crate provides `export`
//! and `import` beside its store (the dump format, `cachedaddy_api::dump`, is the same for all),
//! and [`Store`] dispatches on `type`; the `MetadataStore` trait does not carry the dump. A
//! backend without one is refused with "export/import not implemented for <type>". redb's are
//! offline (a running server holds the file's lock); PostgreSQL's export reads one snapshot, so it
//! may run beside servers, and its import needs a store that holds nothing.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use cachedaddy::config::Backend;

/// What a dump held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub blobs: u64,
    pub entries: u64,
    pub state: u64,
    pub stats: u64,
}

impl From<cachedaddy_api::dump::Counts> for Counts {
    fn from(counts: cachedaddy_api::dump::Counts) -> Self {
        Self {
            blobs: counts.blobs,
            entries: counts.entries,
            state: counts.state,
            stats: counts.stats,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("export/import not implemented for {0}")]
    NotImplemented(String),
    // Only backends that dump parse settings here, so the variant exists with them.
    #[cfg(any(feature = "meta-redb", feature = "meta-pg"))]
    #[error("cannot read the [metadata] settings: {0}")]
    Settings(String),
    #[error("{0}")]
    Store(#[from] cachedaddy_api::Error),
    #[error("{}: {source}", path.display())]
    File { path: PathBuf, source: io::Error },
}

/// Where a dump goes to or comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Standard output or input (`-`, or no argument).
    Stdio,
    File(PathBuf),
}

impl Target {
    pub fn from_arg(arg: Option<&Path>) -> Self {
        match arg {
            None => Self::Stdio,
            Some(path) if path == Path::new("-") => Self::Stdio,
            Some(path) => Self::File(path.to_owned()),
        }
    }
}

/// The store a `[metadata]` section names, if its backend can dump.
enum Store {
    #[cfg(feature = "meta-redb")]
    Redb(PathBuf),
    #[cfg(feature = "meta-pg")]
    Postgres(Box<cachedaddy_meta_pg::Config>),
}

#[cfg(any(feature = "meta-redb", feature = "meta-pg"))]
fn settings<T: serde::de::DeserializeOwned>(backend: &Backend) -> Result<T, Error> {
    backend
        .settings
        .clone()
        .try_into()
        .map_err(|error: toml::de::Error| Error::Settings(error.message().to_owned()))
}

impl Store {
    fn of(backend: &Backend) -> Result<Self, Error> {
        match backend.type_name.as_str() {
            #[cfg(feature = "meta-redb")]
            "redb" => Ok(Self::Redb(
                settings::<cachedaddy_meta_redb::Config>(backend)?.path,
            )),
            #[cfg(feature = "meta-pg")]
            "postgres" => Ok(Self::Postgres(Box::new(settings(backend)?))),
            other => Err(Error::NotImplemented(other.to_owned())),
        }
    }

    /// Writes the store as a dump to `out`. Blocking.
    #[cfg_attr(
        not(any(feature = "meta-redb", feature = "meta-pg")),
        expect(
            unused_variables,
            clippy::needless_pass_by_value,
            reason = "with no dumping backend compiled in, nothing uses `out`"
        )
    )]
    fn export(&self, out: impl Write) -> Result<Counts, Error> {
        match *self {
            #[cfg(feature = "meta-redb")]
            Self::Redb(ref path) => Ok(cachedaddy_meta_redb::export(path, out)?.into()),
            #[cfg(feature = "meta-pg")]
            Self::Postgres(ref config) => {
                Ok(block_on(cachedaddy_meta_pg::export(config, out))??.into())
            }
        }
    }

    /// Reads a dump into a new store. Blocking.
    #[cfg_attr(
        not(any(feature = "meta-redb", feature = "meta-pg")),
        expect(
            unused_variables,
            clippy::needless_pass_by_value,
            reason = "with no dumping backend compiled in, nothing uses `input`"
        )
    )]
    fn import(&self, input: impl BufRead) -> Result<Counts, Error> {
        match *self {
            #[cfg(feature = "meta-redb")]
            Self::Redb(ref path) => Ok(cachedaddy_meta_redb::import(input, path)?.into()),
            #[cfg(feature = "meta-pg")]
            Self::Postgres(ref config) => {
                Ok(block_on(cachedaddy_meta_pg::import(input, config))??.into())
            }
        }
    }
}

/// Runs a backend's async dump on a runtime of its own: the command line has none.
#[cfg(feature = "meta-pg")]
fn block_on<T>(work: impl Future<Output = T>) -> Result<T, Error> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| Error::File {
            path: PathBuf::from("<runtime>"),
            source,
        })?;
    Ok(runtime.block_on(work))
}

/// Writes the store as a dump to `out`. Blocking.
pub fn export(backend: &Backend, out: impl Write) -> Result<Counts, Error> {
    Store::of(backend)?.export(out)
}

/// Reads a dump into a new store; an existing one is never overwritten. Blocking.
pub fn import(backend: &Backend, input: impl BufRead) -> Result<Counts, Error> {
    Store::of(backend)?.import(input)
}

/// Exports to a file or standard output. A file is made new (an existing one is never
/// overwritten) and removed again if the export fails, so a dump on disk is a whole one.
pub fn export_to(backend: &Backend, target: &Target) -> Result<Counts, Error> {
    // Refuse before touching the output: an unsupported backend leaves no empty file.
    Store::of(backend)?;
    match target {
        Target::Stdio => {
            let mut stdout = io::stdout().lock();
            let counts = export(backend, &mut stdout)?;
            stdout.flush().map_err(|source| Error::File {
                path: PathBuf::from("<stdout>"),
                source,
            })?;
            Ok(counts)
        }
        Target::File(path) => {
            let file_error = |source| Error::File {
                path: path.clone(),
                source,
            };
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(file_error)?;
            let result = export(backend, &mut file)
                .and_then(|counts| file.sync_all().map(|()| counts).map_err(file_error));
            drop(file);
            if result.is_err() {
                let _ = fs::remove_file(path);
            }
            result
        }
    }
}

/// Imports from a file or standard input.
pub fn import_from(backend: &Backend, target: &Target) -> Result<Counts, Error> {
    Store::of(backend)?;
    match target {
        Target::Stdio => import(backend, io::stdin().lock()),
        Target::File(path) => {
            let file = File::open(path).map_err(|source| Error::File {
                path: path.clone(),
                source,
            })?;
            import(backend, BufReader::new(file))
        }
    }
}

#[cfg(all(test, feature = "meta-redb"))]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use cachedaddy_api::{
        ByteSize, CacheKey, CacheName, Digest, Entry, EntryKey, EvictionView, Headers,
        MetadataStore, Touch, Validators,
    };
    use cachedaddy_conformance::support::{collect, sha256};
    use cachedaddy_meta_redb::RedbMetadataStore;

    use super::*;

    fn backend(type_name: &str, path: &Path) -> Backend {
        let settings = format!("path = {:?}", path.to_str().unwrap());
        Backend {
            type_name: type_name.to_owned(),
            settings: settings.parse().unwrap(),
        }
    }

    fn key(cache: &str, key: &str) -> EntryKey {
        EntryKey {
            cache: CacheName::new(cache).unwrap(),
            key: CacheKey::new(key),
        }
    }

    fn entry(digest: Digest, size: u64, secs: u64) -> Entry {
        let mut headers = Headers::new();
        headers.append("Content-Type", "text/plain");
        Entry {
            digest,
            size,
            headers,
            validators: Validators::default(),
            fetched_at: UNIX_EPOCH + Duration::from_secs(secs),
            last_used: UNIX_EPOCH + Duration::from_secs(secs),
            group: None,
        }
    }

    async fn open(path: &Path) -> RedbMetadataStore {
        RedbMetadataStore::open(path.to_owned(), ByteSize(4 << 20))
            .await
            .unwrap()
    }

    /// Two caches, a shared blob and a touched entry.
    async fn populate(path: &Path) {
        let store = open(path).await;
        let (a, b) = (sha256(b"a"), sha256(b"b"));
        store
            .put_entry(key("npm", "/a"), entry(a, 10, 100))
            .await
            .unwrap();
        store
            .put_entry(key("pypi", "/a"), entry(a, 10, 200))
            .await
            .unwrap();
        store
            .put_entry(key("npm", "/b"), entry(b, 20, 300))
            .await
            .unwrap();
        store
            .touch(vec![Touch {
                key: key("npm", "/b"),
                at: UNIX_EPOCH + Duration::from_mins(15),
            }])
            .await
            .unwrap();
    }

    /// What a client and eviction can see of the store at `path`.
    async fn observe(path: &Path) -> Vec<String> {
        let store = open(path).await;
        let mut seen = Vec::new();
        for (cache, k) in [("npm", "/a"), ("pypi", "/a"), ("npm", "/b")] {
            seen.push(format!(
                "{:?}",
                store.get_entry(key(cache, k)).await.unwrap()
            ));
        }
        for cache in ["npm", "pypi"] {
            let name = CacheName::new(cache).unwrap();
            let size = store.cache_size(name.clone()).await.unwrap();
            let entries = collect(store.entries_by_last_used(name)).await.unwrap();
            seen.push(format!("{cache} {size} {entries:?}"));
        }
        seen.push(format!("total {}", store.total_size().await.unwrap()));
        seen
    }

    const FULL: Counts = Counts {
        blobs: 2,
        entries: 3,
        state: 0,
        stats: 0,
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dump_round_trips_to_a_new_store() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from.redb");
        let to = dir.path().join("elsewhere/new.redb");
        populate(&from).await;
        let dump = dir.path().join("dump.jsonl");
        let counts = export_to(&backend("redb", &from), &Target::File(dump.clone())).unwrap();
        assert_eq!(counts, FULL);
        let counts = import_from(&backend("redb", &to), &Target::File(dump)).unwrap();
        assert_eq!(counts, FULL);
        let (before, after) = (observe(&from).await, observe(&to).await);
        assert_eq!(before, after);
        // The touch is in what was compared: 15 minutes is 900 s.
        assert!(
            before[2].contains("last_used: SystemTime { tv_sec: 900"),
            "the touch: {before:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_refuses_to_overwrite_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from.redb");
        let existing = dir.path().join("old.redb");
        populate(&from).await;
        populate(&existing).await;
        let dump = dir.path().join("dump.jsonl");
        export_to(&backend("redb", &from), &Target::File(dump.clone())).unwrap();
        let before = fs::read(&existing).unwrap();
        let error = import_from(&backend("redb", &existing), &Target::File(dump)).unwrap_err();
        assert!(error.to_string().contains("exists"), "{error}");
        assert_eq!(fs::read(&existing).unwrap(), before, "the store changed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_export_while_the_store_is_open_says_so_and_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.redb");
        let _running = open(&path).await;
        let dump = dir.path().join("dump.jsonl");
        let error = export_to(&backend("redb", &path), &Target::File(dump.clone())).unwrap_err();
        assert!(
            error.to_string().contains("open in another process"),
            "{error}"
        );
        assert!(!dump.exists(), "a failed export left its output behind");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_export_never_overwrites_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("from.redb");
        populate(&path).await;
        let dump = dir.path().join("dump.jsonl");
        fs::write(&dump, "precious").unwrap();
        let error = export_to(&backend("redb", &path), &Target::File(dump.clone())).unwrap_err();
        assert!(matches!(error, Error::File { .. }), "{error:?}");
        assert_eq!(fs::read_to_string(&dump).unwrap(), "precious");
    }

    #[test]
    fn another_backend_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("dump.jsonl");
        let sqlite = backend("sqlite", &dir.path().join("x"));
        let error = export_to(&sqlite, &Target::File(dump.clone())).unwrap_err();
        assert_eq!(
            error.to_string(),
            "export/import not implemented for sqlite"
        );
        assert!(!dump.exists());
        let error = import(&sqlite, io::empty()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "export/import not implemented for sqlite"
        );
    }

    /// Through the commands: redb exported to a file, imported into PostgreSQL (`type =
    /// "postgres"`), exported from it and imported into a new redb store, which then answers as
    /// the first did; the PostgreSQL store, now holding entries, refuses a second import. Needs a
    /// server, as `cachedaddy_meta_pg::testing` says.
    #[cfg(feature = "meta-pg")]
    #[test]
    fn a_dump_moves_from_redb_to_postgres_and_back() {
        use cachedaddy_meta_pg::testing::{Scratch, skip};

        if let Some(reason) = skip() {
            println!("skipped: {reason}");
            return;
        }
        let runtime = || tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from.redb");
        runtime().block_on(populate(&from));
        let scratch = Scratch::new();
        let pg = Backend {
            type_name: "postgres".to_owned(),
            settings: match toml::Value::try_from(scratch.connection()).unwrap() {
                toml::Value::Table(table) => table,
                other => panic!("{other:?}"),
            },
        };
        let first = dir.path().join("first.jsonl");
        assert_eq!(
            export_to(&backend("redb", &from), &Target::File(first.clone())).unwrap(),
            FULL
        );
        assert_eq!(
            import_from(&pg, &Target::File(first.clone())).unwrap(),
            FULL
        );
        let second = dir.path().join("second.jsonl");
        assert_eq!(export_to(&pg, &Target::File(second.clone())).unwrap(), FULL);
        assert_eq!(fs::read(&first).unwrap(), fs::read(&second).unwrap());
        let to = dir.path().join("to.redb");
        assert_eq!(
            import_from(&backend("redb", &to), &Target::File(second.clone())).unwrap(),
            FULL
        );
        let (before, after) =
            runtime().block_on(async { (observe(&from).await, observe(&to).await) });
        assert_eq!(before, after);
        let error = import_from(&pg, &Target::File(second)).unwrap_err();
        assert!(error.to_string().contains("exists"), "{error}");
    }
}
