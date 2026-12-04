//! The cache's paths, read back: what a request below the prefix asks for.
//!
//! | Path | What |
//! |---|---|
//! | `/providers/<host>/<ns>/<type>/index.json` | a provider's versions (mirror protocol) |
//! | `/providers/<host>/<ns>/<type>/<version>.json` | a version's packages (mirror protocol) |
//! | `/providers/<host>/<ns>/<type>/<version>/download/<os>/<arch>` | the registry's download document |
//! | `/providers/<host>/<ns>/<type>/<version>/terraform-provider-<type>_<version>_<os>_<arch>.zip` | a package |
//! | `/modules/<host>/<ns>/<name>/<system>/versions` | a module's versions (registry protocol) |
//! | `/modules/<host>/<ns>/<name>/<system>/<version>/download` | its download location |
//! | `/modules/<host>/<ns>/<name>/<system>/<version>/archive/<hash>/<file>` | an archive it names |

/// A provider: its registry's host, namespace and type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Provider {
    pub(crate) host: String,
    pub(crate) namespace: String,
    pub(crate) kind: String,
}

/// A module: its registry's host, namespace, name and target system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Module {
    pub(crate) host: String,
    pub(crate) namespace: String,
    pub(crate) name: String,
    pub(crate) system: String,
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    ProviderIndex(Provider),
    ProviderVersion(Provider, String),
    ProviderDownload {
        provider: Provider,
        version: String,
        os: String,
        arch: String,
    },
    ProviderPackage {
        provider: Provider,
        version: String,
        os: String,
        arch: String,
    },
    ModuleVersions(Module),
    ModuleDownload(Module, String),
    ModuleArchive {
        module: Module,
        version: String,
        hash: String,
        file: String,
    },
}

/// The platform whose download document names a version's checksum file: every provider in
/// both public registries publishes it.
pub(crate) const PROBE_OS: &str = "linux";
/// See [`PROBE_OS`].
pub(crate) const PROBE_ARCH: &str = "amd64";

/// Whether `name` may be a namespace, a provider type, a module name or a target system:
/// letters, digits, `-` and `_`.
fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether `version` may be a version: a digit first, then letters, digits, `.`, `-`, `+`.
pub(crate) fn version_ok(version: &str) -> bool {
    version.len() <= 128
        && version.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.+".contains(&b))
}

