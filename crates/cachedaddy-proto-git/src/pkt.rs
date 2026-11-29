//! Reading an `upload-pack` request body: pkt-lines (gitprotocol-common), protocol v0/v1
//! negotiation (gitprotocol-pack) and protocol v2 commands (gitprotocol-v2).
//!
//! The body is read once, as it decodes, without holding it whole: each pkt-line goes to a
//! SHA-256 that names the request in the cache key, less what says who the client is rather than
//! what it asks for (`agent=`, `session-id=`), and the lines decide whether the answer may be
//! cached.

use std::io::{self, Read};

use cachedaddy_api::Digest;
use flate2::read::GzDecoder;
use sha2::{Digest as _, Sha256};

/// The most a request body may decode to before it is forwarded uncached instead of read: a
/// clone's wants are 46 bytes each, so this is over a million refs.
pub const MAX_DECODED: u64 = 64 << 20;

/// The largest pkt-line, length included (gitprotocol-common: `LARGE_PACKET_MAX`).
const MAX_PKT: usize = 65_520;

/// What a request asks for, as far as caching goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shape {
    /// A protocol v2 `ls-refs`: the refs, which move.
    LsRefs,
    /// A pack for wants with no haves, the negotiation done in this one request: a clone, a
    /// shallow or partial clone, a fetch into an empty repository (`actions/checkout`), a
    /// partial clone's fetch of missing objects. Its objects are fixed by the request.
    Pack,
    /// Anything else, forwarded uncached: why.
    Uncached(&'static str),
}

/// A request body, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Negotiation {
    /// Whether its answer may be cached, and how.
    pub shape: Shape,
    /// The SHA-256 of its pkt-lines, less the client's identity. Only for a cacheable shape.
    pub digest: Option<Digest>,
}

impl Negotiation {
    const fn uncached(why: &'static str) -> Self {
        Self {
            shape: Shape::Uncached(why),
            digest: None,
        }
    }
}

/// How the body is coded (`Content-Encoding`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coding {
    /// As is.
    Identity,
    /// gzip, as git sends a request over 1 KiB (`remote-curl.c`, `post_rpc`).
    Gzip,
}

/// One pkt-line.
#[derive(Debug, PartialEq, Eq)]
enum Pkt {
    Flush,
    Delim,
    ResponseEnd,
    Data(Vec<u8>),
}

/// Reads the next pkt-line, or `None` at the end of the body.
fn next(reader: &mut impl Read) -> io::Result<Option<Pkt>> {
    let mut head = [0u8; 4];
    let mut filled = 0;
    while filled < 4 {
        match reader.read(&mut head[filled..])? {
            0 if filled == 0 => return Ok(None),
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => filled += n,
        }
    }
    let length = std::str::from_utf8(&head)
        .ok()
        .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|hex| usize::from_str_radix(hex, 16).ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    match length {
        0 => Ok(Some(Pkt::Flush)),
        1 => Ok(Some(Pkt::Delim)),
        2 => Ok(Some(Pkt::ResponseEnd)),
        3 => Err(io::ErrorKind::InvalidData.into()),
        n if n > MAX_PKT => Err(io::ErrorKind::InvalidData.into()),
        n => {
            let mut data = vec![0u8; n - 4];
            reader.read_exact(&mut data)?;
            Ok(Some(Pkt::Data(data)))
        }
    }
}

/// A pkt-line's text without its trailing LF.
fn line(data: &[u8]) -> &[u8] {
    data.strip_suffix(b"\n").unwrap_or(data)
}

/// Whether a capability names the client rather than what it asks for: gitprotocol-v2 says the
/// agent string is "purely informative for statistics and debugging purposes", and a session id
/// is unique to one process.
fn identity(capability: &[u8]) -> bool {
    capability.starts_with(b"agent=") || capability.starts_with(b"session-id=")
}

/// The request's SHA-256, built one pkt-line at a time, each framed so no two sequences of lines
/// hash alike.
struct Hasher(Sha256);

impl Hasher {
    fn special(&mut self, tag: u8) {
        self.0.update([tag]);
    }

    fn data(&mut self, data: &[u8]) {
        self.0.update(b"D");
        self.0
            .update(u32::try_from(data.len()).unwrap_or(u32::MAX).to_be_bytes());
        self.0.update(data);
    }

