//! A reader of msgpack (the format's spec: `msgpack/msgpack`, `spec.md`), for the two documents
//! of sharded repodata: the shard index and a shard. It borrows from the bytes and builds
//! nothing; only what is asked for is read, everything else skipped. Nesting is skipped without
//! recursion, so no input can exhaust the stack.

/// The head of one value: a scalar whole, or how many items a container holds (a map counts its
/// pairs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Head<'a> {
    Nil,
    Bool(bool),
    Uint(u64),
    Int(i64),
    Float(f64),
    Str(&'a [u8]),
    Bin(&'a [u8]),
    Array(u64),
    Map(u64),
    Ext,
}

/// A cursor over msgpack bytes. Every method answers `None` for bytes that end early or are
/// not msgpack.
#[derive(Debug, Clone)]
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(len)?;
        let taken = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(taken)
    }

    fn number(&mut self, len: usize) -> Option<u64> {
        Some(
            self.take(len)?
                .iter()
                .fold(0u64, |value, &byte| (value << 8) | u64::from(byte)),
        )
    }

    fn sized(&mut self, len: usize) -> Option<usize> {
        usize::try_from(self.number(len)?).ok()
    }

    /// Reads the next value's head; a container's items follow it.
    pub(crate) fn head(&mut self) -> Option<Head<'a>> {
        let marker = *self.take(1)?.first()?;
        Some(match marker {
            0x00..=0x7f => Head::Uint(u64::from(marker)),
            0x80..=0x8f => Head::Map(u64::from(marker & 0x0f)),
            0x90..=0x9f => Head::Array(u64::from(marker & 0x0f)),
            0xa0..=0xbf => Head::Str(self.take(usize::from(marker & 0x1f))?),
            0xc0 => Head::Nil,
            0xc2 => Head::Bool(false),
            0xc3 => Head::Bool(true),
            0xc4 => Head::Bin(self.sized_take(1)?),
            0xc5 => Head::Bin(self.sized_take(2)?),
            0xc6 => Head::Bin(self.sized_take(4)?),
            0xc7 => self.ext_sized(1)?,
            0xc8 => self.ext_sized(2)?,
            0xc9 => self.ext_sized(4)?,
            0xca => Head::Float(f64::from(f32::from_bits(
                u32::try_from(self.number(4)?).ok()?,
            ))),
            0xcb => Head::Float(f64::from_bits(self.number(8)?)),
            0xcc => Head::Uint(self.number(1)?),
            0xcd => Head::Uint(self.number(2)?),
            0xce => Head::Uint(self.number(4)?),
            0xcf => Head::Uint(self.number(8)?),
            0xd0 => Head::Int(i64::from(i8::from_be_bytes(self.array()?))),
            0xd1 => Head::Int(i64::from(i16::from_be_bytes(self.array()?))),
            0xd2 => Head::Int(i64::from(i32::from_be_bytes(self.array()?))),
            0xd3 => Head::Int(i64::from_be_bytes(self.array()?)),
            0xd4 => self.ext(1)?,
            0xd5 => self.ext(2)?,
            0xd6 => self.ext(4)?,
            0xd7 => self.ext(8)?,
            0xd8 => self.ext(16)?,
            0xd9 => Head::Str(self.sized_take(1)?),
            0xda => Head::Str(self.sized_take(2)?),
            0xdb => Head::Str(self.sized_take(4)?),
            0xdc => Head::Array(self.number(2)?),
            0xdd => Head::Array(self.number(4)?),
            0xde => Head::Map(self.number(2)?),
            0xdf => Head::Map(self.number(4)?),
            0xe0..=0xff => Head::Int(i64::from(i8::from_be_bytes([marker]))),
            // 0xc1 is never used.
            0xc1 => return None,
        })
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn sized_take(&mut self, len: usize) -> Option<&'a [u8]> {
        let size = self.sized(len)?;
        self.take(size)
    }

    /// An extension of a fixed size: its type byte and its data.
    fn ext(&mut self, len: usize) -> Option<Head<'a>> {
        self.take(1 + len)?;
        Some(Head::Ext)
    }

    /// An extension with a size field: the size, its type byte and its data.
    fn ext_sized(&mut self, len: usize) -> Option<Head<'a>> {
        let size = self.sized(len)?;
        self.take(1)?;
        self.take(size)?;
        Some(Head::Ext)
    }

    /// Skips one whole value, containers with everything in them.
    pub(crate) fn skip(&mut self) -> Option<()> {
        let mut pending: u64 = 1;
        while pending > 0 {
            pending -= 1;
            match self.head()? {
                Head::Array(items) => pending = pending.checked_add(items)?,
                Head::Map(pairs) => pending = pending.checked_add(pairs.checked_mul(2)?)?,
                _ => {}
            }
            // Each item takes a byte at least: a count past what is left is not msgpack.
            if pending > (self.bytes.len() - self.at) as u64 {
                return None;
            }
        }
        Some(())
    }

    /// The pairs of the map that comes next, if it is one: each key a string, read as UTF-8 by
    /// `each`, which reads (or skips) its value and answers whether to go on.
    pub(crate) fn map(
        &mut self,
        mut each: impl FnMut(&str, &mut Self) -> Option<bool>,
    ) -> Option<()> {
        let Head::Map(pairs) = self.head()? else {
            return None;
        };
        for _ in 0..pairs {
            let key = match self.head()? {
                Head::Str(key) => std::str::from_utf8(key).ok()?,
                _ => return None,
            };
            if !each(key, self)? {
                return Some(());
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Head, Reader};

    #[test]
    fn every_kind_of_value_is_read_or_skipped() {
        // [nil, true, false, 1, 300, -1, -200, 1.5 (f64), 0.5 (f32), "ab", bin(2), ext(1), {"k": [1]}]
        let bytes: &[u8] = &[
            0x9d, 0xc0, 0xc3, 0xc2, 0x01, 0xcd, 0x01, 0x2c, 0xff, 0xd1, 0xff, 0x38, 0xcb, 0x3f,
            0xf8, 0, 0, 0, 0, 0, 0, 0xca, 0x3f, 0x00, 0, 0, 0xa2, b'a', b'b', 0xc4, 2, 9, 9, 0xd4,
            1, 7, 0x81, 0xa1, b'k', 0x91, 0x01,
        ];
        let mut reader = Reader::new(bytes);
        assert_eq!(reader.head(), Some(Head::Array(13)));
        let heads: Vec<Head<'_>> = (0..11).map(|_| reader.head().unwrap()).collect();
        assert_eq!(
            heads,
            [
                Head::Nil,
                Head::Bool(true),
                Head::Bool(false),
                Head::Uint(1),
                Head::Uint(300),
                Head::Int(-1),
                Head::Int(-200),
                Head::Float(1.5),
                Head::Float(0.5),
                Head::Str(b"ab"),
                Head::Bin(&[9, 9]),
            ]
        );
        assert_eq!(reader.head(), Some(Head::Ext));
        let mut seen = Vec::new();
        reader
            .map(|key, value| {
                seen.push(key.to_owned());
                value.skip()?;
                Some(true)
            })
            .unwrap();
        assert_eq!(seen, ["k"]);
        assert_eq!(reader.head(), None, "nothing is left");
        let mut whole = Reader::new(bytes);
        whole.skip().unwrap();
        assert_eq!(whole.head(), None);
    }

    #[test]
    fn short_or_foreign_bytes_and_huge_counts_are_refused() {
        for bytes in [
            &[][..],
            &[0xc1],
            &[0xa3, b'a'],
            &[0xdd, 0xff, 0xff, 0xff, 0xff],
            &[0xdf, 0xff, 0xff, 0xff, 0xff, 0xc0],
            &[0xc6, 0xff, 0xff, 0xff, 0xff],
            &[0x92, 0x01],
        ] {
            assert_eq!(Reader::new(bytes).skip(), None, "{bytes:?}");
        }
        // A map whose key is not a string.
        assert_eq!(
            Reader::new(&[0x81, 0x01, 0x02]).map(|_, _| Some(true)),
            None
        );
    }
}
