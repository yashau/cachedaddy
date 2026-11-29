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

/// How long a project page is fresh (design.md, *Protocol modules*).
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

/// The settings as written: everything optional.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    upstream: Option<String>,
    file_hosts: Option<Vec<String>>,
    ttl: Option<HumanDuration>,
    project_list: Option<ProjectList>,
    project_list_ttl: Option<HumanDuration>,
    negative_ttl: Option<HumanDuration>,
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
    /// How long a project page is fresh before it is revalidated (default `10m`).
    pub ttl: HumanDuration,
    /// Whether the project list is cached or refused (default `cache`).
    pub project_list: ProjectList,
    /// How long the project list is fresh (default `1d`).
    pub project_list_ttl: HumanDuration,
    /// How long an upstream 404 or 410 is remembered (default `1m`); the cache's
    /// `fetch.negative_ttl` overrides it.
    pub negative_ttl: HumanDuration,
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
        Ok(Self {
            upstream,
            file_hosts,
            ttl: written.ttl.unwrap_or(HumanDuration(DEFAULT_TTL)),
            project_list: written.project_list.unwrap_or_default(),
            project_list_ttl: written
                .project_list_ttl
                .unwrap_or(HumanDuration(DEFAULT_PROJECT_LIST_TTL)),
            negative_ttl: written
                .negative_ttl
                .unwrap_or(HumanDuration(DEFAULT_NEGATIVE_TTL)),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cachedaddy_api::HumanDuration;

    use super::{ProjectList, PypiConfig};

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
        assert_eq!(config, PypiConfig::default());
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
            "upstream = 'https://pypi.nvidia.com'\nfile_hosts = ['a.example.org']\nttl = '5m'\nproject_list = 'refuse'\nproject_list_ttl = '2h'\nnegative_ttl = '30s'",
        )
        .unwrap();
        let printed = toml::to_string(&config).unwrap();
        assert_eq!(parse(&printed).unwrap(), config, "{printed}");
        let printed = toml::to_string(&PypiConfig::default()).unwrap();
        assert_eq!(parse(&printed).unwrap(), PypiConfig::default(), "{printed}");
    }
}
