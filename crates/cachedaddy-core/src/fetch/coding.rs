//! Content codings of compressible documents (design.md, *Compression*): what a client accepts,
//! and streaming encoders and decoders over a [`ByteStream`].
//!
//! Only documents a protocol marks compressible are ever encoded
//! ([`cachedaddy_api::Protocol::compressible`]); an artefact's bytes are never touched.

use async_compression::Level;
use async_compression::tokio::bufread::{
    BrotliDecoder, BrotliEncoder, GzipDecoder, GzipEncoder, ZstdDecoder, ZstdEncoder,
};
use bytes::Bytes;
use cachedaddy_api::{ByteStream, Headers};
use tokio::io::AsyncRead;
use tokio_util::io::{ReaderStream, StreamReader};

/// What a compressible document is asked of upstream with: any of the three, upstream's choice.
pub(crate) const UPSTREAM_ACCEPT: &str = "zstd, br, gzip";

/// The smallest document the other codings are derived for. Below it a coded response still
/// fits the one TCP segment the plain one does, so the saving is no round trip, and each
/// variant costs an entry and a blob.
pub(crate) const MIN_DERIVE: u64 = 1024;

/// The chunk size of a coded or decoded stream.
const CHUNK: usize = 64 * 1024;

/// The levels, chosen from measurements of real documents (design.md, *Compression*):
/// `typescript`'s abbreviated packument (8.8 MB) and `boto3`'s `PyPI` JSON page (2.3 MB) take 175 ms
/// and 49 ms at gzip 6, 18 ms and 7 ms at zstd 3, 75 ms and 34 ms at brotli 4; higher levels
/// gain a few per cent for several times the time.
const GZIP_LEVEL: i32 = 6;
const ZSTD_LEVEL: i32 = 3;
const BROTLI_LEVEL: i32 = 4;

/// What a `Content-Encoding` value says of a body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    /// No coding: the field is absent, empty or `identity`.
    Identity,
    /// One of the codings the cache serves, alone (`x-gzip` is gzip, RFC 9110 8.4.1.3).
    Coded(Coding),
    /// Anything else: another coding, or several.
    Other,
}

impl Form {
    pub(crate) fn of(content_encoding: Option<&str>) -> Self {
        let Some(value) = content_encoding.map(str::trim).filter(|v| !v.is_empty()) else {
            return Self::Identity;
        };
        match value.to_ascii_lowercase().as_str() {
            "identity" => Self::Identity,
            "zstd" => Self::Coded(Coding::Zstd),
            "br" => Self::Coded(Coding::Br),
            "gzip" | "x-gzip" => Self::Coded(Coding::Gzip),
            _ => Self::Other,
        }
    }
}

/// A content coding the cache stores and serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Coding {
    Zstd,
    Br,
    Gzip,
}

impl Coding {
    /// Every coding, in the order served when a client accepts several equally: the smallest
    /// first.
    pub(crate) const ALL: [Self; 3] = [Self::Zstd, Self::Br, Self::Gzip];

    /// Its `Content-Encoding` token.
    pub(crate) const fn token(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Br => "br",
            Self::Gzip => "gzip",
        }
    }

    /// The memory one decoder of this coding may hold: its window, at most. zstd's is bounded to
    /// 8 MiB as RFC 8878 asks of HTTP decoders, brotli's is at most 16 MiB (RFC 7932), gzip's
    /// 32 KiB; each with its buffers.
    pub(crate) const fn decoder_memory(self) -> u64 {
        match self {
            Self::Zstd => 9 << 20,
            Self::Br => 17 << 20,
            Self::Gzip => 1 << 20,
        }
    }
}

