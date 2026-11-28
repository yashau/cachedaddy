//! A client's `Range` header (RFC 9110, section 14): one byte range, served as 206 or 416 (R20).

/// What a `Range` header asks of an object of a known size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wanted {
    /// The whole object: no `Range`, one the server ignores (several ranges, another unit, bad
    /// syntax), as RFC 9110 allows.
    Full,
    /// Bytes `start` to `end`, inclusive, within the object.
    Part {
        /// The first byte.
        start: u64,
        /// The last byte.
        end: u64,
    },
    /// No byte of the object: 416.
    Unsatisfiable,
}

/// A parsed `Range` value, before the object's size is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spec {
    /// `bytes=a-b` or `bytes=a-`.
    From {
        /// The first byte.
        start: u64,
        /// The last byte asked for, if given.
        end: Option<u64>,
    },
    /// `bytes=-n`: the last `n` bytes.
    Suffix(u64),
}

/// Parses one byte range; `None` for anything else, which is then ignored.
pub(crate) fn parse(value: &str) -> Option<Spec> {
    let ranges = value.trim().strip_prefix("bytes=")?;
    if ranges.contains(',') {
        return None;
    }
    let (first, last) = ranges.trim().split_once('-')?;
    let number = |text: &str| {
        (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<u64>().ok())
            .flatten()
    };
    if first.is_empty() {
        return number(last).map(Spec::Suffix);
    }
    let start = number(first)?;
    if last.is_empty() {
        return Some(Spec::From { start, end: None });
    }
    let end = number(last)?;
    (end >= start).then_some(Spec::From {
        start,
        end: Some(end),
    })
}

impl Spec {
    /// The bytes of an object of `size` bytes this asks for.
    pub(crate) fn resolve(self, size: u64) -> Wanted {
        match self {
            Self::From { start, .. } if start >= size => Wanted::Unsatisfiable,
            Self::From { start, end } => Wanted::Part {
                start,
                end: end.map_or(size - 1, |end| end.min(size - 1)),
            },
            Self::Suffix(0) => Wanted::Unsatisfiable,
            Self::Suffix(_) if size == 0 => Wanted::Unsatisfiable,
            Self::Suffix(len) => Wanted::Part {
                start: size.saturating_sub(len),
                end: size - 1,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Spec, Wanted, parse};

    #[test]
    fn single_ranges_parse_and_resolve() {
        let resolve = |value: &str, size| parse(value).map(|spec| spec.resolve(size));
        assert_eq!(
            resolve("bytes=0-9", 100),
            Some(Wanted::Part { start: 0, end: 9 })
        );
        assert_eq!(
            resolve("bytes=90-", 100),
            Some(Wanted::Part { start: 90, end: 99 })
        );
        assert_eq!(
            resolve("bytes=90-200", 100),
            Some(Wanted::Part { start: 90, end: 99 })
        );
        assert_eq!(
            resolve("bytes=-10", 100),
            Some(Wanted::Part { start: 90, end: 99 })
        );
        assert_eq!(
            resolve("bytes=-500", 100),
            Some(Wanted::Part { start: 0, end: 99 })
        );
        assert_eq!(resolve("bytes=100-", 100), Some(Wanted::Unsatisfiable));
        assert_eq!(resolve("bytes=-0", 100), Some(Wanted::Unsatisfiable));
        assert_eq!(resolve("bytes=0-", 0), Some(Wanted::Unsatisfiable));
    }

    #[test]
    fn other_ranges_are_ignored() {
        for value in [
            "bytes=0-1,5-6",
            "items=0-1",
            "bytes=5-1",
            "bytes=a-b",
            "bytes=-",
            "bytes=+1-2",
        ] {
            assert_eq!(parse(value), None, "{value}");
        }
        assert_eq!(
            parse("bytes=1-"),
            Some(Spec::From {
                start: 1,
                end: None
            })
        );
    }
}
