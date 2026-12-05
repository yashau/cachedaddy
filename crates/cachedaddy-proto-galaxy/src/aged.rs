//! A minimum release age and a denylist for a Galaxy server (the docs, *Minimum release age*,
//! *Ansible Galaxy*): each version is dated by its `created_at`, which Galaxy gives every entry of
//! a page of a collection's versions and every version's own document. A version without a
//! `created_at` that reads as an RFC 3339 time is of unknown time, and held.
//!
//! A page of versions is written again without its held versions, every other byte kept, its
//! paging links and `meta.count` included: ansible-galaxy follows `links.next` until there is
//! none and reads no count, so a page left with no version is served empty and the next one is
//! still read. A held version's own document is refused, and with it the version.

use std::fmt;

use cachedaddy_api::{Error, Released, Result, rfc3339};
use serde::de::{Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize as _};
use serde_json::value::RawValue;

/// The members of a page holding its entries: Galaxy's `data`, an older server's
/// `results` (ansible-galaxy reads either).
const ENTRIES: [&str; 2] = ["data", "results"];

/// An object's members in order, each value as its JSON text.
struct Members<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for Members<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Ordered<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for Ordered<'a> {
            type Value = Members<'a>;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut members = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    members.push((key, map.next_value::<&'de RawValue>()?));
                }
                Ok(Members(members))
            }
        }
        deserializer.deserialize_map(Ordered(std::marker::PhantomData))
    }
}

impl Members<'_> {
    /// The value of `key` when it is a JSON string.
    fn string(&self, key: &str) -> Option<String> {
        let (_, raw) = self.0.iter().find(|(name, _)| name == key)?;
        serde_json::from_str::<String>(raw.get()).ok()
    }
}

fn invalid(error: impl fmt::Display) -> Error {
    Error::Invalid(format!(
        "the Galaxy server's version list cannot be read: {error}"
    ))
}

/// One version object (an entry of a page, or a version's document): its `version`, and when it
/// was created.
fn dated(raw: &RawValue) -> Result<Option<(String, Released)>> {
    let members: Members<'_> = serde_json::from_str(raw.get()).map_err(invalid)?;
    let Some(version) = members.string("version") else {
        return Ok(None);
    };
    let released = members
        .string("created_at")
        .and_then(|text| rfc3339(&text))
        .map_or(Released::Unknown, Released::At);
    Ok(Some((version, released)))
}

/// A page's entries, as their JSON texts, and the member holding them.
fn entries<'a>(top: &Members<'a>) -> Result<Option<(&'a str, Vec<&'a RawValue>)>> {
    let Some((key, raw)) = top
        .0
        .iter()
        .find(|(key, _)| ENTRIES.contains(&key.as_str()))
    else {
        return Ok(None);
    };
    let entries: Vec<&RawValue> = serde_json::from_str(raw.get()).map_err(invalid)?;
    let key = ENTRIES.iter().find(|entry| *entry == key).copied();
    Ok(key.map(|key| (key, entries)))
}

/// The versions of a page of a collection's versions, each with its release time.
///
/// # Errors
///
/// [`Error::Invalid`] if it is not a page: a JSON object whose `data` (or `results`) is an
/// array of objects.
pub(crate) fn page_times(document: &[u8]) -> Result<Vec<(String, Released)>> {
    let top: Members<'_> = serde_json::from_slice(document).map_err(invalid)?;
    let Some((_, entries)) = entries(&top)? else {
        return Ok(Vec::new());
    };
    let mut times = Vec::with_capacity(entries.len());
    for entry in entries {
        times.extend(dated(entry)?);
    }
    Ok(times)
}

/// The version a version's document is, with its release time.
///
/// # Errors
///
/// [`Error::Invalid`] if it is not a JSON object.
pub(crate) fn version_times(document: &[u8]) -> Result<Vec<(String, Released)>> {
    let raw: &RawValue = serde_json::from_slice(document).map_err(invalid)?;
    Ok(dated(raw)?.into_iter().collect())
}

/// A page without the versions in `held`, every other member as the server wrote it.
///
/// # Errors
///
/// [`Error::Invalid`] if it is not a page.
pub(crate) fn withhold_page(document: &[u8], held: &[String]) -> Result<Vec<u8>> {
    let top: Members<'_> = serde_json::from_slice(document).map_err(invalid)?;
    let Some((entries_key, entries)) = entries(&top)? else {
        return Ok(document.to_vec());
    };
    let mut kept = String::with_capacity(document.len());
    kept.push('[');
    let mut first = true;
    for entry in entries {
        let members: Members<'_> = serde_json::from_str(entry.get()).map_err(invalid)?;
        if members
            .string("version")
            .is_some_and(|version| held.contains(&version))
        {
            continue;
        }
        if !first {
            kept.push(',');
        }
        first = false;
        kept.push_str(entry.get());
    }
    kept.push(']');
    let mut out = Vec::with_capacity(document.len());
    out.push(b'{');
    for (index, (key, raw)) in top.0.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        // A string serialises without fail.
        let _ = key.serialize(&mut serde_json::Serializer::new(&mut out));
        out.push(b':');
        let value = if key == entries_key {
            kept.as_str()
        } else {
            raw.get()
        };
        out.extend_from_slice(value.as_bytes());
    }
    out.push(b'}');
    Ok(out)
}
