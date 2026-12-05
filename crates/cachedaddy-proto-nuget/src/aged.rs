//! A minimum release age (`min_age`) and a denylist (`deny`) for a `NuGet` feed: what each request
//! is to them, the release times of a package's versions, and its documents written again
//! without the versions held.
//!
//! The flat container's version list (`<id>/index.json`, what a restore resolves from) names no
//! times. A version's time is its registration leaf's `catalogEntry.published`, so a version
//! list is dated by its package's registration index, and by its pages where the index links
//! them rather than inlining them (nuget.org inlines fewer than 128 versions). The registration's
//! URL is not predictable from the version list's (the feed's service index names the hive), so
//! it is read through `/registration-of/<id>`, a document of the cache planned from the service
//! index ([`Class::Dependent`]) as the hive's own index for `<id>`: the same entry clients'
//! requests for it read.
//!
//! A version the registration does not date is of unknown time, and held: one it does not list
//! yet, one whose `published` is not a time, and an unlisted one, whose `published` the feed sets
//! to 1900. A package, manifest or README of a held version is refused; one of a denied version
//! is refused with 403 by the core. Registration indexes and pages are filtered too (the leaves
//! of held versions left out, their counts made again), for the commands that read them.

use std::collections::{HashMap, HashSet};

use cachedaddy_api::{
    Aged, Artefact, Class, Document, Error, Listing, Plan, Released, Releases, Request, Result,
    Source, Sourced, rfc3339,
};
use serde_json::Value;

use crate::url::visible;
use crate::{Flat, Kind, Nuget, SERVICE_INDEX};

/// The cache's path of a package's registration index, planned from the service index:
/// `/registration-of/<lowercase id>`.
pub(crate) const REGISTRATION_OF: &str = "/registration-of/";

/// The registration hives in the order one is chosen to date versions: those with `SemVer` 2.0.0
/// versions first, since only they list every version.
const HIVES: [&str; 6] = [
    "RegistrationsBaseUrl/3.6.0",
    "RegistrationsBaseUrl/Versioned",
    "RegistrationsBaseUrl/3.4.0",
    "RegistrationsBaseUrl/3.0.0-rc",
    "RegistrationsBaseUrl/3.0.0-beta",
    "RegistrationsBaseUrl",
];

/// A version in its normal form, as the flat container writes it and the client asks for it:
/// lowercase, without build metadata, each number without leading zeros, a fourth number of 0
/// dropped and missing ones added (`1.0` is `1.0.0`, `1.00.0.0-Beta+abc` is `1.0.0-beta`).
pub(crate) fn normalize(version: &str) -> String {
    let version = version.trim().trim_start_matches(['v', 'V', '=']);
    let version = version
        .split_once('+')
        .map_or(version, |(version, _)| version);
    let (release, pre) = match version.split_once('-') {
        Some((release, pre)) => (release, Some(pre)),
        None => (version, None),
    };
    let mut numbers: Vec<String> = release
        .split('.')
        .map(|part| {
            part.parse::<u64>()
                .map_or_else(|_| part.to_ascii_lowercase(), |number| number.to_string())
        })
        .collect();
    if numbers.len() == 4 && numbers[3] == "0" {
        numbers.pop();
    }
    while numbers.len() < 3 {
        numbers.push("0".to_owned());
    }
    let mut normal = numbers.join(".");
    if let Some(pre) = pre {
        normal.push('-');
        normal.push_str(&pre.to_ascii_lowercase());
    }
    normal
}

/// A registration document (an index or a page) or a version list, read.
fn json(document: &Document, what: &str) -> Result<Value> {
    serde_json::from_slice(&document.body)
        .map_err(|error| Error::Invalid(format!("the {what} is not JSON: {error}")))
}

