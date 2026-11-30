//! A cache's version denylist (`deny`, `deny_file`): versions an operator never wants served,
//! such as a release found to be malicious. Denied versions are left out of the documents that
//! list them, through the same protocol hooks as the minimum release age (`fetch::aged`), and
//! every download of one is refused with 403. Pure: the fetcher applies it, the binary builds it
//! from the configuration (and again on every reload, reading `deny_file` anew).
//!
//! An entry is `<package>@<version>`, or `<package>@*` for every version. The last `@` splits
//! them, so npm's scoped names (`@scope/name@1.0.0`) need nothing special. Names are compared as
//! the protocol normalises them ([`cachedaddy_api::Protocol::package_name`]), versions as it
//! normalises those ([`cachedaddy_api::Protocol::version_name`]: PEP 440's equal spellings for
//! a Python project, Go's leading `v`, a leading `v` or `=` elsewhere).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use sha2::{Digest as _, Sha256};

/// What is denied of one package.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Denied {
    /// Every version.
    All,
    /// These versions, normalised.
    Versions(HashSet<String>),
}

/// A cache's denylist, its names and versions normalised by its protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DenyList {
    packages: HashMap<String, Denied>,
    /// A short digest of the normalised entries: part of the key of a document filtered by
    /// this list, so a changed list makes new filtered documents.
    tag: String,
}

/// One entry, `<package>@<version>` or `<package>@*`, as (package, `None` for every version).
///
/// # Errors
///
/// A message when it is not of that form.
pub fn parse_entry(entry: &str) -> Result<(String, Option<String>), String> {
    let entry = entry.trim();
    let Some((package, version)) = entry
        .rsplit_once('@')
        .filter(|(p, v)| !p.is_empty() && !v.is_empty())
    else {
        return Err(format!(
            "{entry:?} is not <package>@<version> or <package>@*"
        ));
    };
    if version.chars().any(char::is_whitespace) || package.chars().any(char::is_whitespace) {
        return Err(format!("{entry:?} has a space in it"));
    }
    Ok((
        package.to_owned(),
        (version != "*").then(|| version.to_owned()),
    ))
}

