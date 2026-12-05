//! What a path below a repository is, by the layout every CRAN-style repository shares
//! (*R Installation and Administration*, "Setting up a package repository"): sources in
//! `src/contrib`, superseded sources in `src/contrib/Archive/<package>/`, binaries in
//! `bin/<os>/.../contrib/<R major.minor>/`, each directory with its index.

/// The index files of a package directory, in the order R reads them (`available.packages`
/// tries `PACKAGES.rds`, then `PACKAGES.gz`, then `PACKAGES`).
const INDEXES: [&str; 3] = ["PACKAGES.rds", "PACKAGES.gz", "PACKAGES"];

/// The file extensions of binary packages: Windows `.zip`, macOS `.tgz`, and a `.tar.gz` that a
/// repository builds for another platform.
const BINARIES: [&str; 3] = [".zip", ".tgz", ".tar.gz"];

/// What a path below a repository is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// An index of a package directory, or a file of its `Meta` directory: mutable.
    Index,
    /// A source package in `src/contrib`, which the archive holds once superseded.
    Source(Package),
    /// A source package in `src/contrib/Archive/<package>/`.
    Archived(Package),
    /// A binary package, named by its package.
    Binary(String),
}

/// A source package: where its `src` directory is among the path's segments, its name and its
/// file name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Package {
    /// The index of the `src` segment.
    pub(crate) src: usize,
    pub(crate) name: String,
    pub(crate) file: String,
}

impl Package {
    /// Its path in `src/contrib`, below the repository.
    pub(crate) fn current(&self, rest: &[String]) -> Vec<String> {
        let mut path = rest[..self.src + 2].to_vec();
        path.push(self.file.clone());
        path
    }

    /// Its path in the archive, below the repository.
    pub(crate) fn archived(&self, rest: &[String]) -> Vec<String> {
        let mut path = rest[..self.src + 2].to_vec();
        path.extend(["Archive".to_owned(), self.name.clone(), self.file.clone()]);
        path
    }
}

/// A package's name from its file name, `<name>_<version><extension>`: a name of ASCII
/// letters, digits and `.` starting with a letter, and a version of digits, `.` and `-`
/// starting with a digit (*Writing R Extensions*, "The DESCRIPTION file"), so the one `_`
/// splits them.
pub(crate) fn package_name<'f>(file: &'f str, extension: &str) -> Option<&'f str> {
    let stem = file.strip_suffix(extension)?;
    let (name, version) = stem.split_once('_')?;
    let name_ok = name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.');
    let version_ok = version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.' || b == b'-');
    (name_ok && version_ok).then_some(name)
}

/// Whether segments `at` and `at + 1` are `src/contrib`.
fn contrib(rest: &[String], at: usize) -> bool {
    rest.get(at).is_some_and(|s| s == "src") && rest.get(at + 1).is_some_and(|s| s == "contrib")
}

