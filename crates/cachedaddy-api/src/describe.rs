//! How a cache is used, as a protocol tells it: the documents a deployment serves about itself
//! (`/llms.txt`, `/openapi.json`, `/openapi`) are assembled by the core from these.

use crate::Method;

/// Where clients reach one cache: the scheme, the authority and the path prefix they use, as the
/// core works out `base_url` for a request (the docs, *A request, end to end*). One per alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientBase {
    scheme: String,
    authority: String,
    prefix: String,
}

impl ClientBase {
    /// A cache reached at `scheme://authority` under `prefix` (`/` for the root, else a path
    /// without a trailing `/`).
    #[must_use]
    pub fn new(scheme: &str, authority: &str, prefix: &str) -> Self {
        let prefix = prefix.trim_end_matches('/');
        Self {
            scheme: scheme.to_owned(),
            authority: authority.to_owned(),
            prefix: prefix.to_owned(),
        }
    }

    /// The cache's URL without a trailing `/`: `https://cache.example.org/npm`, or
    /// `https://cache.example.org` for a cache at the root.
    #[must_use]
    pub fn url(&self) -> String {
        format!("{}://{}{}", self.scheme, self.authority, self.prefix)
    }

    /// `http` or `https`.
    #[must_use]
    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    /// The host, and the port when it is not the scheme's default: `cache.example.org:8443`.
    #[must_use]
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// The host alone, without a port: `cache.example.org`, `[2001:db8::1]`, as clients that
    /// match credentials by host name alone name it (curl's, pip's and uv's `.netrc`).
    #[must_use]
    pub fn host(&self) -> &str {
        match self.authority.rsplit_once(':') {
            Some((host, port))
                if port.bytes().all(|b| b.is_ascii_digit())
                    && (!host.contains(':') || host.ends_with(']')) =>
            {
                host
            }
            _ => &self.authority,
        }
    }

    /// The authority and the prefix, without the scheme: `cache.example.org/npm`, as clients
    /// that match credentials by host and path name it (apt's `auth.conf`).
    #[must_use]
    pub fn host_path(&self) -> String {
        format!("{}{}", self.authority, self.prefix)
    }

    /// The path prefix: empty for a cache at the root, else `/npm`.
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }
}

/// How clients use one cache: what it is, each client's setting, and the paths it answers.
///
/// Wording follows the project's documentation (README.md and the pages under
/// docs/src/content/docs), which stays the source of truth: the binary's tests check that every setting, given the documentation's own
/// example URL, reads there as it does here.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Description {
    /// What the cache is, in a few words and without an article: `npm registry`.
    pub title: String,
    /// The documentation's page on the ecosystem, as its path under docs/src/content/docs without
    /// the extension: `ecosystems/npm`, `actions-cache/overview`.
    pub reference: &'static str,
    /// Each client's setting to use the cache, its URL filled in.
    pub clients: Vec<ClientSetting>,
    /// Each client's setting to send a credential, for a cache with client authentication:
    /// `ci` stands for the user name and `$TOKEN` for the token or password. Empty when the
    /// ecosystem's clients send credentials in some way not worth spelling out.
    pub credentials: Vec<ClientSetting>,
    /// The paths the cache answers below its prefix, in summary.
    pub paths: Vec<ApiPath>,
}

/// One client's setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSetting {
    /// The client or clients: `npm`, `pip`, `dockerd`.
    pub client: String,
    /// Where it goes, if it is a file's content: `.npmrc`, `/etc/docker/daemon.json`.
    pub file: Option<String>,
    /// The setting, as typed: a command, an environment variable or a file's lines.
    pub setting: String,
}

impl ClientSetting {
    /// A setting typed as it is: a command or an environment variable.
    #[must_use]
    pub fn new(client: impl Into<String>, setting: impl Into<String>) -> Self {
        Self {
            client: client.into(),
            file: None,
            setting: setting.into(),
        }
    }

    /// A setting written in `file`.
    #[must_use]
    pub fn in_file(
        client: impl Into<String>,
        file: impl Into<String>,
        setting: impl Into<String>,
    ) -> Self {
        Self {
            client: client.into(),
            file: Some(file.into()),
            setting: setting.into(),
        }
    }
}

/// A path a cache answers, below its prefix, in `OpenAPI`'s path template form: `/{package}`,
/// `/-/v1/search`. A `{name}` stands for one or more segments as the summary says (a Go module
/// path has slashes); every other character is literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiPath {
    /// The path template, starting with `/`.
    pub path: String,
    /// The methods it answers.
    pub methods: &'static [Method],
    /// What it is, in a sentence.
    pub summary: String,
}

impl ApiPath {
    /// A path answered to `GET` and `HEAD`.
    #[must_use]
    pub fn read(path: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            methods: &[Method::Get, Method::Head],
            summary: summary.into(),
        }
    }

    /// A path answered to `methods`.
    #[must_use]
    pub fn with(
        path: impl Into<String>,
        methods: &'static [Method],
        summary: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            methods,
            summary: summary.into(),
        }
    }

    /// The `{name}` parameters of its path, in order.
    #[must_use]
    pub fn parameters(&self) -> Vec<&str> {
        let mut names = Vec::new();
        let mut rest = self.path.as_str();
        while let Some(start) = rest.find('{') {
            let Some(end) = rest[start..].find('}') else {
                break;
            };
            names.push(&rest[start + 1..start + end]);
            rest = &rest[start + end + 1..];
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_base_names_the_cache_as_clients_do() {
        let base = ClientBase::new("https", "cache.example.org:8443", "/npm");
        assert_eq!(base.url(), "https://cache.example.org:8443/npm");
        assert_eq!(base.host_path(), "cache.example.org:8443/npm");
        assert_eq!(base.host(), "cache.example.org");
        assert_eq!(
            ClientBase::new("https", "[2001:db8::1]:8443", "/").host(),
            "[2001:db8::1]"
        );
        assert_eq!(
            ClientBase::new("https", "[2001:db8::1]", "/").host(),
            "[2001:db8::1]"
        );
        let root = ClientBase::new("http", "cache.example.org", "/");
        assert_eq!(root.url(), "http://cache.example.org");
        assert_eq!(root.prefix(), "");
    }

    #[test]
    fn a_path_lists_its_parameters() {
        let path = ApiPath::read("/{package}/-/{file}", "a tarball");
        assert_eq!(path.parameters(), ["package", "file"]);
        assert_eq!(
            ApiPath::read("/-/v1/search", "").parameters(),
            Vec::<&str>::new()
        );
    }
}
