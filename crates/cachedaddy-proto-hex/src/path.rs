//! The paths a Hex repository answers (hexpm/specifications: *Endpoints*, *Registry v2*,
//! *Registry signing keys*), and the `/installs/` paths of Hex's builds host.

use cachedaddy_api::{Error, Result};

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target<'a> {
    /// `/names`: every public package's name, signed.
    Names,
    /// `/versions`: every public package's versions, signed.
    Versions,
    /// `/packages/<name>`: one package's releases with their dependencies and checksums,
    /// signed.
    Package(&'a str),
    /// `/tarballs/<name>-<version>.tar`: a release's tarball.
    Tarball(Release<'a>),
    /// `/docs/<name>-<version>.tar.gz`: a release's documentation.
    Docs(Release<'a>),
    /// `/public_key`: the key a repository signed with before root keys.
    PublicKey,
    /// `/keys/intermediate` and `/keys/signing`: the signed key lists.
    Keys,
    /// `/installs/<file>`: a list of Hex or rebar3 builds (`hex.csv`, `rebar.csv`,
    /// `hex-1.x.csv`) or any other file at the top of the builds host.
    InstallsList,
    /// `/installs/<elixir>/<tool>-<version>-otp-<otp>[.ez]`: one build of Hex or rebar3.
    Build(Build<'a>),
    /// Any other file below `/installs/<elixir>/`: one that no version names, which may change.
    InstallsOther,
}

/// A release's file: the package and the version, as the client spelled them in the path
/// (`+` may be `%2B`), and the version decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release<'a> {
    /// The package.
    pub name: &'a str,
    /// The version, decoded (`1.0.0+build`).
    pub version: String,
}

/// One build of Hex or rebar3, listed with its SHA-512 in `/installs/<list>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Build<'a> {
    /// The list that names it: `/installs/hex.csv` or `/installs/rebar.csv`.
    pub list: &'static str,
    /// The Elixir version it was built for, the directory.
    pub elixir: &'a str,
    /// Its own version.
    pub version: &'a str,
    /// The OTP release it was built for.
    pub otp: &'a str,
}

/// Whether `name` is a package name: Hex.pm's own pattern is `[a-z][a-z0-9_]*`; any ASCII letter,
/// digit or `_` is taken, so a repository of another server is served too. Never `-`, which
/// ends the name in a file name.
fn package(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether `version` is a version: a semantic version's characters (digits, letters, `.`, `-`,
/// and `+` before build metadata), starting with a digit.
fn version(version: &str) -> bool {
    version.len() <= 255
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// Whether `segment` is one path segment of the builds host: letters, digits, `.`, `-`, `_`;
/// never `.` or `..`.
fn segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 255
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// `<name>-<version>` split at its first `-` (a name has none), the version's `%2B` decoded:
/// Hex's own client (`hex_core`) percent-encodes every path segment, Mix's tarball URL keeps `+`.
fn release(file: &str) -> Option<Release<'_>> {
    let (name, encoded) = file.split_once('-')?;
    let decoded = encoded.replace("%2B", "+").replace("%2b", "+");
    (package(name) && version(&decoded)).then_some(Release {
        name,
        version: decoded,
    })
}

/// A build's file name: `hex-<version>-otp-<otp>.ez` or `rebar3-<version>-otp-<otp>`.
fn build<'a>(elixir: &'a str, file: &'a str) -> Option<Build<'a>> {
    let (list, rest) = if let Some(rest) = file
        .strip_prefix("hex-")
        .and_then(|rest| rest.strip_suffix(".ez"))
    {
        ("/installs/hex.csv", rest)
    } else {
        ("/installs/rebar.csv", file.strip_prefix("rebar3-")?)
    };
    let (version, otp) = rest.rsplit_once("-otp-")?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    (version.starts_with(|c: char| c.is_ascii_digit()) && digits(otp)).then_some(Build {
        list,
        elixir,
        version,
        otp,
    })
}

fn found(target: Option<Target<'_>>) -> Result<Target<'_>> {
    target.ok_or(Error::NotFound)
}

/// The target of a path below the cache's prefix.
///
/// # Errors
///
/// [`Error::NotFound`] for anything a Hex repository does not serve here, organization
/// repositories (`/repos/<organization>/...`) among them: they are private, and client
/// credentials never go upstream.
pub(crate) fn target(path: &str) -> Result<Target<'_>> {
    match path {
        "/names" => return Ok(Target::Names),
        "/versions" => return Ok(Target::Versions),
        "/public_key" => return Ok(Target::PublicKey),
        "/keys/intermediate" | "/keys/signing" => return Ok(Target::Keys),
        _ => {}
    }
    if let Some(name) = path.strip_prefix("/packages/") {
        return found(package(name).then_some(Target::Package(name)));
    }
    if let Some(file) = path.strip_prefix("/tarballs/") {
        return found(
            file.strip_suffix(".tar")
                .and_then(release)
                .map(Target::Tarball),
        );
    }
    if let Some(file) = path.strip_prefix("/docs/") {
        return found(
            file.strip_suffix(".tar.gz")
                .and_then(release)
                .map(Target::Docs),
        );
    }
    let Some(rest) = path.strip_prefix("/installs/") else {
        return Err(Error::NotFound);
    };
    found(match rest.split('/').collect::<Vec<_>>().as_slice() {
        [file] if segment(file) => Some(Target::InstallsList),
        [elixir, file] if segment(elixir) && segment(file) => {
            Some(build(elixir, file).map_or(Target::InstallsOther, Target::Build))
        }
        _ => None,
    })
}

/// A release's file name as sent upstream: `+` as `%2B`, as Hex's own client sends it (an
/// object store may read a literal `+` in a path as a space).
pub(crate) fn upstream_file(name: &str, version: &str) -> String {
    format!("{name}-{}", version.replace('+', "%2B"))
}

#[cfg(test)]
mod tests {
    use super::{Build, Release, Target, target, upstream_file};

    #[test]
    fn registry_files_tarballs_and_docs() {
        assert_eq!(target("/names").unwrap(), Target::Names);
        assert_eq!(target("/versions").unwrap(), Target::Versions);
        assert_eq!(target("/public_key").unwrap(), Target::PublicKey);
        assert_eq!(target("/keys/signing").unwrap(), Target::Keys);
        assert_eq!(target("/keys/intermediate").unwrap(), Target::Keys);
        assert_eq!(
            target("/packages/phoenix_live_view").unwrap(),
            Target::Package("phoenix_live_view")
        );
        let release = |name, version: &str| Release {
            name,
            version: version.to_owned(),
        };
        assert_eq!(
            target("/tarballs/jason-1.4.4.tar").unwrap(),
            Target::Tarball(release("jason", "1.4.4"))
        );
        assert_eq!(
            target("/tarballs/plug_crypto-2.0.0-rc.1.tar").unwrap(),
            Target::Tarball(release("plug_crypto", "2.0.0-rc.1"))
        );
        for spelling in ["1.0.0+build.7", "1.0.0%2Bbuild.7", "1.0.0%2bbuild.7"] {
            assert_eq!(
                target(&format!("/tarballs/demo-{spelling}.tar")).unwrap(),
                Target::Tarball(release("demo", "1.0.0+build.7")),
                "{spelling}"
            );
        }
        assert_eq!(
            target("/docs/jason-1.4.4.tar.gz").unwrap(),
            Target::Docs(release("jason", "1.4.4"))
        );
        assert_eq!(
            upstream_file("demo", "1.0.0+build.7"),
            "demo-1.0.0%2Bbuild.7"
        );
    }

    #[test]
    fn installs() {
        assert_eq!(target("/installs/hex.csv").unwrap(), Target::InstallsList);
        assert_eq!(
            target("/installs/hex-1.x.csv").unwrap(),
            Target::InstallsList
        );
        assert_eq!(
            target("/installs/1.18.0/hex-2.7.0-otp-27.ez").unwrap(),
            Target::Build(Build {
                list: "/installs/hex.csv",
                elixir: "1.18.0",
                version: "2.7.0",
                otp: "27",
            })
        );
        assert_eq!(
            target("/installs/1.18.4/rebar3-3.28.0-otp-28").unwrap(),
            Target::Build(Build {
                list: "/installs/rebar.csv",
                elixir: "1.18.4",
                version: "3.28.0",
                otp: "28",
            })
        );
        for other in [
            "/installs/1.0.0/hex.ez",
            "/installs/1.0.0/rebar",
            "/installs/1.0.0/hex-0.9.0.ez",
            "/installs/1.0.0/rebar3-3.0.0-otp-",
        ] {
            assert_eq!(target(other).unwrap(), Target::InstallsOther, "{other}");
        }
    }

    #[test]
    fn anything_else_is_not_found() {
        for path in [
            "/",
            "/packages/",
            "/packages/a-b",
            "/packages/../names",
            "/packages/a/b",
            "/tarballs/jason.tar",
            "/tarballs/jason-1.4.4.tar.gz",
            "/tarballs/jason-v1.tar",
            "/tarballs/-1.0.0.tar",
            "/tarballs/jason-1.0.0%2F..tar",
            "/docs/jason-1.4.4.tar",
            "/repos/acme/packages/secret",
            "/repos/acme/tarballs/secret-1.0.0.tar",
            "/registry.ets.gz",
            "/keys/root",
            "/installs/",
            "/installs/..",
            "/installs/1.0.0/../hex.csv",
            "/installs/a/b/c",
        ] {
            assert!(target(path).is_err(), "{path} was accepted");
        }
    }
}