    fn finish(self) -> Digest {
        Digest::from_bytes(self.0.finalize().into())
    }
}

/// Where a protocol v2 request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum V2 {
    Capabilities,
    Arguments,
    Ended,
}

/// What has been read so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Nothing yet.
    Start,
    /// Protocol v0 or v1: wants, shallows, deepen, filter, a flush, haves, `done`.
    V0 { done: bool },
    /// Protocol v2 `ls-refs`.
    LsRefs(V2),
    /// Protocol v2 `fetch`.
    Fetch { at: V2, done: bool, wants: bool },
}

/// Reads a request body coded as `coding`.
#[must_use]
pub fn read(body: &[u8], coding: Coding) -> Negotiation {
    match coding {
        Coding::Identity => read_from(body),
        // Read only as far as the pkt-lines go: past `MAX_DECODED` reading stops.
        Coding::Gzip => read_from(GzDecoder::new(body)),
    }
}

fn read_from(mut reader: impl Read) -> Negotiation {
    let mut hasher = Hasher(Sha256::new());
    let mut state = State::Start;
    let mut decoded: u64 = 0;
    loop {
        let pkt = match next(&mut reader) {
            Ok(Some(pkt)) => pkt,
            Ok(None) => break,
            Err(_) => return Negotiation::uncached("not a pkt-line request"),
        };
        if let Pkt::Data(data) = &pkt {
            decoded += data.len() as u64 + 4;
        }
        if decoded > MAX_DECODED {
            return Negotiation::uncached("the request is too large to read");
        }
        state = match step(state, &pkt, &mut hasher) {
            Ok(state) => state,
            Err(why) => return Negotiation::uncached(why),
        };
    }
    let shape = match state {
        State::LsRefs(V2::Ended) => Shape::LsRefs,
        State::V0 { done: true }
        | State::Fetch {
            at: V2::Ended,
            done: true,
            wants: true,
        } => Shape::Pack,
        State::Start => return Negotiation::uncached("an empty request"),
        _ => return Negotiation::uncached("a negotiation round"),
    };
    Negotiation {
        shape,
        digest: Some(hasher.finish()),
    }
}

/// One pkt-line read in `state`, hashed unless it names the client.
fn step(state: State, pkt: &Pkt, hasher: &mut Hasher) -> Result<State, &'static str> {
    let data = match pkt {
        Pkt::Data(data) => line(data),
        Pkt::Flush => {
            hasher.special(b'F');
            return v2_flush(state);
        }
        Pkt::Delim => {
            hasher.special(b'L');
            return match state {
                State::LsRefs(V2::Capabilities) => Ok(State::LsRefs(V2::Arguments)),
                State::Fetch {
                    at: V2::Capabilities,
                    done,
                    wants,
                } => Ok(State::Fetch {
                    at: V2::Arguments,
                    done,
                    wants,
                }),
                _ => Err("an unexpected delimiter"),
            };
        }
        Pkt::ResponseEnd => return Err("an unexpected response end"),
    };
    match state {
        State::Start => first(data, hasher),
        State::V0 { done } => {
            if data.starts_with(b"have ") {
                return Err("a fetch with haves");
            }
            if data.starts_with(b"deepen-not ") {
                // A ref name, resolved by the server as it is now.
                return Err("deepen-not names a ref");
            }
            hasher.data(data);
            Ok(State::V0 {
                done: done || data == b"done",
            })
        }
        State::LsRefs(V2::Capabilities)
        | State::Fetch {
            at: V2::Capabilities,
            ..
        } => {
            if !identity(data) {
                hasher.data(data);
            }
            Ok(state)
        }
        State::LsRefs(V2::Arguments) => {
            hasher.data(data);
            Ok(state)
        }
        State::Fetch {
            at: V2::Arguments,
            done,
            wants,
        } => {
            if data.starts_with(b"have ") {
                return Err("a fetch with haves");
            }
            for refused in [
                // A ref, resolved by the server as it is now.
                &b"want-ref "[..],
                b"deepen-not ",
                // URIs of the server's choosing in place of objects.
                b"packfile-uris ",
            ] {
                if data.starts_with(refused) {
                    return Err("an argument that names something mutable");
                }
            }
            hasher.data(data);
            Ok(State::Fetch {
                at: V2::Arguments,
                done: done || data == b"done",
                wants: wants || data.starts_with(b"want "),
            })
        }
        State::LsRefs(V2::Ended) | State::Fetch { at: V2::Ended, .. } => {
            Err("data after the request's end")
        }
    }
}

