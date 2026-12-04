//! Names from configuration, and the cache key a protocol derives from a request.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// The longest name allowed: a DNS label's limit, so a name fits a hostname, a metric attribute
/// and an environment-override segment alike.
const MAX_NAME: usize = 63;

/// A name that breaks the naming rule: 1 to 63 characters of `a-z`, `0-9` and `-`, starting with
/// a letter.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid name {0:?}: use 1 to 63 of a-z, 0-9 and -, starting with a letter, not ending in -"
)]
pub struct InvalidName(pub String);

fn check_name(name: &str) -> Result<(), InvalidName> {
    let valid = (1..=MAX_NAME).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if valid {
        Ok(())
    } else {
        Err(InvalidName(name.to_owned()))
    }
}

/// A name is shared, not copied: a cache's name goes into the key of every entry a request looks
/// up, so a clone is a count, not an allocation.
macro_rules! name_type {
    ($(#[$doc:meta])* $ty:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $ty(Arc<str>);

        impl $ty {
            /// Checks `name` against the naming rule.
            ///
            /// # Errors
            ///
            /// [`InvalidName`] if it is empty, too long, or has a character outside
            /// `a-z`, `0-9` and `-`.
            pub fn new(name: impl Into<String>) -> Result<Self, InvalidName> {
                let name = name.into();
                check_name(&name)?;
                Ok(Self(Arc::from(name)))
            }

            /// The name as text.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $ty {
            type Error = InvalidName;

            fn try_from(name: String) -> Result<Self, InvalidName> {
                Self::new(name)
            }
        }

        impl From<$ty> for String {
            fn from(name: $ty) -> String {
                String::from(&*name.0)
            }
        }

        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

name_type! {
    /// The name of one configured cache (`[[cache]] name = "npm"`). Unique in a configuration; it
    /// labels the cache's entries, metrics and stats.
    CacheName
}

name_type! {
    /// The name of one configured plugin instance other than a cache, such as an exporter.
    /// Unique among the instances of its kind.
    InstanceName
}

/// The key a protocol derives for one cached object, unique within its cache.
///
/// Opaque to the core: it only compares and stores it. A protocol must make it stable (the same
/// request gives the same key across releases, R15) and must not let two different objects share
/// one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CacheKey(String);

impl CacheKey {
    /// Wraps a key.
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// The key as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{CacheName, InstanceName};

    #[test]
    fn a_cloned_name_shares_its_text() {
        let name = CacheName::new("npm").unwrap();
        assert_eq!(name.clone().as_str().as_ptr(), name.as_str().as_ptr());
    }

    #[test]
    fn accepts_lowercase_names_with_digits_and_dashes() {
        for name in ["npm", "pypi-torch", "a", "go2", &"a".repeat(63)] {
            assert_eq!(CacheName::new(name).unwrap().as_str(), name);
        }
    }

    #[test]
    fn rejects_names_outside_the_rule() {
        for name in [
            "",
            "Npm",
            "1npm",
            "-npm",
            "npm-",
            "npm_x",
            "np m",
            &"a".repeat(64),
        ] {
            assert!(InstanceName::new(name).is_err(), "{name:?} was accepted");
        }
    }
}