/// An R version's `major.minor`, as binary directories are named.
fn r_version(segment: &str) -> bool {
    segment.split_once('.').is_some_and(|(major, minor)| {
        [major, minor]
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// What `rest` (the segments below a repository, at least one) is; `None` for a path outside
/// the layout, which is 404 without asking upstream.
pub(crate) fn kind(rest: &[String]) -> Option<Kind> {
    let n = rest.len();
    let file = rest[n - 1].as_str();
    // `src/contrib/<file>`.
    if n >= 3 && contrib(rest, n - 3) {
        if INDEXES.contains(&file) {
            return Some(Kind::Index);
        }
        let name = package_name(file, ".tar.gz")?;
        return Some(Kind::Source(Package {
            src: n - 3,
            name: name.to_owned(),
            file: file.to_owned(),
        }));
    }
    // `src/contrib/Meta/<file>.rds`.
    if n >= 4 && contrib(rest, n - 4) && rest[n - 2] == "Meta" {
        return file
            .strip_suffix(".rds")
            .is_some_and(|stem| !stem.is_empty())
            .then_some(Kind::Index);
    }
    // `src/contrib/Archive/<package>/<package>_<version>.tar.gz`.
    if n >= 5 && contrib(rest, n - 5) && rest[n - 3] == "Archive" {
        let name = package_name(file, ".tar.gz").filter(|name| *name == rest[n - 2])?;
        return Some(Kind::Archived(Package {
            src: n - 5,
            name: name.to_owned(),
            file: file.to_owned(),
        }));
    }
    // `bin/<os>/.../contrib/<major.minor>/<file>`.
    if n >= 4
        && rest[n - 3] == "contrib"
        && r_version(&rest[n - 2])
        && rest[..n - 3].iter().any(|s| s == "bin")
    {
        if INDEXES.contains(&file) {
            return Some(Kind::Index);
        }
        let name = BINARIES
            .iter()
            .find_map(|extension| package_name(file, extension))?;
        return Some(Kind::Binary(name.to_owned()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{Kind, Package, kind, package_name};

    fn segments(path: &str) -> Vec<String> {
        path.split('/').map(str::to_owned).collect()
    }

    fn package(src: usize, name: &str, file: &str) -> Package {
        Package {
            src,
            name: name.to_owned(),
            file: file.to_owned(),
        }
    }

    #[test]
    fn the_layout_is_read_at_any_depth() {
        for (path, expected) in [
            ("src/contrib/PACKAGES.rds", Some(Kind::Index)),
            ("src/contrib/PACKAGES.gz", Some(Kind::Index)),
            ("src/contrib/PACKAGES", Some(Kind::Index)),
            ("src/contrib/Meta/archive.rds", Some(Kind::Index)),
            ("3.22/bioc/src/contrib/PACKAGES", Some(Kind::Index)),
            ("bin/windows/contrib/4.5/PACKAGES.rds", Some(Kind::Index)),
            (
                "bin/macosx/big-sur-arm64/contrib/4.5/PACKAGES.gz",
                Some(Kind::Index),
            ),
            (
                "src/contrib/R6_2.6.1.tar.gz",
                Some(Kind::Source(package(0, "R6", "R6_2.6.1.tar.gz"))),
            ),
            (
                "3.22/bioc/src/contrib/BiocGenerics_0.56.0.tar.gz",
                Some(Kind::Source(package(
                    2,
                    "BiocGenerics",
                    "BiocGenerics_0.56.0.tar.gz",
                ))),
            ),
            (
                "src/contrib/Archive/data.table/data.table_1.14.0.tar.gz",
                Some(Kind::Archived(package(
                    0,
                    "data.table",
                    "data.table_1.14.0.tar.gz",
                ))),
            ),
            (
                "bin/windows/contrib/4.5/R6_2.6.1.zip",
                Some(Kind::Binary("R6".to_owned())),
            ),
            (
                "bin/macosx/big-sur-arm64/contrib/4.5/R6_2.6.1.tgz",
                Some(Kind::Binary("R6".to_owned())),
            ),
            (
                "bin/linux/noble/contrib/4.5/R6_2.6.1.tar.gz",
                Some(Kind::Binary("R6".to_owned())),
            ),
            // Outside the layout.
            ("src/contrib", None),
            ("src/contrib/R6.tar.gz", None),
            ("src/contrib/R6_2.6.1.zip", None),
            ("src/contrib/Archive/R6/R6_2.5.0.tar.gz.bak", None),
            ("src/contrib/Archive/R6/digest_0.6.0.tar.gz", None),
            ("src/contrib/Archive/R6_2.5.0.tar.gz", None),
            ("src/contrib/Meta/.rds", None),
            ("src/contrib/Meta/archive.txt", None),
            ("src/contrib/4.5.2/Recommended/MASS_7.3-65.tar.gz", None),
            ("src/base/R-4/R-4.5.2.tar.gz", None),
            ("web/packages/R6/index.html", None),
            ("bin/windows/base/R-4.5.2-win.exe", None),
            ("bin/windows/contrib/latest/R6_2.6.1.zip", None),
            ("windows/contrib/4.5/R6_2.6.1.zip", None),
            ("bin/windows/contrib/4.5/R6_2.6.1.exe", None),
            ("PACKAGES", None),
            ("contrib/PACKAGES", None),
        ] {
            assert_eq!(kind(&segments(path)), expected, "{path}");
        }
    }

    #[test]
    fn package_names_from_file_names() {
        assert_eq!(package_name("R6_2.6.1.tar.gz", ".tar.gz"), Some("R6"));
        assert_eq!(
            package_name("data.table_1.17.8.tar.gz", ".tar.gz"),
            Some("data.table")
        );
        assert_eq!(package_name("MASS_7.3-65.tar.gz", ".tar.gz"), Some("MASS"));
        assert_eq!(package_name("rlang_1.1.6.zip", ".zip"), Some("rlang"));
        for file in [
            "_1.0.tar.gz",
            "R6_.tar.gz",
            "R6.tar.gz",
            "6R_1.0.tar.gz",
            ".R6_1.0.tar.gz",
            "R6_v1.tar.gz",
            "R6_1.0_2.tar.gz",
            "R-6_1.0.tar.gz",
            "R6_1.0.tgz",
        ] {
            assert_eq!(package_name(file, ".tar.gz"), None, "{file}");
        }
    }

    #[test]
    fn a_source_package_knows_its_current_and_archived_paths() {
        let rest = segments("3.22/bioc/src/contrib/BiocGenerics_0.56.0.tar.gz");
        let Some(Kind::Source(package)) = kind(&rest) else {
            panic!("not a source package")
        };
        assert_eq!(package.current(&rest).join("/"), rest.join("/"));
        assert_eq!(
            package.archived(&rest).join("/"),
            "3.22/bioc/src/contrib/Archive/BiocGenerics/BiocGenerics_0.56.0.tar.gz"
        );
    }
}