/// The codings a client's `Accept-Encoding` accepts, best first: by quality, and on a tie
/// zstd, then brotli, then gzip. `*` stands for each coding it does not name; a quality of 0
/// refuses. A request without the field gets none: RFC 9110 lets a server pick any coding then,
/// but apt sends none and decodes none.
pub(crate) fn accepted(headers: &Headers) -> Vec<Coding> {
    let mut named: [Option<u16>; 3] = [None; 3];
    let mut star = None;
    for element in headers
        .iter()
        .filter(|(name, _)| *name == "accept-encoding")
        .flat_map(|(_, value)| value.split(','))
    {
        let mut parts = element.split(';');
        let token = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let quality = parts
            .filter_map(|param| param.split_once('='))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
            .map_or(Some(1000), |(_, q)| quality(q.trim()));
        let Some(quality) = quality else { continue };
        match token.as_str() {
            "*" => star = Some(quality),
            "x-gzip" => named[2] = Some(quality),
            token => {
                if let Some(i) = Coding::ALL.iter().position(|c| c.token() == token) {
                    named[i] = Some(quality);
                }
            }
        }
    }
    let mut accepted: Vec<(u16, usize)> = named
        .iter()
        .enumerate()
        .filter_map(|(i, q)| q.or(star).filter(|q| *q > 0).map(|q| (q, i)))
        .collect();
    accepted.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    accepted.into_iter().map(|(_, i)| Coding::ALL[i]).collect()
}

/// A quality value (RFC 9110 12.4.2) in thousandths; `None` if it is not one.
fn quality(text: &str) -> Option<u16> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let thousandths = format!("{fraction:0<3}").parse::<u16>().ok()?;
    match whole {
        "0" => Some(thousandths),
        "1" if thousandths == 0 => Some(1000),
        _ => None,
    }
}

fn reader(body: ByteStream) -> StreamReader<ByteStream, Bytes> {
    StreamReader::new(body)
}

fn stream(read: impl AsyncRead + Send + 'static) -> ByteStream {
    ByteStream::new(ReaderStream::with_capacity(read, CHUNK))
}

/// `body` decoded from `coding`, as it streams. A body that fails, or does not decode, ends in
/// an error, never early.
pub(crate) fn decode(coding: Coding, body: ByteStream) -> ByteStream {
    let read = reader(body);
    match coding {
        Coding::Zstd => stream(ZstdDecoder::new_for_http(read)),
        Coding::Br => stream(BrotliDecoder::new(read)),
        Coding::Gzip => {
            // Some servers send several members; each is part of the body (RFC 1952).
            let mut decoder = GzipDecoder::new(read);
            decoder.multiple_members(true);
            stream(decoder)
        }
    }
}