/// The entries of a `deny_file`: one a line, blank lines and `#` comments (whole lines or after
/// an entry) left out.
#[must_use]
pub fn file_entries(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

impl DenyList {
    /// The list of `entries` (from `deny` and `deny_file`), names and versions normalised with
    /// the protocol's; `None` when there are none.
    ///
    /// # Errors
    ///
    /// The first entry that is not `<package>@<version>` or `<package>@*`, with its message.
    pub fn new(
        entries: impl IntoIterator<Item = String>,
        package_name: impl Fn(&str) -> String,
        version_name: impl Fn(&str) -> String,
    ) -> Result<Option<Self>, String> {
        let mut packages: HashMap<String, Denied> = HashMap::new();
        let mut sorted = BTreeSet::new();
        for entry in entries {
            let (package, version) = parse_entry(&entry)?;
            let package = package_name(&package);
            match version {
                None => {
                    sorted.insert(format!("{package}@*"));
                    packages.insert(package, Denied::All);
                }
                Some(version) => {
                    let version = version_name(&version);
                    sorted.insert(format!("{package}@{version}"));
                    match packages
                        .entry(package)
                        .or_insert_with(|| Denied::Versions(HashSet::new()))
                    {
                        Denied::All => {}
                        Denied::Versions(versions) => {
                            versions.insert(version);
                        }
                    }
                }
            }
        }
        if packages.is_empty() {
            return Ok(None);
        }
        let mut hasher = Sha256::new();
        for entry in &sorted {
            hasher.update(entry.as_bytes());
            hasher.update(b"\n");
        }
        let digest = hasher.finalize();
        let tag = digest[..6].iter().fold(String::new(), |mut tag, byte| {
            let _ = write!(tag, "{byte:02x}");
            tag
        });
        Ok(Some(Self { packages, tag }))
    }

    /// Whether the list names `package` (normalised) at all.
    #[must_use]
    pub fn covers(&self, package: &str) -> bool {
        self.packages.contains_key(package)
    }

    /// Whether `version` of `package` (both as a listing or an artefact names them) is denied.
    #[must_use]
    pub fn denies(
        &self,
        package: &str,
        version: &str,
        version_name: impl Fn(&str) -> String,
    ) -> bool {
        match self.packages.get(package) {
            None => false,
            Some(Denied::All) => true,
            Some(Denied::Versions(versions)) => versions.contains(&version_name(version)),
        }
    }

    /// The versions of `package` among `versions` that are denied, in their order.
    #[must_use]
    pub fn denied<'a>(
        &self,
        package: &str,
        versions: impl IntoIterator<Item = &'a str>,
        version_name: impl Fn(&str) -> String,
    ) -> Vec<String> {
        versions
            .into_iter()
            .filter(|version| self.denies(package, version, &version_name))
            .map(str::to_owned)
            .collect()
    }

    /// A short digest of the list, for the keys of documents filtered by it.
    #[must_use]
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// How many packages it names.
    #[must_use]
    pub fn len(&self) -> usize {
        self.packages.len()
    }

    /// Whether it names none (never, as built: [`DenyList::new`] gives `None` then).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::{DenyList, file_entries, parse_entry};

    fn list(entries: &[&str]) -> DenyList {
        DenyList::new(
            entries.iter().map(|e| (*e).to_owned()),
            str::to_lowercase,
            |v: &str| v.trim_start_matches('v').to_owned(),
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn entries_split_at_the_last_at() {
        assert_eq!(
            parse_entry("left-pad@1.3.0"),
            Ok(("left-pad".to_owned(), Some("1.3.0".to_owned())))
        );
        assert_eq!(
            parse_entry(" @scope/name@2.0.0 "),
            Ok(("@scope/name".to_owned(), Some("2.0.0".to_owned())))
        );
        assert_eq!(
            parse_entry("event-stream@*"),
            Ok(("event-stream".to_owned(), None))
        );
        for bad in ["left-pad", "@scope/name", "left-pad@", "@1.0", "a b@1", ""] {
            assert!(parse_entry(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_file_has_one_entry_a_line_and_comments() {
        let text = "# advisories\nleft-pad@1.3.0\n\n  event-stream@*  # every one\n#x@1\n";
        assert_eq!(file_entries(text), ["left-pad@1.3.0", "event-stream@*"]);
    }

    #[test]
    fn versions_and_names_match_as_the_protocol_normalises_them() {
        let deny = list(&[
            "Left-Pad@v1.3.0",
            "event-stream@*",
            "@Scope/x@2.0.0",
            "left-pad@1.4.0",
        ]);
        let version = |v: &str| v.trim_start_matches('v').to_owned();
        assert!(deny.denies("left-pad", "1.3.0", version));
        assert!(deny.denies("left-pad", "v1.4.0", version));
        assert!(!deny.denies("left-pad", "1.3.1", version));
        assert!(deny.denies("event-stream", "3.3.6", version));
        assert!(deny.denies("@scope/x", "2.0.0", version));
        assert!(!deny.denies("other", "1.3.0", version));
        assert!(deny.covers("left-pad") && !deny.covers("other"));
        assert_eq!(
            deny.denied("left-pad", ["1.2.0", "1.3.0", "1.4.0"], version),
            ["1.3.0", "1.4.0"]
        );
        assert_eq!(deny.len(), 3);
    }

    #[test]
    fn a_list_is_tagged_by_its_entries_whatever_their_order_or_spelling() {
        let a = list(&["a@1", "b@*"]);
        let b = list(&["B@*", "A@v1"]);
        let c = list(&["a@2", "b@*"]);
        assert_eq!(a.tag(), b.tag());
        assert_ne!(a.tag(), c.tag());
        assert_eq!(a.tag().len(), 12);
        assert_eq!(
            DenyList::new(Vec::new(), str::to_owned, str::to_owned),
            Ok(None)
        );
        assert!(DenyList::new(vec!["nope".to_owned()], str::to_owned, str::to_owned).is_err());
    }
}
