//! The settings of a `pypi` cache, and their resolution: defaults filled in, so `check-config`
//! prints exactly what runs.

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

use crate::url::Url;

/// The index a cache fronts when it names none.
pub const DEFAULT_UPSTREAM: &str = "https://pypi.org/simple";

/// Where pypi.org's project pages link their files.
pub const PYPI_FILE_HOST: &str = "files.pythonhosted.org";

/// Where the cache serves the simple API when the settings name nowhere else.
pub const DEFAULT_INDEX_PATH: &str = "/simple";

/// How long a project page is fresh (the docs, *Protocol modules*).
pub const DEFAULT_TTL: Duration = Duration::from_mins(10);

/// How long the project list is fresh: it is tens of megabytes and no installer reads it.
pub const DEFAULT_PROJECT_LIST_TTL: Duration = Duration::from_hours(24);

/// How long an upstream 404 or 410 is remembered: a project missing from one index is asked of
/// every index a client names.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_mins(1);

/// What the cache does with the project list (`/simple/`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProjectList {
    /// Cached for `project_list_ttl`, its links rewritten to the cache.
    #[default]
    Cache,
    /// Answered 404 without asking upstream.
    Refuse,
}

/// An old proxy's file URL shape that the cache also answers, below each of `index_paths`
/// (`legacy_files`): a migration aid for lockfiles that recorded another proxy's file URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LegacyFiles {
    /// `<index path>/<project>/<filename>`: the project named in the path.
    Project,
    /// `<index path>/<filename>`: the project read out of the filename.
    Flat,
}

/// The settings as written: everything optional.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: Option<String>,
    file_hosts: Option<Vec<String>>,
    index_paths: Option<Vec<String>>,
    ttl: Option<HumanDuration>,
    project_list: Option<ProjectList>,
    project_list_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
    legacy_files: Option<Vec<LegacyFiles>>,
}

/// A `pypi` cache's settings, resolved. Reading the printed form back gives the same settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Written")]
pub struct PypiConfig {
    /// The index's root, the URL a client would give as its index URL, without a trailing `/`
    /// (default `https://pypi.org/simple`). A project's page is `<upstream>/<name>/`.
    pub upstream: String,
    /// Hosts, besides the index's own origin, whose files the cache fetches when a page links
    /// them, over HTTPS. Exact names, lowercase, with an optional port. Default:
    /// `files.pythonhosted.org` for pypi.org, none for any other index. A link to any other host
    /// is left pointing at that host.
    pub file_hosts: Vec<String>,
    /// The paths, below the cache's prefix, that each serve the whole simple API: the project
    /// list at `<path>/`, project pages at `<path>/<name>/` (default `["/simple"]`). Each is
    /// absolute, kept without a trailing `/`, and outside `/files`. A project page is one entry
    /// whichever path asked for it; the project list, whose links name the path, is one per path.
    pub index_paths: Vec<String>,
    /// How long a project page is fresh before it is revalidated (default `10m`).
    pub ttl: HumanDuration,
    /// Whether the project list is cached or refused (default `cache`).
    pub project_list: ProjectList,
    /// How long the project list is fresh (default `1d`).
    pub project_list_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
    /// The old file URL shapes answered below each index path, besides the cache's own `/files/`
    /// URLs (default none): `project` (`<path>/<project>/<filename>`) and `flat`
    /// (`<path>/<filename>`). Such a request is served the file of that name the project's page
    /// links, as its `/files/` URL would be: the same entry, verified against the same digest.
    pub legacy_files: Vec<LegacyFiles>,
}

impl PypiConfig {
    /// The index root, parsed. Checked when the settings were read.
    pub(crate) fn index(&self) -> Url {
        Url::parse(&format!("{}/", self.upstream)).expect("the upstream was checked")
    }
}

impl Default for PypiConfig {
    fn default() -> Self {
        Self::try_from(Written::default()).expect("the defaults are valid")
    }
}

/// Checks an index root URL: `http` or `https`, a host, a path; no query, fragment or
/// credentials. Kept without a trailing `/`.
fn upstream(text: &str) -> Result<String, String> {
    let fail = |why: &str| Err(format!("upstream {text:?}: {why}"));
    if text.contains(['?', '#']) {
        return fail("must not have a query or fragment");
    }
    if text.contains('@') {
        return fail("must not hold credentials; put them in fetch.headers");
    }
    let Some(url) = Url::parse(text) else {
        return fail("must be an http:// or https:// URL with a host");
    };
    Ok(url.as_string().trim_end_matches('/').to_owned())
}