/// Whether `part` may be an operating system or an architecture: lowercase letters and digits.
pub(crate) fn platform_ok(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= 32
        && part
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Whether `hash` is an archive link's hash: 16 lowercase hex digits.
pub(crate) fn hash_ok(hash: &str) -> bool {
    hash.len() == 16 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `file` may be an archive link's last segment: visible, no `/`, `\`, `?` or `#`, not
/// `.` or `..`.
pub(crate) fn file_ok(file: &str) -> bool {
    !file.is_empty()
        && file.len() <= 255
        && file != "."
        && file != ".."
        && file
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"/\\?#".contains(&b))
}

/// A package's file name as the cache links it, the name registries give it.
pub(crate) fn package_file(kind: &str, version: &str, os: &str, arch: &str) -> String {
    format!("terraform-provider-{kind}_{version}_{os}_{arch}.zip")
}

impl Provider {
    /// The path below the cache's prefix of this provider's directory.
    pub(crate) fn path(&self) -> String {
        format!("/providers/{}/{}/{}", self.host, self.namespace, self.kind)
    }

    /// The stats group.
    pub(crate) fn group(&self) -> String {
        format!("{}/{}/{}", self.host, self.namespace, self.kind)
    }
}

impl Module {
    /// The path below the cache's prefix of this module's directory.
    pub(crate) fn path(&self) -> String {
        format!(
            "/modules/{}/{}/{}/{}",
            self.host, self.namespace, self.name, self.system
        )
    }

    /// The stats group.
    pub(crate) fn group(&self) -> String {
        format!(
            "{}/{}/{}/{}",
            self.host, self.namespace, self.name, self.system
        )
    }
}

impl Target {
    /// Reads a path below the cache's prefix; `None` for one the cache does not serve.
    /// `registry` says whether a host is a configured registry.
    pub(crate) fn parse(path: &str, registry: impl Fn(&str) -> bool) -> Option<Self> {
        let segments: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
        let (kind, host, rest) = match segments.as_slice() {
            [kind, host, rest @ ..] if registry(host) => (*kind, (*host).to_owned(), rest),
            _ => return None,
        };
        match kind {
            "providers" => Self::provider(host, rest),
            "modules" => Self::module(host, rest),
            _ => None,
        }
    }

    fn provider(host: String, rest: &[&str]) -> Option<Self> {
        let [namespace, kind, rest @ ..] = rest else {
            return None;
        };
        if !name_ok(namespace) || !name_ok(kind) {
            return None;
        }
        let provider = Provider {
            host,
            namespace: (*namespace).to_owned(),
            kind: (*kind).to_owned(),
        };
        match rest {
            ["index.json"] => Some(Self::ProviderIndex(provider)),
            [file] => {
                let version = file.strip_suffix(".json").filter(|v| version_ok(v))?;
                Some(Self::ProviderVersion(provider, version.to_owned()))
            }
            [version, "download", os, arch]
                if version_ok(version) && platform_ok(os) && platform_ok(arch) =>
            {
                Some(Self::ProviderDownload {
                    version: (*version).to_owned(),
                    os: (*os).to_owned(),
                    arch: (*arch).to_owned(),
                    provider,
                })
            }
            [version, file] if version_ok(version) => {
                let platform = file
                    .strip_prefix(&format!("terraform-provider-{}_{version}_", provider.kind))?
                    .strip_suffix(".zip")?;
                let (os, arch) = platform.split_once('_')?;
                (platform_ok(os) && platform_ok(arch)).then(|| Self::ProviderPackage {
                    version: (*version).to_owned(),
                    os: os.to_owned(),
                    arch: arch.to_owned(),
                    provider,
                })
            }
            _ => None,
        }
    }

    fn module(host: String, rest: &[&str]) -> Option<Self> {
        let [namespace, name, system, rest @ ..] = rest else {
            return None;
        };
        if !name_ok(namespace) || !name_ok(name) || !name_ok(system) {
            return None;
        }
        let module = Module {
            host,
            namespace: (*namespace).to_owned(),
            name: (*name).to_owned(),
            system: (*system).to_owned(),
        };
        match rest {
            ["versions"] => Some(Self::ModuleVersions(module)),
            [version, "download"] if version_ok(version) => {
                Some(Self::ModuleDownload(module, (*version).to_owned()))
            }
            [version, "archive", hash, file]
                if version_ok(version) && hash_ok(hash) && file_ok(file) =>
            {
                Some(Self::ModuleArchive {
                    module,
                    version: (*version).to_owned(),
                    hash: (*hash).to_owned(),
                    file: (*file).to_owned(),
                })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Module, Provider, Target};

    fn parse(path: &str) -> Option<Target> {
        Target::parse(path, |host| host == "registry.terraform.io")
    }

    fn aws() -> Provider {
        Provider {
            host: "registry.terraform.io".to_owned(),
            namespace: "hashicorp".to_owned(),
            kind: "aws".to_owned(),
        }
    }

    #[test]
    fn reads_every_path_back() {
        let root = "/providers/registry.terraform.io/hashicorp/aws";
        assert_eq!(
            parse(&format!("{root}/index.json")),
            Some(Target::ProviderIndex(aws()))
        );
        assert_eq!(
            parse(&format!("{root}/6.2.0.json")),
            Some(Target::ProviderVersion(aws(), "6.2.0".to_owned()))
        );
        assert_eq!(
            parse(&format!("{root}/6.2.0-beta1+x.json")),
            Some(Target::ProviderVersion(aws(), "6.2.0-beta1+x".to_owned()))
        );
        assert_eq!(
            parse(&format!("{root}/6.2.0/download/darwin/arm64")),
            Some(Target::ProviderDownload {
                provider: aws(),
                version: "6.2.0".to_owned(),
                os: "darwin".to_owned(),
                arch: "arm64".to_owned()
            })
        );
        assert_eq!(
            parse(&format!(
                "{root}/6.2.0/terraform-provider-aws_6.2.0_linux_amd64.zip"
            )),
            Some(Target::ProviderPackage {
                provider: aws(),
                version: "6.2.0".to_owned(),
                os: "linux".to_owned(),
                arch: "amd64".to_owned()
            })
        );
        let vpc = Module {
            host: "registry.terraform.io".to_owned(),
            namespace: "terraform-aws-modules".to_owned(),
            name: "vpc".to_owned(),
            system: "aws".to_owned(),
        };
        let root = "/modules/registry.terraform.io/terraform-aws-modules/vpc/aws";
        assert_eq!(
            parse(&format!("{root}/versions")),
            Some(Target::ModuleVersions(vpc.clone()))
        );
        assert_eq!(
            parse(&format!("{root}/6.0.1/download")),
            Some(Target::ModuleDownload(vpc.clone(), "6.0.1".to_owned()))
        );
        assert_eq!(
            parse(&format!(
                "{root}/6.0.1/archive/0123456789abcdef/v6.0.1.tar.gz"
            )),
            Some(Target::ModuleArchive {
                module: vpc,
                version: "6.0.1".to_owned(),
                hash: "0123456789abcdef".to_owned(),
                file: "v6.0.1.tar.gz".to_owned()
            })
        );
    }

    #[test]
    fn refuses_what_it_does_not_serve() {
        let root = "/providers/registry.terraform.io/hashicorp/aws";
        for path in [
            "/",
            "/providers",
            "/providers/registry.example.com/hashicorp/aws/index.json",
            "/providers/registry.terraform.io/hashicorp/index.json",
            "/providers/registry.terraform.io/hashi.corp/aws/index.json",
            "/providers/registry.terraform.io/hashicorp/aws/index.json/x",
            "/other/registry.terraform.io/hashicorp/aws/index.json",
            &format!("{root}/v6.2.0.json"),
            &format!("{root}/.json"),
            &format!("{root}/6.2.0/download/Linux/amd64"),
            &format!("{root}/6.2.0/download/linux"),
            &format!("{root}/6.2.0/terraform-provider-aws_6.2.1_linux_amd64.zip"),
            &format!("{root}/6.2.0/terraform-provider-null_6.2.0_linux_amd64.zip"),
            &format!("{root}/6.2.0/terraform-provider-aws_6.2.0_linux.zip"),
            &format!("{root}/6.2.0/terraform-provider-aws_6.2.0_linux_amd64.tar.gz"),
            "/modules/registry.terraform.io/a/b/versions",
            "/modules/registry.terraform.io/a/b/c/1.0.0/archive/0123456789ABCDEF/x.tgz",
            "/modules/registry.terraform.io/a/b/c/1.0.0/archive/0123/x.tgz",
            "/modules/registry.terraform.io/a/b/c/1.0.0/archive/0123456789abcdef/..",
            "/modules/registry.terraform.io/a/b/c/1.0.0/archive/0123456789abcdef/",
            "/modules/registry.terraform.io/a/b/c/x/download",
        ] {
            assert_eq!(parse(path), None, "{path}");
        }
    }
}
