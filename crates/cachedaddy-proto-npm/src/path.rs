//! Request paths: package names, scoped or not, and what below a name is asked for.

use cachedaddy_api::{Error, Result};

/// The longest package name npm accepts, scope included (validate-npm-package-name).
const MAX_NAME: usize = 214;

/// A package name, decoded: `react`, or `@types/node` with its scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Name {
    scope: Option<String>,
    name: String,
}

impl Name {
    /// The name as npm writes it: `react`, `@types/node`.
    pub(crate) fn full(&self) -> String {
        match &self.scope {
            Some(scope) => format!("@{scope}/{}", self.name),
            None => self.name.clone(),
        }
    }

    /// The name without its scope: `node` of `@types/node`, as a tarball's file name starts.
    pub(crate) fn bare(&self) -> &str {
        &self.name
    }

    /// The name as npm puts it in a packument URL: the scope's `/` encoded, `@types%2fnode`
    /// (npm-package-arg's `escapedName`).
    pub(crate) fn escaped(&self) -> String {
        match &self.scope {
            Some(scope) => format!("@{scope}%2f{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// A request path with each run of `/` collapsed to one, so `//pnpm` is `/pnpm`: clients join a
/// registry URL that ends in a slash with the package's path and send the doubled slash. Every
/// parse, cache key and upstream URL of the npm type goes through this.
pub(crate) fn normalised(path: &str) -> std::borrow::Cow<'_, str> {
    if !path.contains("//") {
        return std::borrow::Cow::Borrowed(path);
    }
    let mut out = String::with_capacity(path.len());
    let mut previous = false;
    for c in path.chars() {
        if c == '/' && previous {
            continue;
        }
        previous = c == '/';
        out.push(c);
    }
    std::borrow::Cow::Owned(out)
}

/// What a request below the registry's root asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// `/<name>`: the packument.
    Packument(Name),
    /// `/<name>/<version or tag>`: one version's document.
    Version(Name, String),
    /// `/<name>/-/<file>`: a tarball, `<file>` being the rest of the path (usually
    /// `<name>-<version>.tgz`; some registries put more segments there).
    Tarball(Name, String),
}

/// Parses a path that names a package (anything but the `/-/` namespace). The scope's `/` may be
/// written plainly (`/@types/node`) or encoded (`/@types%2fnode`, `%2F`), as clients differ.
///
/// # Errors
///
/// [`Error::Invalid`] for a malformed escape, an encoded NUL or `\`, or an encoded `/` anywhere
/// but between a scope and its name; [`Error::NotFound`] for anything that is not a package
/// path (an empty segment, a name npm would not accept, `.` or `..`, a `CouchDB` `_` path).
pub(crate) fn package_target(path: &str) -> Result<Target> {
    let rest = path.strip_prefix('/').ok_or(Error::NotFound)?;
    let mut segments = rest.split('/');
    let first = decode(segments.next().unwrap_or_default())?;
    let name = if let Some(scoped) = first.strip_prefix('@') {
        let (scope, name) = match scoped.split_once('/') {
            Some((scope, name)) => (scope.to_owned(), name.to_owned()),
            None => (
                scoped.to_owned(),
                decode(segments.next().ok_or(Error::NotFound)?)?,
            ),
        };
        if name.contains('/') {
            return Err(encoded_slash());
        }
        Name {
            scope: Some(scope),
            name,
        }
    } else {
        if first.contains('/') {
            return Err(encoded_slash());
        }
        Name {
            scope: None,
            name: first,
        }
    };
    let scope_ok = name.scope.as_deref().is_none_or(valid_part);
    if !scope_ok || !valid_part(&name.name) || name.full().len() > MAX_NAME {
        return Err(Error::NotFound);
    }
    let rest: Vec<String> = segments.map(decode).collect::<Result<_>>()?;
    if rest.iter().any(|segment| segment.contains('/')) {
        return Err(encoded_slash());
    }
    if rest.iter().any(|segment| !valid_file(segment)) {
        return Err(Error::NotFound);
    }
    match rest.as_slice() {
        [] => Ok(Target::Packument(name)),
        [dash, file @ ..] if dash == "-" && !file.is_empty() => {
            Ok(Target::Tarball(name, file.join("/")))
        }
        [version] if version != "-" => Ok(Target::Version(name, version.clone())),
        _ => Err(Error::NotFound),
    }
}

/// Parses a version's attestations spec, `<name>@<version>`, with the scope's `/` written
/// plainly (`@types/node@1.0.0`, as pnpm 12 asks) or encoded (`@types%2fnode@1.0.0`, as npm
/// asks): both name one version.
///
/// # Errors
///
/// [`Error::Invalid`] for a malformed escape, an encoded NUL or `\`; [`Error::NotFound`] for
/// anything that is not a package name and a version.
pub(crate) fn attestation_target(spec: &str) -> Result<(Name, String)> {
    let decoded = decode(spec)?;
    let (full, version) = decoded.rsplit_once('@').ok_or(Error::NotFound)?;
    let name = match full.strip_prefix('@') {
        Some(scoped) => {
            let (scope, name) = scoped.split_once('/').ok_or(Error::NotFound)?;
            Name {
                scope: Some(scope.to_owned()),
                name: name.to_owned(),
            }
        }
        None => Name {
            scope: None,
            name: full.to_owned(),
        },
    };
    let scope_ok = name.scope.as_deref().is_none_or(valid_part);
    if !scope_ok
        || !valid_part(&name.name)
        || name.full().len() > MAX_NAME
        || !valid_file(version)
        || version.contains('@')
    {
        return Err(Error::NotFound);
    }
    Ok((name, version.to_owned()))
}

/// A scope or a name: what validate-npm-package-name accepts, legacy names (capitals, `~'!()*`)
/// included, plus never a leading `.` or `_` (`CouchDB`'s own paths, such as `_all_docs`).
fn valid_part(part: &str) -> bool {
    !part.is_empty()
        && !part.starts_with(['.', '_'])
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~!'()*".contains(&b))
}

/// A segment below a name: a version (semver's `0-9A-Za-z-.+`), a tag, or a tarball's file
/// name; `@` too, for registries that put the scope in a tarball's path.
pub(crate) fn valid_file(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~!'()*@+".contains(&b))
}

/// Percent-decodes one segment.
pub(crate) fn decode(raw: &str) -> Result<String> {
    if !raw.contains('%') {
        if raw.contains('\\') {
            return Err(Error::Invalid("the path has a \\".to_owned()));
        }
        return Ok(raw.to_owned());
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let byte = bytes
                .get(i + 1..i + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .ok_or_else(|| {
                    Error::Invalid("a % in the path is not followed by two hex digits".to_owned())
                })?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    if out.contains(&0) || out.contains(&b'\\') {
        return Err(Error::Invalid(
            "the path has an encoded NUL or \\".to_owned(),
        ));
    }
    String::from_utf8(out).map_err(|_| Error::Invalid("the path is not UTF-8".to_owned()))
}

fn encoded_slash() -> Error {
    Error::Invalid("the path has an encoded / outside a scoped name".to_owned())
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::Error;

    use super::{Target, package_target};

    fn name(path: &str) -> (String, String) {
        match package_target(path).unwrap() {
            Target::Packument(name) => (name.full(), name.escaped()),
            other => panic!("{path}: {other:?}"),
        }
    }

    #[test]
    fn names_scoped_or_not_in_every_spelling() {
        assert_eq!(name("/react"), ("react".into(), "react".into()));
        assert_eq!(
            name("/JSONStream"),
            ("JSONStream".into(), "JSONStream".into())
        );
        for path in [
            "/@types/node",
            "/@types%2fnode",
            "/@types%2Fnode",
            "/%40types%2fnode",
        ] {
            assert_eq!(
                name(path),
                ("@types/node".into(), "@types%2fnode".into()),
                "{path}"
            );
        }
    }

    #[test]
    fn versions_and_tarballs_below_a_name() {
        let version = package_target("/@babel%2fcore/7.26.0").unwrap();
        let Target::Version(name, version) = version else {
            panic!("{version:?}")
        };
        assert_eq!(
            (name.full().as_str(), version.as_str()),
            ("@babel/core", "7.26.0")
        );
        for path in [
            "/@babel/core/-/core-7.26.0.tgz",
            "/@babel%2fcore/-/core-7.26.0.tgz",
        ] {
            let Ok(Target::Tarball(name, file)) = package_target(path) else {
                panic!("{path}")
            };
            assert_eq!(
                (name.full().as_str(), file.as_str()),
                ("@babel/core", "core-7.26.0.tgz")
            );
        }
        let Ok(Target::Tarball(_, file)) = package_target("/@a/b/-/@a/b-1.0.0+build.1.tgz") else {
            panic!()
        };
        assert_eq!(file, "@a/b-1.0.0+build.1.tgz");
    }

    #[test]
    fn what_is_not_a_package_path_is_not_found() {
        for path in [
            "/",
            "//react",
            "/react/",
            "/react//1.0.0",
            "/@types",
            "/@types/",
            "/@/node",
            "/.bin",
            "/_all_docs",
            "/a b",
            "/caf%C3%A9",
            "/react/-",
            "/react/-/",
            "/react/1.0.0/extra",
            "/react/..",
            "/react/-/../x.tgz",
            "/react/%2e%2e",
            "react",
        ] {
            assert!(
                matches!(package_target(path), Err(Error::NotFound)),
                "{path}: {:?}",
                package_target(path)
            );
        }
        let long = format!("/{}", "a".repeat(215));
        assert!(matches!(package_target(&long), Err(Error::NotFound)));
    }

    #[test]
    fn bad_escapes_and_encoded_separators_are_invalid() {
        for path in [
            "/react%2f1.0.0",
            "/@a%2fb%2fc",
            "/@a/b%2fc",
            "/react/-/a%2f..%2fb.tgz",
            "/react%zz",
            "/react%",
            "/react%00",
            "/react%5c",
            "/react\\x",
            "/%ff",
        ] {
            assert!(
                matches!(package_target(path), Err(Error::Invalid(_))),
                "{path}: {:?}",
                package_target(path)
            );
        }
    }
}