/// Checks a file host: a lowercase DNS name with an optional port, nothing else.
fn file_host(text: &str) -> Result<String, String> {
    let (host, port) = text.split_once(':').unwrap_or((text, ""));
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    let port_ok = text.find(':').is_none()
        || (!port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit()));
    if host.len() <= 253 && host.split('.').all(label_ok) && port_ok {
        Ok(text.to_owned())
    } else {
        Err(format!(
            "file_hosts: {text:?} is not a host name (lowercase, an optional :port, no scheme or path)"
        ))
    }
}

/// Checks the index paths: at least one, each absolute and of plain segments, kept without a
/// trailing `/`; none repeated, inside another, or covering the files' `/files`.
fn index_paths(paths: &[String]) -> Result<Vec<String>, String> {
    if paths.is_empty() {
        return Err("index_paths: must name at least one path, such as \"/simple\"".to_owned());
    }
    // Whether `inner` is `outer` or below it, by whole segments.
    let inside = |outer: &str, inner: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
    };
    let segment_ok = |segment: &str| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+".contains(&b))
    };
    let mut checked: Vec<String> = Vec::with_capacity(paths.len());
    for text in paths {
        let fail = |why: &str| Err(format!("index_paths: {text:?} {why}"));
        let Some(rest) = text.strip_prefix('/') else {
            return fail("must start with /");
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if !rest.split('/').all(segment_ok) {
            return fail("must be a path of plain segments (letters, digits, -._~+), not / alone");
        }
        let path = format!("/{rest}");
        if inside("/files", &path) {
            return fail("collides with the cache's /files");
        }
        if let Some(other) = checked
            .iter()
            .find(|other| inside(other, &path) || inside(&path, other))
        {
            return if *other == path {
                fail("is listed twice")
            } else {
                fail(&format!("overlaps {other:?}"))
            };
        }
        checked.push(path);
    }
    Ok(checked)
}

impl TryFrom<Written> for PypiConfig {
    type Error = String;