/// The `items` of a registration index or page: its pages, or its leaves.
fn items(node: &Value) -> &[Value] {
    node.get("items")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Whether a registration item is a leaf (one version), not a page.
fn is_leaf(item: &Value) -> bool {
    item.get("catalogEntry").is_some()
}

/// A leaf's version, in its normal form, and its release time.
fn leaf(item: &Value) -> Option<(String, Released)> {
    let entry = item.get("catalogEntry")?;
    let version = entry.get("version")?.as_str()?;
    let released = entry
        .get("published")
        .and_then(Value::as_str)
        .and_then(rfc3339)
        .map_or(Released::Unknown, Released::At);
    Some((normalize(version), released))
}

/// The times of every leaf below `node` (inlined pages included).
fn leaf_times(node: &Value, times: &mut HashMap<String, Released>) {
    for item in items(node) {
        if is_leaf(item) {
            if let Some((version, released)) = leaf(item) {
                times.insert(version, released);
            }
        } else {
            leaf_times(item, times);
        }
    }
}

/// `node`'s items without the leaves of `held` versions (below inlined pages too), its `count`
/// made again; an inlined page left empty goes. Whether anything was left out.
fn drop_held(node: &mut Value, held: &HashSet<String>) -> bool {
    let Some(list) = node.get_mut("items").and_then(Value::as_array_mut) else {
        return false;
    };
    let before = list.len();
    let mut changed = false;
    list.retain_mut(|item| {
        if is_leaf(item) {
            return leaf(item).is_none_or(|(version, _)| !held.contains(&version));
        }
        let inlined = item.get("items").is_some_and(Value::is_array);
        if drop_held(item, held) {
            changed = true;
            return !(inlined && items(item).is_empty());
        }
        true
    });
    let after = list.len();
    if after != before || changed {
        if let Some(count) = node.get_mut("count") {
            *count = Value::from(after);
        }
        return true;
    }
    false
}

impl Nuget {
    /// The path below the cache of a registration page the feed's document names (or the cache's
    /// link for it, when the document was rewritten for `base_url`).
    fn registration_path(&self, base_url: &str, url: &str) -> Option<String> {
        let url = url.split_once('#').map_or(url, |(url, _)| url);
        let path = match url.strip_prefix(base_url) {
            Some(path) if path.starts_with('/') => path.to_owned(),
            _ => self.link("", Kind::Registration, url)?,
        };
        let linked = self.parse_link(&path, None)?;
        (linked.kind == Kind::Registration).then_some(path)
    }

    /// The package whose registration index or page `path` (a cache link) is: `<id>/index.json`
    /// or `<id>/page/<lower>/<upper>.json`. `None` for a leaf, or anything else.
    fn registration_package(&self, path: &str) -> Option<String> {
        let link = self.parse_link(path, None)?;
        if link.kind != Kind::Registration {
            return None;
        }
        let segments: Vec<&str> = link.url.path.split('/').collect();
        let at = |n: usize| {
            segments
                .len()
                .checked_sub(n)
                .and_then(|at| segments.get(at))
                .copied()
        };
        let id = if at(1)? == "index.json" {
            at(2)?
        } else if at(3)? == "page" {
            at(4)?
        } else {
            return None;
        };
        (!id.is_empty()).then(|| id.to_ascii_lowercase())
    }

    /// The package `/registration-of/<id>` names.
    fn registration_of(path: &str) -> Option<&str> {
        path.strip_prefix(REGISTRATION_OF)
            .filter(|id| !id.is_empty() && !id.contains('/') && visible(id))
    }

    /// The plan of `/registration-of/<id>`: planned from the service index.
    pub(crate) fn plan_registration_of(request: &Request) -> Option<Result<Plan>> {
        if !request.path.starts_with(REGISTRATION_OF) {
            return None;
        }
        let Some(id) = Self::registration_of(&request.path) else {
            return Some(Err(Error::NotFound));
        };
        if request.query.is_some() {
            return Some(Err(Error::NotFound));
        }
        let mut plan = Self::plan(
            request.path.clone(),
            Class::Dependent,
            String::new(),
            false,
            Some(id.to_ascii_lowercase()),
        );
        plan.upstreams.clear();
        Some(Ok(plan))
    }

    /// The document `/registration-of/<id>` is planned from: the service index.
    pub(crate) fn registration_dependency(request: &Request) -> Result<String> {
        Self::registration_of(&request.path)
            .map(|_| SERVICE_INDEX.to_owned())
            .ok_or(Error::NotFound)
    }

    /// The plan of `/registration-of/<id>`, from the service index: the hive's index for `<id>`,
    /// as a client asking for it is planned. [`Error::NotFound`] when the feed names no hive the
    /// cache fetches from.
    pub(crate) fn resolve_registration(&self, request: &Request, index: &Document) -> Result<Plan> {
        let id = Self::registration_of(&request.path).ok_or(Error::NotFound)?;
        let index = json(index, "service index")?;
        let types = |resource: &Value| -> Vec<String> {
            match resource.get("@type") {
                Some(Value::String(kind)) => vec![kind.clone()],
                Some(Value::Array(kinds)) => kinds
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                _ => Vec::new(),
            }
        };
        let hive = items_of(&index)
            .iter()
            .filter_map(|resource| {
                let rank = types(resource)
                    .iter()
                    .filter_map(|kind| HIVES.iter().position(|hive| hive == kind))
                    .min()?;
                let url = resource.get("@id")?.as_str()?;
                let path = self.registration_path(&request.base_url, url)?;
                Some((rank, path))
            })
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, path)| path)
            .ok_or(Error::NotFound)?;
        let slash = if hive.ends_with('/') { "" } else { "/" };
        let path = format!("{hive}{slash}{}/index.json", id.to_ascii_lowercase());
        cachedaddy_api::Protocol::classify(
            self,
            &Request {
                path,
                query: None,
                ..request.clone()
            },
        )
    }

    /// What `request` is to a minimum release age and a denylist.
    pub(crate) fn aged_request(&self, request: &Request) -> Option<Aged> {
        let listing = |package: String| {
            Some(Aged::Listing(Listing {
                package,
                source: None,
                view: String::new(),
            }))
        };
        if let Some(id) = Self::registration_of(&request.path) {
            return listing(id.to_ascii_lowercase());
        }
        let link = self.parse_link(&request.path, request.query.as_deref())?;
        match link.kind {
            Kind::Flat => match Flat::parse(&link.url.path)? {
                Flat::Versions { id } => listing(id.to_ascii_lowercase()),
                Flat::Package { id, version } | Flat::File { id, version } => {
                    // The version list beside it: `<...>/<id>/index.json`.
                    let (folder, _) = request.path.rsplit_once('/')?;
                    let (package, _) = folder.rsplit_once('/')?;
                    Some(Aged::Artefact(Artefact {
                        package: id.to_ascii_lowercase(),
                        version: normalize(&version),
                        released: None,
                        listing: Source::path(format!("{package}/index.json")),
                    }))
                }
            },
            Kind::Registration => listing(self.registration_package(&request.path)?),
            Kind::Search | Kind::Vulnerabilities | Kind::Data => None,
        }
    }

    /// The release times of a version list (dated by its package's registration, asked for as
    /// further documents), or of a registration index or page (by its own leaves).
    pub(crate) fn times(
        &self,
        request: &Request,
        document: &Document,
        sources: &[Sourced],
    ) -> Result<Releases> {
        let flat = self
            .parse_link(&request.path, None)
            .filter(|link| link.kind == Kind::Flat)
            .and_then(|link| Flat::parse(&link.url.path));
        let Some(Flat::Versions { id }) = flat else {
            let mut times = HashMap::new();
            leaf_times(&json(document, "registration document")?, &mut times);
            return Ok(Releases {
                versions: times.into_iter().collect(),
                more: Vec::new(),
            });
        };
        let listed = flat_versions(document)?;
        let registration = format!("{REGISTRATION_OF}{}", id.to_ascii_lowercase());
        let found = |path: &str| sources.iter().find(|sourced| sourced.source.path == path);
        let Some(index) = found(&registration) else {
            return Ok(Releases {
                versions: Vec::new(),
                more: vec![Source::path(registration)],
            });
        };
        let mut times = HashMap::new();
        // No registration: no version is dated.
        if let Some(index) = &index.document {
            let index = json(index, "registration index")?;
            let mut more = Vec::new();
            for page in items(&index) {
                if page.get("items").is_some_and(Value::is_array) {
                    leaf_times(page, &mut times);
                    continue;
                }
                let url = page.get("@id").and_then(Value::as_str).ok_or_else(|| {
                    Error::Invalid("a registration page has neither items nor an @id".to_owned())
                })?;
                let path = self
                    .registration_path(&request.base_url, url)
                    .ok_or_else(|| {
                        Error::Invalid(format!(
                            "the registration page {url} is not one the cache fetches"
                        ))
                    })?;
                match found(&path) {
                    Some(Sourced {
                        document: Some(page),
                        ..
                    }) => leaf_times(&json(page, "registration page")?, &mut times),
                    // Gone upstream: its versions are not dated.
                    Some(_) => {}
                    None => more.push(Source::path(path)),
                }
            }
            if !more.is_empty() {
                return Ok(Releases {
                    versions: Vec::new(),
                    more,
                });
            }
        }
        Ok(Releases {
            versions: listed
                .into_iter()
                .map(|version| {
                    let version = normalize(&version);
                    let released = times.get(&version).copied().unwrap_or(Released::Unknown);
                    (version, released)
                })
                .collect(),
            more: Vec::new(),
        })
    }

    /// A version list or registration document without the versions in `held`.
    pub(crate) fn without(
        &self,
        request: &Request,
        document: Document,
        held: &[String],
    ) -> Result<Document> {
        if held.is_empty() {
            return Ok(document);
        }
        let held: HashSet<String> = held.iter().map(|version| normalize(version)).collect();
        let flat = self
            .parse_link(&request.path, None)
            .is_some_and(|link| link.kind == Kind::Flat);
        let mut value = json(&document, "document")?;
        if flat {
            let Some(versions) = value.get_mut("versions").and_then(Value::as_array_mut) else {
                return Err(Error::Invalid(
                    "the version list has no `versions`".to_owned(),
                ));
            };
            versions.retain(|version| {
                version
                    .as_str()
                    .is_none_or(|version| !held.contains(&normalize(version)))
            });
        } else {
            drop_held(&mut value, &held);
        }
        let body = serde_json::to_vec(&value)
            .map_err(|error| Error::Invalid(format!("cannot write the document: {error}")))?;
        Ok(Document {
            headers: document.headers,
            body: body.into(),
        })
    }
}

/// A service index's resources.
fn items_of(index: &Value) -> &[Value] {
    index
        .get("resources")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The versions a flat container's version list names.
fn flat_versions(document: &Document) -> Result<Vec<String>> {
    let value = json(document, "version list")?;
    let versions = value
        .get("versions")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Invalid("the version list has no `versions`".to_owned()))?;
    Ok(versions
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn versions_are_normalized_as_the_flat_container_writes_them() {
        for (written, normal) in [
            ("1.0.0", "1.0.0"),
            ("1.0", "1.0.0"),
            ("1", "1.0.0"),
            ("1.00.01", "1.0.1"),
            ("1.0.0.0", "1.0.0"),
            ("1.0.0.4", "1.0.0.4"),
            ("1.0.0-Beta.1", "1.0.0-beta.1"),
            ("1.0.0-rc.1+build.5", "1.0.0-rc.1"),
            ("13.0.3+abc", "13.0.3"),
            (" v2.1 ", "2.1.0"),
        ] {
            assert_eq!(normalize(written), normal, "{written}");
        }
    }
}
