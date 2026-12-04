//! The hashers of the maps a request looks up, by who can choose their keys (the docs'
//! *Performance*, *Hashing*):
//!
//! - **Grown by clients** (entry keys: the hot index, pending touches, pins): hashed with
//!   `SipHash` under one random key per process, flooding-resistant as the standard library's
//!   maps are, but once per key: a [`HashedKey`] computes its hash when it is made, and the maps
//!   it keys ([`PrehashedMap`], [`PrehashedSet`]) pass that hash through instead of hashing again.
//! - **Digests** ([`cachedaddy_api::DigestMap`]): a SHA-256 output is already uniform and no
//!   client can choose one without a preimage, so 8 of its bytes are its hash.
//! - **Fixed by the configuration** (cache names, hosts, named clients): [`ConfigMap`], foldhash
//!   seeded per process; no client adds a key to these.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::{Arc, LazyLock};

use cachedaddy_api::EntryKey;

/// A key that carries its hash, computed when it was made: its [`Hash`] writes that one `u64`
/// and nothing else, which [`PassThrough`] returns as it is.
pub(crate) trait Prehashed: Hash + Eq {}

/// Hashes a [`Prehashed`] key by the hash it carries. Only such keys can name it, so a map of
/// any other key cannot take it by mistake.
pub(crate) struct PassThrough<K: Prehashed + ?Sized>(PhantomData<fn(&K)>);

impl<K: Prehashed + ?Sized> BuildHasher for PassThrough<K> {
    type Hasher = Passed;

    fn build_hasher(&self) -> Passed {
        Passed(0)
    }
}

impl<K: Prehashed + ?Sized> Default for PassThrough<K> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<K: Prehashed + ?Sized> Clone for PassThrough<K> {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl<K: Prehashed + ?Sized> fmt::Debug for PassThrough<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PassThrough")
    }
}

/// [`PassThrough`]'s hasher: the `u64` a [`Prehashed`] key writes.
#[derive(Debug)]
pub(crate) struct Passed(u64);

impl Hasher for Passed {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }

    /// Anything but one `u64` is not a [`Prehashed`] key's: a bug, caught in tests. Built
    /// without debug assertions, the bytes are still folded in, so a map stays correct.
    fn write(&mut self, bytes: &[u8]) {
        debug_assert!(false, "only a Prehashed key's hash passes through");
        for byte in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// A map keyed by [`Prehashed`] keys, which are hashed once when they are made.
pub(crate) type PrehashedMap<K, V> = HashMap<K, V, PassThrough<K>>;

/// A set of [`Prehashed`] keys.
pub(crate) type PrehashedSet<K> = HashSet<K, PassThrough<K>>;

/// The one `SipHash` key of this process's entry keys: random, as the standard library's maps'
/// are, so a client cannot choose keys that collide.
static KEYS: LazyLock<RandomState> = LazyLock::new(RandomState::new);

/// An entry key with its hash, computed once when it is made, from exactly the fields its
/// equality compares (the whole [`EntryKey`]), so equal keys hash the same.
#[derive(Clone)]
pub(crate) struct HashedKey {
    hash: u64,
    key: EntryKey,
}

impl HashedKey {
    pub(crate) fn new(key: EntryKey) -> Self {
        Self {
            hash: KEYS.hash_one(&key),
            key,
        }
    }

    pub(crate) fn into_key(self) -> EntryKey {
        self.key
    }
}

impl From<EntryKey> for HashedKey {
    fn from(key: EntryKey) -> Self {
        Self::new(key)
    }
}

impl Deref for HashedKey {
    type Target = EntryKey;

    fn deref(&self) -> &EntryKey {
        &self.key
    }
}

impl PartialEq for HashedKey {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for HashedKey {}

impl Hash for HashedKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

impl fmt::Debug for HashedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.key.fmt(f)
    }
}

impl Prehashed for HashedKey {}

/// Shared, as a pin holds it: an `Arc` hashes and compares as what it holds.
impl Prehashed for Arc<HashedKey> {}

/// A map whose keys only the configuration sets: foldhash, seeded per process.
pub(crate) type ConfigMap<K, V> = HashMap<K, V, foldhash::fast::RandomState>;

#[cfg(test)]
mod tests {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::Arc;

    use cachedaddy_api::{CacheKey, CacheName, EntryKey};

    use super::{HashedKey, PassThrough, PrehashedMap};

    fn key(cache: &str, key: &str) -> EntryKey {
        EntryKey {
            cache: CacheName::new(cache).unwrap(),
            key: CacheKey::new(key),
        }
    }

    #[test]
    fn equal_keys_made_apart_hash_the_same() {
        let a = HashedKey::new(key("npm", "react/-/react-19.0.0.tgz"));
        let b = HashedKey::new(key("npm", &format!("react/-/react-{}.tgz", "19.0.0")));
        assert_eq!(a, b);
        let build = PassThrough::<HashedKey>::default();
        assert_eq!(build.hash_one(&a), build.hash_one(&b));
        assert_eq!(build.hash_one(&a), build.hash_one(Arc::new(b.clone())));
        // And keys that differ in either field differ.
        let other = HashedKey::new(key("pypi", "react/-/react-19.0.0.tgz"));
        assert_ne!(a, other);
        assert_ne!(build.hash_one(&a), build.hash_one(&other));
        let mut map = PrehashedMap::default();
        map.insert(a, 1);
        assert_eq!(map.get(&b), Some(&1));
        assert_eq!(map.get(&other), None);
    }

    #[test]
    #[should_panic = "only a Prehashed key's hash passes through"]
    fn the_pass_through_hasher_refuses_anything_but_a_prehashed_key() {
        PassThrough::<HashedKey>::default()
            .build_hasher()
            .write(b"react/-/react-19.0.0.tgz");
    }
}
