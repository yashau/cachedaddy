//! Value types shared by every configuration table, the core's and each plugin's, so a size, a
//! duration and a secret are written the same way everywhere.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A secret from configuration (a token, a password). It never appears in `Debug` output or in a
/// serialised configuration: `check-config` prints it as `"<redacted>"`, or as
/// `"<redacted, read from /path>"` when it came from a file.
///
/// Every secret setting `<key>` may instead be given as `<key>_file = "/path"`: the binary's
/// configuration loader reads the file and hands the secret over as a table of
/// [`Secret::FILE_VALUE`] and [`Secret::FILE_PATH`], which only it builds.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret {
    value: String,
    file: Option<PathBuf>,
}

impl Secret {
    /// What a secret prints as.
    pub const REDACTED: &'static str = "<redacted>";

    /// The newtype name a secret deserialises as, so a loader can tell a secret from any other
    /// setting.
    pub const NEWTYPE: &'static str = "cachedaddy::Secret";

    /// The key of a secret read from a file, in the table a loader hands over.
    pub const FILE_VALUE: &'static str = "$__cachedaddy_secret_value";

    /// The key of that file's path, in the table a loader hands over.
    pub const FILE_PATH: &'static str = "$__cachedaddy_secret_file";

    /// Wraps a secret.
    #[must_use]
    pub fn new(secret: impl Into<String>) -> Self {
        Self {
            value: secret.into(),
            file: None,
        }
    }

    /// Wraps a secret read from the file at `path`.
    #[must_use]
    pub fn from_file(secret: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            value: secret.into(),
            file: Some(path.into()),
        }
    }

    /// The secret itself, for the one place that uses it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.value
    }

    /// The file it was read from, if it was.
    #[must_use]
    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(Self::REDACTED)
    }
}

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.file {
            None => serializer.serialize_str(Self::REDACTED),
            Some(path) => {
                serializer.collect_str(&format_args!("<redacted, read from {}>", path.display()))
            }
        }
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Secret;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }

            fn visit_str<E: serde::de::Error>(self, secret: &str) -> Result<Secret, E> {
                Ok(Secret::new(secret))
            }

            fn visit_string<E: serde::de::Error>(self, secret: String) -> Result<Secret, E> {
                Ok(Secret::new(secret))
            }

            fn visit_newtype_struct<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Secret, D::Error> {
                deserializer.deserialize_any(self)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Secret, A::Error> {
                let (mut value, mut file) = (None, None);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        Secret::FILE_VALUE => value = Some(map.next_value::<String>()?),
                        Secret::FILE_PATH => file = Some(map.next_value::<String>()?),
                        _ => break,
                    }
                }
                match (value, file) {
                    (Some(value), Some(file)) => Ok(Secret::from_file(value, file)),
                    _ => Err(serde::de::Error::invalid_type(
                        serde::de::Unexpected::Map,
                        &self,
                    )),
                }
            }
        }

        deserializer.deserialize_newtype_struct(Self::NEWTYPE, Visitor)
    }
}

/// A size in bytes, written as an integer of bytes or a string with a unit: `"60GiB"`, `"16MiB"`,
/// `"500MB"`. Units: `B`, `KiB`, `MiB`, `GiB`, `TiB` (powers of 1024) and `KB`, `MB`, `GB`, `TB`
/// (powers of 1000). Printed in the largest binary unit that is exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteSize(pub u64);

const SIZE_UNITS: [(&str, u64); 9] = [
    ("TiB", 1 << 40),
    ("GiB", 1 << 30),
    ("MiB", 1 << 20),
    ("KiB", 1 << 10),
    ("TB", 1_000_000_000_000),
    ("GB", 1_000_000_000),
    ("MB", 1_000_000),
    ("KB", 1_000),
    ("B", 1),
];

impl FromStr for ByteSize {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let invalid = || {
            format!(
                "invalid size {text:?}: write bytes, or a whole number with a unit (B, KiB, MiB, GiB, TiB, KB, MB, GB, TB)"
            )
        };
        let (number, factor) = match SIZE_UNITS
            .iter()
            .find_map(|&(unit, factor)| text.strip_suffix(unit).map(|n| (n, factor)))
        {
            Some(split) => split,
            None => (text, 1),
        };
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        number
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_mul(factor))
            .map(Self)
            .ok_or_else(|| format!("size {text:?} is too large"))
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let binary = SIZE_UNITS[..4]
            .iter()
            .find(|&&(_, factor)| self.0 != 0 && self.0.is_multiple_of(factor));
        match binary {
            Some(&(unit, factor)) => write!(f, "{}{unit}", self.0 / factor),
            None => write!(f, "{}B", self.0),
        }
    }
}

