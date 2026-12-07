//! `cachedaddy meta export` and `cachedaddy meta import`: the portable metadata dump (R49).
//!
//! The commands are generic over the `[metadata]` backend: each backend crate provides `export`
//! and `import` beside its store (the dump format, `cachedaddy_api::dump`, is the same for all),
//! and [`Store`] dispatches on `type`; the `MetadataStore` trait does not carry the dump. A
//! backend without one is refused with "export/import not implemented for <type>". redb's are
//! offline (a running server holds the file's lock); PostgreSQL's export reads one snapshot, so it
//! may run beside servers, and its import needs a store that holds nothing.
//!
//! The store is opened from `[metadata]` as written ([`MetadataSection`]), with its secrets (a
//! password, a `url`, either from a `_file`), as `serve` opens it: the loaded configuration's
//! settings have them redacted.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use cachedaddy::config::MetadataSection;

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

impl Store {
    fn of(section: &MetadataSection) -> Result<Self, Error> {
        match section.type_name() {
            #[cfg(feature = "meta-redb")]
            "redb" => Ok(Self::Redb(
                section
                    .settings::<cachedaddy_meta_redb::Config>()
                    .map_err(Error::Settings)?
                    .path,
            )),
            #[cfg(feature = "meta-pg")]
            "postgres" => Ok(Self::Postgres(Box::new(
                section.settings().map_err(Error::Settings)?,
            ))),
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
pub fn export(section: &MetadataSection, out: impl Write) -> Result<Counts, Error> {
    Store::of(section)?.export(out)
}

/// Reads a dump into a new store; an existing one is never overwritten. Blocking.
pub fn import(section: &MetadataSection, input: impl BufRead) -> Result<Counts, Error> {
    Store::of(section)?.import(input)
}

/// Exports to a file or standard output. A file is made new (an existing one is never
/// overwritten), readable and writable by its owner alone (mode 0600 on Unix, whatever the umask:
/// the dump holds the ACME keys), and removed again if the export fails, so a dump on disk is a
/// whole one.
pub fn export_to(section: &MetadataSection, target: &Target) -> Result<Counts, Error> {
    // Refuse before touching the output: an unsupported backend leaves no empty file.
    Store::of(section)?;
    match target {
        Target::Stdio => {
            let mut stdout = io::stdout().lock();
            let counts = export(section, &mut stdout)?;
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
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(path).map_err(file_error)?;
            let result = export(section, &mut file)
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
pub fn import_from(section: &MetadataSection, target: &Target) -> Result<Counts, Error> {
    Store::of(section)?;
    match target {
        Target::Stdio => import(section, io::stdin().lock()),
        Target::File(path) => {
            let file = File::open(path).map_err(|source| Error::File {
                path: path.clone(),
                source,
            })?;
            import(section, BufReader::new(file))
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

    fn backend(type_name: &str, path: &Path) -> MetadataSection {
        let section = format!("type = {type_name:?}\npath = {:?}", path.to_str().unwrap());
        MetadataSection::new(section.parse().unwrap())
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

    /// It holds the ACME keys: no one but its owner reads it, under the usual umask (022) too.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dump_file_is_its_owners_alone() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from.redb");
        populate(&from).await;
        let dump = dir.path().join("dump.jsonl");
        export_to(&backend("redb", &from), &Target::File(dump.clone())).unwrap();
        let mode = fs::metadata(&dump).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the dump's mode is {mode:04o}");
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

    /// `[metadata]` as `cachedaddy meta` reads it: from a configuration file, loaded, whose
    /// `[metadata]` is `metadata`.
    #[cfg(all(feature = "meta-pg", feature = "blob-fs", unix))]
    fn loaded(dir: &Path, metadata: &str) -> MetadataSection {
        let mut config = toml::Table::new();
        let blob = format!(
            "type = \"fs\"\npath = {:?}",
            dir.join("blobs").to_str().unwrap()
        );
        config.insert(
            "blob".to_owned(),
            blob.parse::<toml::Table>().unwrap().into(),
        );
        config.insert(
            "metadata".to_owned(),
            metadata.parse::<toml::Table>().unwrap().into(),
        );
        let path = dir.join("config.toml");
        fs::write(&path, config.to_string()).unwrap();
        let registry = cachedaddy::registry::Registry::compiled_in();
        cachedaddy::config::load(&path, std::iter::empty(), &registry)
            .unwrap()
            .plugins
            .metadata_section
    }

    /// A file holding `secret`, readable by its owner alone (as a secret file must be).
    #[cfg(all(feature = "meta-pg", feature = "blob-fs", unix))]
    fn secret_file(path: &Path, secret: &str) {
        use std::os::unix::fs::PermissionsExt as _;

        fs::write(path, format!("{secret}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// PostgreSQL is opened with the configuration's secrets, a password from a file and a `url`
    /// alike, not the redacted ones the loaded configuration shows.
    #[cfg(all(feature = "meta-pg", feature = "blob-fs", unix))]
    #[test]
    fn postgres_is_opened_with_the_configurations_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let password = dir.path().join("password");
        secret_file(&password, "s3cret");
        let section = loaded(
            dir.path(),
            &format!(
                "type = \"postgres\"\nhost = \"db.example.org\"\npassword_file = {:?}",
                password.to_str().unwrap()
            ),
        );
        let Ok(Store::Postgres(config)) = Store::of(&section) else {
            panic!("not opened as PostgreSQL");
        };
        assert_eq!(
            config.password.as_ref().map(cachedaddy_api::Secret::expose),
            Some("s3cret")
        );
        let url = "postgres://cachedaddy:s3cret@db.example.org/cache";
        let dir = tempfile::tempdir().unwrap();
        let section = loaded(dir.path(), &format!("type = \"postgres\"\nurl = {url:?}"));
        let Ok(Store::Postgres(config)) = Store::of(&section) else {
            panic!("not opened as PostgreSQL");
        };
        assert_eq!(
            config.url.as_ref().map(cachedaddy_api::Secret::expose),
            Some(url)
        );
    }

    /// Through the commands: redb exported to a file, imported into PostgreSQL (`type =
    /// "postgres"`, loaded from a configuration file with the password in a `password_file`
    /// where the environment gives one), exported from it and imported into a new redb store,
    /// which then answers as the first did; the PostgreSQL store, now holding entries, refuses a
    /// second import. Needs a server, as `cachedaddy_meta_pg::testing` says.
    #[cfg(all(feature = "meta-pg", feature = "blob-fs", unix))]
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
        let toml::Value::Table(mut settings) = toml::Value::try_from(scratch.connection()).unwrap()
        else {
            panic!("the connection is not a table");
        };
        settings.insert("type".to_owned(), "postgres".into());
        // A wrong password fails the login even where the environment holds the right one.
        if let Ok(password) = std::env::var("PGPASSWORD") {
            let file = dir.path().join("pg-password");
            secret_file(&file, &password);
            settings.insert("password_file".to_owned(), file.to_str().unwrap().into());
        }
        let pg = loaded(dir.path(), &settings.to_string());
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
