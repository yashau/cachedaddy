//! `[eviction]`: how the evictor runs, and the free-space mark (a percentage or a size) it
//! keeps the disk above.

use std::time::Duration;

use cachedaddy_api::{ByteSize, HumanDuration};
use serde::{Deserialize, Serialize};

/// `[eviction]`: how the evictor runs (R31). The limits themselves are `[limits] max_size` and
/// each cache's `max_size` and `max_idle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Eviction {
    /// How often every policy runs and the orphan sweep deletes what is past its grace. A commit
    /// that may push a size limit over, or a full disk, runs it sooner (at most once a second).
    pub interval: HumanDuration,
    /// Once a size limit is passed, usage is brought down to this percentage of it, so the next
    /// commits do not each evict again. From 1 to 100 (100: just under the limit).
    pub low_water: u8,
    /// How long an unreferenced blob is kept before it is deleted, if nothing refers to it again
    /// by then, while the blob store has room (see `free_space_low`).
    pub orphan_grace: HumanDuration,
    /// The shortest the orphan grace gets while the blob store is short of room (below
    /// `free_space_low`, or after a write found the disk full): then the oldest orphans go
    /// first, as soon as this old, until there is room again. With replicas it also bounds
    /// reads, as the shortest grace any sweep may use: a read from the blob store that lasts
    /// half of it is leased where every replica's sweep sees it, and the hot index serves an
    /// entry for at most a quarter of it (and a minute) before reading the metadata store again.
    /// At least 1s; an `orphan_grace` shorter than it is the floor instead. A single node (a
    /// metadata store one process holds, over a filesystem) has no floor: short of room, any
    /// orphan nothing in the process uses may go. Nor have processes sharing a filesystem store
    /// on one machine, while the store says so
    /// ([`cachedaddy_api::BlobStore::every_read_outlives_delete`]).
    pub orphan_grace_min: HumanDuration,
    /// Below this much room in the blob store, orphans are deleted before their grace is out
    /// (down to `orphan_grace_min`), oldest first, until the room is back: a percentage of the
    /// store's size (`"10%"`) or a size (`"20GiB"`). The room is what the filesystem holding the
    /// store has left; for a store that cannot tell (S3), `capacity` less what is stored. `"0%"`
    /// turns it off; a full disk still sweeps early.
    pub free_space_low: SpaceMark,
    /// The room cachedaddy never takes from the filesystem holding the blob store, whatever else
    /// fills it (other files, another process, a size limit larger than the disk): below it,
    /// writes under way are abandoned at once, their partial files removed, and no new write
    /// starts until the room is back above `free_space_low`; misses are passed through to their
    /// clients uncached meanwhile. A percentage of the filesystem's size or a size; the floor in
    /// effect is the lesser of this and half of `free_space_low` (this alone when that is off),
    /// so it always lies below the mark. It leaves the metadata store room to commit. `"0%"`
    /// turns it off.
    pub free_space_min: SpaceMark,
    /// How much the blob store may hold, orphans included, for a store that cannot report its
    /// room (an S3 bucket with a quota), or to keep a filesystem store from filling its disk: its
    /// room is then this less every stored blob's bytes (the lesser of that and the disk's own,
    /// on a filesystem). Admission closes for it as for a disk (the docs, *Never full*): short of
    /// `free_space_low` of it with nothing the sweep may free, or within `free_space_min` of it.
    /// Unset: the store's own report only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<ByteSize>,
}

impl Default for Eviction {
    fn default() -> Self {
        Self {
            interval: HumanDuration(Duration::from_mins(5)),
            low_water: 95,
            orphan_grace: HumanDuration(Duration::from_mins(10)),
            orphan_grace_min: HumanDuration(Duration::from_mins(1)),
            free_space_low: SpaceMark::Percent(10),
            free_space_min: SpaceMark::Bytes(ByteSize(1 << 30)),
            capacity: None,
        }
    }
}

impl Eviction {
    /// The shortest grace the sweep ever gives an orphan: `orphan_grace_min`, or `orphan_grace`
    /// if that is shorter. The bounds on reads across replicas derive from it.
    #[must_use]
    pub fn grace_floor(&self) -> Duration {
        self.orphan_grace_min.0.min(self.orphan_grace.0)
    }