/// The request's first line: a v2 command, or a v0 first want with its capabilities.
fn first(data: &[u8], hasher: &mut Hasher) -> Result<State, &'static str> {
    if let Some(command) = data.strip_prefix(b"command=") {
        hasher.data(data);
        return match command {
            b"ls-refs" => Ok(State::LsRefs(V2::Capabilities)),
            b"fetch" => Ok(State::Fetch {
                at: V2::Capabilities,
                done: false,
                wants: false,
            }),
            _ => Err("a command other than ls-refs and fetch"),
        };
    }
    if data.starts_with(b"want ") {
        // `want <oid> <capability> <capability>...`, separated by single spaces.
        let kept: Vec<&[u8]> = data
            .split(|&b| b == b' ')
            .enumerate()
            .filter(|&(i, word)| i < 2 || !identity(word))
            .map(|(_, word)| word)
            .collect();
        hasher.data(&kept.join(&b' '));
        return Ok(State::V0 { done: false });
    }
    Err("not an upload-pack request")
}

/// A flush: the end of a v2 request, or a v0 section break.
fn v2_flush(state: State) -> Result<State, &'static str> {
    match state {
        State::Start => Err("an empty request"),
        State::V0 { .. } => Ok(state),
        State::LsRefs(V2::Ended) | State::Fetch { at: V2::Ended, .. } => {
            Err("data after the request's end")
        }
        State::LsRefs(_) => Ok(State::LsRefs(V2::Ended)),
        State::Fetch { done, wants, .. } => Ok(State::Fetch {
            at: V2::Ended,
            done,
            wants,
        }),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write as _;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::{Coding, MAX_DECODED, Negotiation, Shape, read};

    /// A body of pkt-lines: `0000`, `0001` and `0002` as given, anything else framed.
    pub(crate) fn body(lines: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for line in lines {
            if matches!(*line, "0000" | "0001" | "0002") {
                out.extend_from_slice(line.as_bytes());
            } else {
                out.extend_from_slice(format!("{:04x}{line}", line.len() + 4).as_bytes());
            }
        }
        out
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    const OID: &str = "7fd1a60b01f91b314f59955a4e4d4e80d8edf11d";
    const OID2: &str = "b1b3f9723831141a31a1a7252a213e216ea76e56";

    /// A v2 clone as git 2.53 sends it (`GIT_TRACE_PACKET`, 2026-11-29), with this agent.
    fn v2_clone(agent: &str) -> Vec<u8> {
        body(&[
            "command=fetch\n",
            &format!("agent={agent}\n"),
            "object-format=sha1\n",
            "0001",
            "thin-pack\n",
            "no-progress\n",
            "ofs-delta\n",
            &format!("want {OID}\n"),
            &format!("want {OID2}\n"),
            "done\n",
            "0000",
        ])
    }

    /// A v0 clone as git 2.53 sends it.
    fn v0_clone(agent: &str) -> Vec<u8> {
        body(&[
            &format!(
                "want {OID} multi_ack_detailed no-done side-band-64k thin-pack no-progress ofs-delta deepen-since deepen-not agent={agent}\n"
            ),
            &format!("want {OID2}\n"),
            "0000",
            "done\n",
        ])
    }

    fn pack(negotiation: &Negotiation) -> String {
        assert_eq!(negotiation.shape, Shape::Pack, "{negotiation:?}");
        negotiation.digest.unwrap().to_string()
    }

    #[test]
    fn a_clone_is_a_pack_named_without_the_clients_agent_or_session() {
        for (one, other) in [
            (
                v2_clone("git/2.53.0-Linux"),
                v2_clone("git/2.40.1 session-id=x"),
            ),
            (v0_clone("git/2.53.0-Linux"), v0_clone("git/2.40.1")),
        ] {
            let one = read(&one, Coding::Identity);
            let other = read(&other, Coding::Identity);
            assert_eq!(pack(&one), pack(&other));
        }
        let with_session = body(&[
            "command=fetch\n",
            "agent=git/2.53.0\n",
            "session-id=abc\n",
            "object-format=sha1\n",
            "0001",
            "thin-pack\n",
            "no-progress\n",
            "ofs-delta\n",
            &format!("want {OID}\n"),
            &format!("want {OID2}\n"),
            "done\n",
            "0000",
        ]);
        assert_eq!(
            pack(&read(&with_session, Coding::Identity)),
            pack(&read(&v2_clone("x"), Coding::Identity))
        );
        // v0 and v2 bodies of the same wants are different requests.
        assert_ne!(
            pack(&read(&v0_clone("x"), Coding::Identity)),
            pack(&read(&v2_clone("x"), Coding::Identity))
        );
    }

    #[test]
    fn what_changes_the_answer_changes_the_name() {
        // A clone with no agent, so only the line each variant changes differs.
        let base = pack(&read(
            &body(&[
                "command=fetch\n",
                "object-format=sha1\n",
                "0001",
                "thin-pack\n",
                "no-progress\n",
                "ofs-delta\n",
                &format!("want {OID}\n"),
                &format!("want {OID2}\n"),
                "done\n",
                "0000",
            ]),
            Coding::Identity,
        ));
        // Fewer wants, a depth, a filter, progress wanted, another object format.
        let variants = [
            body(&[
                "command=fetch\n",
                "object-format=sha1\n",
                "0001",
                "thin-pack\n",
                "no-progress\n",
                "ofs-delta\n",
                &format!("want {OID}\n"),
                "done\n",
                "0000",
            ]),
            body(&[
                "command=fetch\n",
                "object-format=sha1\n",
                "0001",
                "thin-pack\n",
                "no-progress\n",
                "ofs-delta\n",
                "deepen 1\n",
                &format!("want {OID}\n"),
                &format!("want {OID2}\n"),
                "done\n",
                "0000",
            ]),
            body(&[
                "command=fetch\n",
                "object-format=sha1\n",
                "0001",
                "thin-pack\n",
                "no-progress\n",
                "ofs-delta\n",
                "filter blob:none\n",
                &format!("want {OID}\n"),
                &format!("want {OID2}\n"),
                "done\n",
                "0000",
            ]),
            body(&[
                "command=fetch\n",
                "object-format=sha1\n",
                "0001",
                "thin-pack\n",
                "ofs-delta\n",
                &format!("want {OID}\n"),
                &format!("want {OID2}\n"),
                "done\n",
                "0000",
            ]),
            body(&[
                "command=fetch\n",
                "object-format=sha256\n",
                "0001",
                "thin-pack\n",
                "no-progress\n",
                "ofs-delta\n",
                &format!("want {OID}\n"),
                &format!("want {OID2}\n"),
                "done\n",
                "0000",
            ]),
        ];
        let mut seen = vec![base];
        for variant in &variants {
            let name = pack(&read(variant, Coding::Identity));
            assert!(!seen.contains(&name), "{name} named twice");
            seen.push(name);
        }
    }

    #[test]
    fn a_gzip_body_is_named_as_its_decoded_lines() {
        let plain = v2_clone("git/2.53.0");
        assert_eq!(
            read(&gzip(&plain), Coding::Gzip),
            read(&plain, Coding::Identity)
        );
        // Not gzip at all, or cut short.
        assert!(matches!(
            read(&plain, Coding::Gzip).shape,
            Shape::Uncached(_)
        ));
        let zipped = gzip(&plain);
        assert!(matches!(
            read(&zipped[..zipped.len() / 2], Coding::Gzip).shape,
            Shape::Uncached(_)
        ));
    }

    #[test]
    #[cfg_attr(miri, ignore = "decodes and hashes 64 MiB, hours under Miri")]
    fn a_body_decoding_past_the_limit_is_not_read() {
        // Valid pkt-lines, highly compressible, past the limit once decoded.
        let line = format!("want {OID}\n");
        let count = usize::try_from(MAX_DECODED).unwrap() / (line.len() + 4) + 1;
        let mut lines = vec![format!(
            "want {OID} multi_ack_detailed side-band-64k ofs-delta\n"
        )];
        lines.extend(std::iter::repeat_n(line, count));
        lines.push("0000".to_owned());
        lines.push("done\n".to_owned());
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let zipped = gzip(&body(&refs));
        assert!(zipped.len() < 1 << 20, "{}", zipped.len());
        assert_eq!(
            read(&zipped, Coding::Gzip).shape,
            Shape::Uncached("the request is too large to read")
        );
    }

    #[test]
    fn ls_refs_is_named_without_the_agent() {
        let ls = |agent: &str| {
            body(&[
                "command=ls-refs\n",
                &format!("agent={agent}\n"),
                "object-format=sha1\n",
                "0001",
                "peel\n",
                "symrefs\n",
                "unborn\n",
                "ref-prefix HEAD\n",
                "ref-prefix refs/heads/\n",
                "ref-prefix refs/tags/\n",
                "0000",
            ])
        };
        let one = read(&ls("git/2.53.0"), Coding::Identity);
        assert_eq!(one.shape, Shape::LsRefs);
        assert_eq!(one, read(&ls("git/2.30.0"), Coding::Identity));
        let fewer = body(&[
            "command=ls-refs\n",
            "object-format=sha1\n",
            "0001",
            "peel\n",
            "ref-prefix HEAD\n",
            "0000",
        ]);
        assert_ne!(one.digest, read(&fewer, Coding::Identity).digest);
    }

    #[test]
    fn negotiation_rounds_and_mutable_arguments_are_not_cached() {
        let cases: [(&str, Vec<u8>); 10] = [
            (
                "v2 haves",
                body(&[
                    "command=fetch\n",
                    "0001",
                    &format!("want {OID}\n"),
                    &format!("have {OID2}\n"),
                    "done\n",
                    "0000",
                ]),
            ),
            (
                "v2 without done",
                body(&["command=fetch\n", "0001", &format!("want {OID}\n"), "0000"]),
            ),
            (
                "v2 want-ref",
                body(&[
                    "command=fetch\n",
                    "0001",
                    "want-ref refs/heads/main\n",
                    "done\n",
                    "0000",
                ]),
            ),
            (
                "v2 deepen-not",
                body(&[
                    "command=fetch\n",
                    "0001",
                    &format!("want {OID}\n"),
                    "deepen-not refs/heads/old\n",
                    "done\n",
                    "0000",
                ]),
            ),
            (
                "v2 packfile-uris",
                body(&[
                    "command=fetch\n",
                    "0001",
                    &format!("want {OID}\n"),
                    "packfile-uris https\n",
                    "done\n",
                    "0000",
                ]),
            ),
            (
                "v2 other command",
                body(&["command=bundle-uri\n", "0001", "0000"]),
            ),
            (
                "v0 haves",
                body(&[
                    &format!("want {OID} side-band-64k\n"),
                    "0000",
                    &format!("have {OID2}\n"),
                    "done\n",
                ]),
            ),
            (
                "v0 round without done",
                body(&[&format!("want {OID} side-band-64k\n"), "0000"]),
            ),
            (
                "v0 deepen-not",
                body(&[
                    &format!("want {OID} side-band-64k\n"),
                    "deepen-not refs/tags/v1\n",
                    "0000",
                    "done\n",
                ]),
            ),
            // git's probe before a chunked request (`remote-curl.c`, `probe_rpc`).
            ("probe", b"0000".to_vec()),
        ];
        for (name, case) in cases {
            let read = read(&case, Coding::Identity);
            assert!(matches!(read.shape, Shape::Uncached(_)), "{name}: {read:?}");
            assert_eq!(read.digest, None, "{name}");
        }
    }

    #[test]
    fn malformed_bodies_are_not_cached() {
        for case in [
            &b""[..],
            b"00",
            b"zzzzwant",
            b"0003",
            b"0010want",
            b"ffffwant",
            b"0009done\n",
            b"0002",
        ] {
            let read = read(case, Coding::Identity);
            assert!(
                matches!(read.shape, Shape::Uncached(_)),
                "{case:?}: {read:?}"
            );
        }
        // Data after a v2 request's flush.
        let mut trailing = v2_clone("a");
        trailing.extend_from_slice(b"0009done\n");
        assert!(matches!(
            read(&trailing, Coding::Identity).shape,
            Shape::Uncached(_)
        ));
    }
}
