//! `cachedaddy meta export` and `cachedaddy meta import`: the portable metadata dump (R49),
//! offline, with the server stopped.
//!
//! The commands are generic over the `[metadata]` backend, but the dump is implemented by redb
//! alone today: any other `type` is refused with "export/import not implemented for <type>". The
//! `MetadataStore` trait is not extended for it; a backend's dump lives beside its store (the
//! dump format is the same for all), and the match in `store_path` gains an arm when the next
//! one has it.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use cachedaddy::config::Backend;

/// What a dump held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub blobs: u64,
    pub entries: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("export/import not implemented for {0}")]
    NotImplemented(String),
    // Only the redb backend parses settings today, so the variant exists with it.
    #[cfg(feature = "meta-redb")]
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

/// The path of the store a `[metadata]` section names, if its backend can dump.
fn store_path(backend: &Backend) -> Result<PathBuf, Error> {
    match backend.type_name.as_str() {
        #[cfg(feature = "meta-redb")]
        "redb" => {
            let config: cachedaddy_meta_redb::Config = backend
                .settings
                .clone()
                .try_into()
                .map_err(|error: toml::de::Error| Error::Settings(error.to_string()))?;
            Ok(config.path)
        }
        other => Err(Error::NotImplemented(other.to_owned())),
    }
}

/// Writes the store as a dump to `out`. Blocking.
pub fn export(backend: &Backend, out: impl Write) -> Result<Counts, Error> {
    let path = store_path(backend)?;
    dump(&path, out)
}

#[cfg(feature = "meta-redb")]
fn dump(path: &Path, out: impl Write) -> Result<Counts, Error> {
    let counts = cachedaddy_meta_redb::export(path, out)?;
    Ok(Counts {
        blobs: counts.blobs,
        entries: counts.entries,
    })
}

#[cfg(not(feature = "meta-redb"))]
fn dump(_: &Path, _: impl Write) -> Result<Counts, Error> {
    unreachable!("store_path only returns a path for a compiled-in backend")
}

/// Reads a dump into a new store; an existing one is never overwritten. Blocking.
pub fn import(backend: &Backend, input: impl BufRead) -> Result<Counts, Error> {
    let path = store_path(backend)?;
    load(input, &path)
}

#[cfg(feature = "meta-redb")]
fn load(input: impl BufRead, path: &Path) -> Result<Counts, Error> {
    let counts = cachedaddy_meta_redb::import(input, path)?;
    Ok(Counts {
        blobs: counts.blobs,
        entries: counts.entries,
    })
}

#[cfg(not(feature = "meta-redb"))]
fn load(_: impl BufRead, _: &Path) -> Result<Counts, Error> {
    unreachable!("store_path only returns a path for a compiled-in backend")
}

/// Exports to a file or standard output. A file is made new (an existing one is never
/// overwritten) and removed again if the export fails, so a dump on disk is a whole one.
pub fn export_to(backend: &Backend, target: &Target) -> Result<Counts, Error> {
    // Refuse before touching the output: an unsupported backend leaves no empty file.
    store_path(backend)?;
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
    store_path(backend)?;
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
        let postgres = backend("postgres", &dir.path().join("x"));
        let error = export_to(&postgres, &Target::File(dump.clone())).unwrap_err();
        assert_eq!(
            error.to_string(),
            "export/import not implemented for postgres"
        );
        assert!(!dump.exists());
        let error = import(&postgres, io::empty()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "export/import not implemented for postgres"
        );
    }
}