    /// The free-space floor and the mark above it, in bytes, on a filesystem of `total` bytes:
    /// `free_space_min`, at most half of `free_space_low` (see `free_space_min`), and
    /// `free_space_low`, never below the floor.
    #[must_use]
    pub fn floor_and_mark(&self, total: u64) -> (u64, u64) {
        let mark = self.free_space_low.of(total);
        let min = self.free_space_min.of(total);
        let floor = if self.free_space_low.is_off() {
            min
        } else {
            min.min(mark / 2)
        };
        (floor, mark.max(floor))
    }

    /// What is wrong with these settings, as (key within the table, message) pairs.
    #[must_use]
    pub fn problems(&self) -> Vec<(String, String)> {
        let mut problems = Vec::new();
        if self.interval.0 < Duration::from_secs(1) {
            problems.push(("interval".to_owned(), "must be at least 1s".to_owned()));
        }
        if !(1..=100).contains(&self.low_water) {
            problems.push((
                "low_water".to_owned(),
                "must be a percentage from 1 to 100".to_owned(),
            ));
        }
        if self.orphan_grace_min.0 < Duration::from_secs(1) {
            problems.push((
                "orphan_grace_min".to_owned(),
                "must be at least 1s: it is what keeps a read on another replica from losing its bytes".to_owned(),
            ));
        }
        match self.free_space_low {
            SpaceMark::Percent(percent) if percent > 50 => problems.push((
                "free_space_low".to_owned(),
                "must be a percentage from 0 to 50, or a size".to_owned(),
            )),
            SpaceMark::Bytes(mark) => {
                if let Some(capacity) = self.capacity
                    && mark >= capacity
                {
                    problems.push((
                        "free_space_low".to_owned(),
                        format!("must be less than capacity ({capacity})"),
                    ));
                }
            }
            SpaceMark::Percent(_) => {}
        }
        if matches!(self.free_space_min, SpaceMark::Percent(percent) if percent > 50) {
            problems.push((
                "free_space_min".to_owned(),
                "must be a percentage from 0 to 50, or a size".to_owned(),
            ));
        }
        if self.capacity == Some(ByteSize(0)) {
            problems.push((
                "capacity".to_owned(),
                "must be more than 0 (leave it out for none)".to_owned(),
            ));
        }
        problems
    }
}

/// How little room is too little: a percentage of the whole, or a size. Written `"10%"` (a whole
/// number from 0 to 50) or as a size (`"20GiB"`, or bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceMark {
    /// A percentage of the store's size (or `capacity`).
    Percent(u8),
    /// A size.
    Bytes(ByteSize),
}

impl SpaceMark {
    /// The mark in bytes, for a store of `total` bytes; zero when off.
    #[must_use]
    pub fn of(self, total: u64) -> u64 {
        match self {
            Self::Percent(percent) => {
                u64::try_from(u128::from(total) * u128::from(percent) / 100).unwrap_or(total)
            }
            Self::Bytes(ByteSize(bytes)) => bytes,
        }
    }

    /// Whether it is off (`"0%"` or `0`).
    #[must_use]
    pub fn is_off(self) -> bool {
        matches!(self, Self::Percent(0) | Self::Bytes(ByteSize(0)))
    }
}

impl std::str::FromStr for SpaceMark {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text.strip_suffix('%') {
            Some(number) => number
                .parse::<u8>()
                .ok()
                .filter(|_| number.bytes().all(|b| b.is_ascii_digit()))
                .map(Self::Percent)
                .ok_or_else(|| format!("invalid percentage {text:?}: write a whole number and %")),
            None => text.parse().map(Self::Bytes),
        }
    }
}

impl std::fmt::Display for SpaceMark {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Percent(percent) => write!(f, "{percent}%"),
            Self::Bytes(size) => write!(f, "{size}"),
        }
    }
}

impl Serialize for SpaceMark {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SpaceMark {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = SpaceMark;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a percentage such as \"10%\", or a size such as \"20GiB\"")
            }

            fn visit_u64<E: serde::de::Error>(self, bytes: u64) -> Result<SpaceMark, E> {
                Ok(SpaceMark::Bytes(ByteSize(bytes)))
            }

            fn visit_i64<E: serde::de::Error>(self, bytes: i64) -> Result<SpaceMark, E> {
                u64::try_from(bytes)
                    .map(|bytes| SpaceMark::Bytes(ByteSize(bytes)))
                    .map_err(|_| E::custom(format!("size {bytes} is negative")))
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<SpaceMark, E> {
                text.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}