impl Serialize for ByteSize {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = ByteSize;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a size: bytes, or a string such as \"60GiB\"")
            }

            fn visit_u64<E: serde::de::Error>(self, bytes: u64) -> Result<ByteSize, E> {
                Ok(ByteSize(bytes))
            }

            fn visit_i64<E: serde::de::Error>(self, bytes: i64) -> Result<ByteSize, E> {
                u64::try_from(bytes)
                    .map(ByteSize)
                    .map_err(|_| E::custom(format!("size {bytes} is negative")))
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<ByteSize, E> {
                text.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// A duration, written as a string of a whole number and a unit: `"500ms"`, `"60s"`, `"10m"`,
/// `"2h"`, `"30d"`. Printed in the largest unit that is exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HumanDuration(pub Duration);

const DURATION_UNITS: [(&str, u64); 5] = [
    ("d", 86_400_000),
    ("h", 3_600_000),
    ("ms", 1),
    ("m", 60_000),
    ("s", 1_000),
];

impl FromStr for HumanDuration {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let invalid = || {
            format!("invalid duration {text:?}: write a whole number with a unit (ms, s, m, h, d)")
        };
        let (number, millis) = DURATION_UNITS
            .iter()
            .find_map(|&(unit, millis)| text.strip_suffix(unit).map(|n| (n, millis)))
            .ok_or_else(invalid)?;
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        number
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_mul(millis))
            .map(|millis| Self(Duration::from_millis(millis)))
            .ok_or_else(|| format!("duration {text:?} is too long"))
    }
}

impl fmt::Display for HumanDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Parsed durations are whole milliseconds, far below u64::MAX of them.
        let millis = u64::try_from(self.0.as_millis()).unwrap_or(u64::MAX);
        let (unit, factor) = [
            ("d", 86_400_000),
            ("h", 3_600_000),
            ("m", 60_000),
            ("s", 1_000),
        ]
        .into_iter()
        .find(|&(_, factor)| millis != 0 && millis.is_multiple_of(factor))
        .unwrap_or(("ms", 1));
        write!(f, "{}{unit}", millis / factor)
    }
}

impl Serialize for HumanDuration {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for HumanDuration {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{ByteSize, HumanDuration, Secret};

    #[test]
    fn sizes_parse_in_binary_and_decimal_units() {
        for (text, bytes) in [
            ("0", 0),
            ("512", 512),
            ("512B", 512),
            ("16MiB", 16 << 20),
            ("60GiB", 60 << 30),
            ("2TiB", 2 << 40),
            ("1KB", 1000),
            ("500MB", 500_000_000),
        ] {
            assert_eq!(text.parse::<ByteSize>(), Ok(ByteSize(bytes)), "{text}");
        }
    }

    #[test]
    fn sizes_reject_fractions_spaces_unknown_units_and_overflow() {
        for text in [
            "",
            "GiB",
            "1.5GiB",
            "1 GiB",
            "-1",
            "10XB",
            "10gib",
            "99999999TiB",
        ] {
            assert!(text.parse::<ByteSize>().is_err(), "{text:?} was accepted");
        }
    }

    #[test]
    fn sizes_print_in_the_largest_exact_binary_unit() {
        assert_eq!(ByteSize(60 << 30).to_string(), "60GiB");
        assert_eq!(ByteSize(1536).to_string(), "1536B");
        assert_eq!(ByteSize(1000).to_string(), "1000B");
        assert_eq!(ByteSize(0).to_string(), "0B");
    }

    #[test]
    fn durations_parse_each_unit() {
        for (text, duration) in [
            ("500ms", Duration::from_millis(500)),
            ("60s", Duration::from_secs(60)),
            ("10m", Duration::from_secs(600)),
            ("2h", Duration::from_secs(7200)),
            ("30d", Duration::from_hours(720)),
        ] {
            assert_eq!(
                text.parse::<HumanDuration>(),
                Ok(HumanDuration(duration)),
                "{text}"
            );
        }
    }

    #[test]
    fn durations_need_a_unit_and_a_whole_number() {
        for text in ["", "10", "m", "1.5h", "10 m", "10w", "-1s"] {
            assert!(
                text.parse::<HumanDuration>().is_err(),
                "{text:?} was accepted"
            );
        }
    }

    #[test]
    fn durations_print_in_the_largest_exact_unit() {
        assert_eq!(HumanDuration(Duration::from_secs(600)).to_string(), "10m");
        assert_eq!(HumanDuration(Duration::from_secs(90)).to_string(), "90s");
        assert_eq!(
            HumanDuration(Duration::from_millis(1500)).to_string(),
            "1500ms"
        );
    }

    #[test]
    fn secrets_never_print() {
        let secret = Secret::new("hunter2");
        assert_eq!(format!("{secret:?}"), "<redacted>");
        assert_eq!(secret.expose(), "hunter2");
    }
}