/// `body` encoded with `coding`, as it streams.
pub(crate) fn encode(coding: Coding, body: ByteStream) -> ByteStream {
    let read = reader(body);
    match coding {
        Coding::Zstd => stream(ZstdEncoder::with_quality(read, Level::Precise(ZSTD_LEVEL))),
        Coding::Br => stream(BrotliEncoder::with_quality(
            read,
            Level::Precise(BROTLI_LEVEL),
        )),
        Coding::Gzip => stream(GzipEncoder::with_quality(read, Level::Precise(GZIP_LEVEL))),
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use cachedaddy_api::Headers;

    use super::{Coding, Form, accepted, decode, encode};
    use crate::fetch::stream::{next, unfold};

    fn accepts(value: &str) -> Vec<&'static str> {
        let mut headers = Headers::new();
        headers.append("accept-encoding", value);
        accepted(&headers).into_iter().map(Coding::token).collect()
    }

    #[test]
    fn a_clients_codings_are_ranked_by_quality_then_size() {
        // What the clients send: npm (minipass-fetch), pnpm 12 and uv (reqwest), pip on Python
        // 3.14 (its urllib3), containerd's layer fetches.
        assert_eq!(accepts("gzip,deflate"), ["gzip"]);
        assert_eq!(accepts("gzip, zstd"), ["zstd", "gzip"]);
        assert_eq!(accepts("gzip, deflate, zstd"), ["zstd", "gzip"]);
        assert_eq!(
            accepts("zstd;q=1.0, gzip;q=0.8, deflate;q=0.5"),
            ["zstd", "gzip"]
        );
        assert_eq!(
            accepts("br;q=0.9, gzip, zstd;q=0.1"),
            ["gzip", "br", "zstd"]
        );
        assert_eq!(accepts("*"), ["zstd", "br", "gzip"]);
        assert_eq!(accepts("*;q=0.5, gzip"), ["gzip", "zstd", "br"]);
        assert_eq!(accepts("*, br;q=0"), ["zstd", "gzip"]);
        assert_eq!(accepts("X-GZIP"), ["gzip"]);
        assert_eq!(accepts("identity"), Vec::<&str>::new());
        assert_eq!(accepts("gzip;q=0, deflate"), Vec::<&str>::new());
        assert_eq!(
            accepts("gzip;q=2, br;q=0.1234, zstd;q=x"),
            Vec::<&str>::new(),
            "bad qualities"
        );
        assert_eq!(accepted(&Headers::new()), [], "no field: identity");
    }

    #[test]
    fn content_encoding_values_name_a_coding_or_none() {
        assert_eq!(Form::of(None), Form::Identity);
        assert_eq!(Form::of(Some("identity")), Form::Identity);
        assert_eq!(Form::of(Some(" GZIP ")), Form::Coded(Coding::Gzip));
        assert_eq!(Form::of(Some("x-gzip")), Form::Coded(Coding::Gzip));
        assert_eq!(Form::of(Some("br")), Form::Coded(Coding::Br));
        assert_eq!(Form::of(Some("zstd")), Form::Coded(Coding::Zstd));
        assert_eq!(Form::of(Some("deflate")), Form::Other);
        assert_eq!(Form::of(Some("gzip, br")), Form::Other);
    }

    async fn collect(mut body: cachedaddy_api::ByteStream) -> std::io::Result<Vec<u8>> {
        let mut all = Vec::new();
        while let Some(chunk) = next(&mut body).await {
            all.extend_from_slice(&chunk?);
        }
        Ok(all)
    }

    fn chunks(document: &[u8]) -> cachedaddy_api::ByteStream {
        let pieces: Vec<Bytes> = document.chunks(1000).map(Bytes::copy_from_slice).collect();
        unfold(pieces.into_iter(), |mut pieces| async move {
            pieces.next().map(|piece| (Ok(piece), pieces))
        })
    }

    // Miri cannot call the C code of zstd (a foreign function) that this encodes through.
    #[cfg_attr(miri, ignore = "calls zstd's C library, which Miri cannot run")]
    #[tokio::test]
    async fn every_coding_round_trips_as_it_streams() {
        let document: Vec<u8> = (0..20_000u32)
            .flat_map(|i| format!("{{\"version\":\"1.{i}.0\"}},").into_bytes())
            .collect();
        for coding in Coding::ALL {
            let coded = collect(encode(coding, chunks(&document))).await.unwrap();
            assert!(
                coded.len() * 5 < document.len(),
                "{coding:?}: {}",
                coded.len()
            );
            let decoded = collect(decode(coding, chunks(&coded))).await.unwrap();
            assert!(decoded == document, "{coding:?}");
            // Cut short, it fails rather than ends.
            let short = coded[..coded.len() - 3].to_vec();
            assert!(
                collect(decode(coding, chunks(&short))).await.is_err(),
                "{coding:?}: a truncated body"
            );
        }
        // Two gzip members are one body.
        let mut two = collect(encode(Coding::Gzip, chunks(b"one ")))
            .await
            .unwrap();
        two.extend(collect(encode(Coding::Gzip, chunks(b"two"))).await.unwrap());
        assert_eq!(
            collect(decode(Coding::Gzip, chunks(&two))).await.unwrap(),
            b"one two"
        );
    }
}