    fn try_from(written: Written) -> Result<Self, String> {
        let upstream = upstream(written.upstream.as_deref().unwrap_or(DEFAULT_UPSTREAM))?;
        let file_hosts = match written.file_hosts {
            Some(hosts) => hosts
                .iter()
                .map(|host| file_host(host))
                .collect::<Result<_, _>>()?,
            None if Url::parse(&upstream).is_some_and(|url| url.authority == "pypi.org") => {
                vec![PYPI_FILE_HOST.to_owned()]
            }
            None => Vec::new(),
        };
        let index_paths = match written.index_paths {
            Some(paths) => index_paths(&paths)?,
            None => vec![DEFAULT_INDEX_PATH.to_owned()],
        };
        let mut legacy_files = written.legacy_files.unwrap_or_default();
        let listed = legacy_files.len();
        legacy_files.sort_unstable();
        legacy_files.dedup();
        if legacy_files.len() != listed {
            return Err("legacy_files: a shape is listed twice".to_owned());
        }
        Ok(Self {
            upstream,
            file_hosts,
            index_paths,
            ttl: written.ttl.unwrap_or(HumanDuration(DEFAULT_TTL)),
            project_list: written.project_list.unwrap_or_default(),
            project_list_ttl: written
                .project_list_ttl
                .unwrap_or(HumanDuration(DEFAULT_PROJECT_LIST_TTL)),
            negative_ttl: written
                .negative_ttl
                .unwrap_or(HumanDuration(DEFAULT_NEGATIVE_TTL)),
            legacy_files,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::{LegacyFiles, ProjectList, PypiConfig};

    fn parse(text: &str) -> Result<PypiConfig, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn the_empty_config_is_pypi() {
        let config = parse("").unwrap();
        assert_eq!(config.upstream, "https://pypi.org/simple");
        assert_eq!(config.file_hosts, ["files.pythonhosted.org"]);
        assert_eq!(config.ttl, HumanDuration(Duration::from_mins(10)));
        assert_eq!(config.project_list, ProjectList::Cache);
        assert_eq!(
            config.project_list_ttl,
            HumanDuration(Duration::from_hours(24))
        );
        assert_eq!(config.negative_ttl, HumanDuration(Duration::from_mins(1)));
        assert_eq!(config.index_paths, ["/simple"]);
        assert_eq!(config.legacy_files, []);
        assert_eq!(config, PypiConfig::default());
    }

    #[test]
    fn index_paths_are_kept_without_a_trailing_slash() {
        let config = parse("index_paths = ['/simple/', '/index', '/root/pypi/+simple']").unwrap();
        assert_eq!(
            config.index_paths,
            ["/simple", "/index", "/root/pypi/+simple"]
        );
    }

    #[test]
    fn bad_index_paths_are_refused_by_name() {
        for (text, why) in [
            ("index_paths = []", "at least one"),
            ("index_paths = ['simple']", "must start with /"),
            ("index_paths = ['/']", "plain segments"),
            ("index_paths = ['//simple']", "plain segments"),
            ("index_paths = ['/a/../simple']", "plain segments"),
            ("index_paths = ['/simple?x']", "plain segments"),
            ("index_paths = ['/simple', '/simple/']", "listed twice"),
            (
                "index_paths = ['/simple', '/simple/x']",
                "overlaps \"/simple\"",
            ),
            ("index_paths = ['/a/b', '/a']", "overlaps \"/a/b\""),
            ("index_paths = ['/files']", "/files"),
            ("index_paths = ['/files/simple']", "/files"),
        ] {
            let error = parse(text).expect_err(text);
            assert!(
                error.contains("index_paths") && error.contains(why),
                "{text}: {error}"
            );
        }
        // A name that only starts like `/files` is a path of its own.
        assert_eq!(
            parse("index_paths = ['/filesx']").unwrap().index_paths,
            ["/filesx"]
        );
    }

    #[test]
    fn legacy_file_shapes_are_named_once_each() {
        assert_eq!(
            parse("legacy_files = ['flat', 'project']")
                .unwrap()
                .legacy_files,
            [LegacyFiles::Project, LegacyFiles::Flat]
        );
        assert_eq!(
            parse("legacy_files = ['flat']").unwrap().legacy_files,
            [LegacyFiles::Flat]
        );
        let error = parse("legacy_files = ['project', 'project']").unwrap_err();
        assert!(
            error.contains("legacy_files: a shape is listed twice"),
            "{error}"
        );
        assert!(parse("legacy_files = ['nested']").is_err());
        assert!(parse("legacy_files = 'project'").is_err());
    }

    #[test]
    fn another_index_gets_no_file_hosts_unless_it_names_them() {
        let config = parse("upstream = 'https://download.pytorch.org/whl/cpu/'").unwrap();
        assert_eq!(config.upstream, "https://download.pytorch.org/whl/cpu");
        assert_eq!(config.file_hosts, Vec::<String>::new());
        let config = parse(
            "upstream = 'http://devpi.example.org:3141/root/pypi/+simple'\nfile_hosts = ['download-r2.pytorch.org', 'h.example.org:8443']",
        )
        .unwrap();
        assert_eq!(
            config.upstream,
            "http://devpi.example.org:3141/root/pypi/+simple"
        );
        assert_eq!(
            config.file_hosts,
            ["download-r2.pytorch.org", "h.example.org:8443"]
        );
    }

    #[test]
    fn bad_settings_are_refused() {
        for text in [
            "upstream = 'pypi.org/simple'",
            "upstream = 'ftp://pypi.org/simple'",
            "upstream = 'https://u:p@pypi.org/simple'",
            "upstream = 'https://pypi.org/simple?x=1'",
            "file_hosts = ['https://files.example.org']",
            "file_hosts = ['Files.example.org']",
            "file_hosts = ['files.example.org/x']",
            "file_hosts = ['*.example.org']",
            "file_hosts = ['h.example.org:']",
            "project_list = 'proxy'",
            "ttl = '10'",
            "paths = ['/**']",
        ] {
            assert!(parse(text).is_err(), "{text:?} was accepted");
        }
    }

    #[test]
    fn the_printed_form_reads_back_the_same() {
        let config = parse(
            "upstream = 'https://pypi.nvidia.com'\nfile_hosts = ['a.example.org']\nindex_paths = ['/simple', '/index']\nttl = '5m'\nproject_list = 'refuse'\nproject_list_ttl = '2h'\nnegative_ttl = '30s'\nlegacy_files = ['project', 'flat']",
        )
        .unwrap();
        let printed = toml::to_string(&config).unwrap();
        assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        let printed = toml::to_string(&PypiConfig::default()).unwrap();
        assert_eq!(parse(&printed).unwrap(), PypiConfig::default(), "{printed}");
    }
}
