//! The forms repodata travels in (plain JSON, zstd, bzip2), read and written as streams: a
//! subdir's repodata is filtered without ever being held decoded, so what it costs in memory is
//! the document as upstream sent it and the one written from it.

use std::io::{self, BufRead, BufReader, Read, Write};

/// The most repodata may decode to: conda-forge's largest subdir decodes to about 500 MB, so
/// this only stops a document that would not end.
pub(crate) const MAX_DECODED: u64 = 4 << 30;

/// A zstd frame's largest window, as a power of two: 128 MiB, zstd's own limit for frames it
/// writes at any level (conda-forge's repodata has 4 MiB).
const WINDOW_LOG_MAX: u32 = 27;

/// The zstd level repodata is written again at: zstd's default, fast enough for a document of
/// hundreds of megabytes (a few seconds) at a size within a few percent of upstream's.
const ZSTD_LEVEL: i32 = 3;

/// A form of repodata, by its file's suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    /// `.json`.
    Plain,
    /// `.json.zst`.
    Zstd,
    /// `.json.bz2`.
    Bzip2,
}

impl Form {
    /// The form of `file`: `None` for one that is not repodata JSON.
    #[expect(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "a channel's file names are lowercase"
    )]
    pub(crate) fn of(file: &str) -> Option<Self> {
        if file.ends_with(".json") {
            Some(Self::Plain)
        } else if file.ends_with(".json.zst") {
            Some(Self::Zstd)
        } else if file.ends_with(".json.bz2") {
            Some(Self::Bzip2)
        } else {
            None
        }
    }

    /// `bytes`, decoded as a stream of at most [`MAX_DECODED`] bytes.
    pub(crate) fn reader<'a>(self, bytes: &'a [u8]) -> io::Result<Box<dyn BufRead + 'a>> {
        let decoded: Box<dyn Read + 'a> = match self {
            Self::Plain => return Ok(Box::new(Limited::new(bytes))),
            Self::Zstd => {
                let mut decoder = zstd::stream::read::Decoder::with_buffer(bytes)?;
                decoder.window_log_max(WINDOW_LOG_MAX)?;
                Box::new(decoder)
            }
            Self::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(bytes)),
        };
        Ok(Box::new(BufReader::with_capacity(
            1 << 16,
            Limited::new(decoded),
        )))
    }

    /// A writer of this form into memory, refusing to write more than `cap` bytes.
    pub(crate) fn writer(self, cap: usize) -> io::Result<Writer> {
        let out = Capped {
            bytes: Vec::new(),
            cap,
        };
        Ok(match self {
            Self::Plain => Writer::Plain(out),
            Self::Zstd => {
                let mut encoder = zstd::stream::write::Encoder::new(out, ZSTD_LEVEL)?;
                encoder.include_checksum(true)?;
                Writer::Zstd(encoder)
            }
            Self::Bzip2 => Writer::Bzip2(bzip2::write::BzEncoder::new(
                out,
                bzip2::Compression::default(),
            )),
        })
    }
}

/// A reader that fails past [`MAX_DECODED`] bytes, so a document that would not end is refused
/// rather than cut short.
struct Limited<R> {
    inner: R,
    left: u64,
}

impl<R> Limited<R> {
    const fn new(inner: R) -> Self {
        Self {
            inner,
            left: MAX_DECODED,
        }
    }
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.left = self
            .left
            .checked_sub(read as u64)
            .ok_or_else(|| io::Error::other(format!("larger than {MAX_DECODED} bytes decoded")))?;
        Ok(read)
    }
}

impl<R: BufRead> BufRead for Limited<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.left == 0 && !self.inner.fill_buf()?.is_empty() {
            return Err(io::Error::other(format!(
                "larger than {MAX_DECODED} bytes decoded"
            )));
        }
        let buf = self.inner.fill_buf()?;
        let end = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        Ok(&buf[..end])
    }

    fn consume(&mut self, amount: usize) {
        self.left = self.left.saturating_sub(amount as u64);
        self.inner.consume(amount);
    }
}

/// Bytes in memory, at most `cap` of them.
#[derive(Debug)]
pub(crate) struct Capped {
    bytes: Vec<u8>,
    cap: usize,
}

impl Write for Capped {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes.len() + buf.len() > self.cap {
            return Err(io::Error::other(format!(
                "it would be written larger than {} bytes",
                self.cap
            )));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Repodata written in one of its forms.
pub(crate) enum Writer {
    Plain(Capped),
    Zstd(zstd::stream::write::Encoder<'static, Capped>),
    Bzip2(bzip2::write::BzEncoder<Capped>),
}

impl Writer {
    /// The document, its stream ended.
    pub(crate) fn finish(self) -> io::Result<Vec<u8>> {
        Ok(match self {
            Self::Plain(out) => out.bytes,
            Self::Zstd(encoder) => encoder.finish()?.bytes,
            Self::Bzip2(encoder) => encoder.finish()?.bytes,
        })
    }
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(out) => out.write(buf),
            Self::Zstd(encoder) => encoder.write(buf),
            Self::Bzip2(encoder) => encoder.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(out) => out.flush(),
            Self::Zstd(encoder) => encoder.flush(),
            Self::Bzip2(encoder) => encoder.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};

    use super::Form;

    fn round_trip(form: Form) {
        // Small under Miri, which interprets bzip2's block sort slowly.
        let text = b"{\"packages\": {}}".repeat(if cfg!(miri) { 4 } else { 1000 });
        let mut writer = form.writer(1 << 20).unwrap();
        writer.write_all(&text).unwrap();
        let written = writer.finish().unwrap();
        let mut read = Vec::new();
        form.reader(&written)
            .unwrap()
            .read_to_end(&mut read)
            .unwrap();
        assert_eq!(read, text);
        // A cap the document cannot fit in is refused, not cut short.
        let mut small = form.writer(8).unwrap();
        let failed = small
            .write_all(&text)
            .and_then(|()| small.finish().map(|_| ()));
        assert!(failed.is_err());
    }

    #[test]
    fn forms_are_told_by_their_suffix() {
        assert_eq!(Form::of("repodata.json"), Some(Form::Plain));
        assert_eq!(Form::of("current_repodata.json.zst"), Some(Form::Zstd));
        assert_eq!(Form::of("repodata.json.bz2"), Some(Form::Bzip2));
        assert_eq!(Form::of("repodata.jlap"), None);
        round_trip(Form::Plain);
    }

    #[test]
    #[cfg_attr(miri, ignore = "zstd is a C library")]
    fn zstd_round_trips_and_its_frames_are_read_in_turn() {
        round_trip(Form::Zstd);
        // Two frames, one after the other, read as one document.
        let mut two = crate::shards::tests::zstd(b"{\"a\":");
        two.extend(crate::shards::tests::zstd(b"1}"));
        let mut read = String::new();
        Form::Zstd
            .reader(&two)
            .unwrap()
            .read_to_string(&mut read)
            .unwrap();
        assert_eq!(read, "{\"a\":1}");
    }

    #[test]
    fn bzip2_round_trips() {
        round_trip(Form::Bzip2);
    }
}
