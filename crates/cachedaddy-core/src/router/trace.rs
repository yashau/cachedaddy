//! The request's trace context, from the W3C `traceparent` header when it has a valid one, so
//! the access line and the spans join the caller's trace.

use http::HeaderMap;

use crate::telemetry;

/// The request's trace context: the W3C `traceparent`'s trace id, parent span and sampled flag
/// when it has a valid one, so the access line and the spans join the caller's trace; else a
/// new random trace id.
pub(super) struct TraceContext {
    pub(super) id: String,
    pub(super) parent: Option<String>,
    pub(super) sampled: Option<bool>,
}

/// Looked up by name, not by a string parsed into one on each request.
static TRACEPARENT: http::HeaderName = http::HeaderName::from_static("traceparent");

pub(super) fn trace_context(headers: &HeaderMap) -> TraceContext {
    let given = headers
        .get(&TRACEPARENT)
        .and_then(|v| v.to_str().ok())
        .and_then(|value| {
            let mut fields = value.split('-');
            let version = fields.next()?;
            let id = fields.next()?;
            let parent = fields.next()?;
            let flags = fields.next()?;
            let hex = |s: &str, len: usize| {
                s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            };
            (hex(version, 2)
                && version != "ff"
                && hex(id, 32)
                && id.bytes().any(|b| b != b'0')
                && hex(parent, 16)
                && parent.bytes().any(|b| b != b'0')
                && hex(flags, 2))
            .then(|| TraceContext {
                id: id.to_owned(),
                parent: Some(parent.to_owned()),
                sampled: u8::from_str_radix(flags, 16).ok().map(|f| f & 1 == 1),
            })
        });
    given.unwrap_or_else(|| TraceContext {
        id: hex_id([telemetry::random(), telemetry::random()]),
        parent: None,
        sampled: None,
    })
}

/// `parts` as 32 lowercase hex digits, as `{:016x}{:016x}` writes them.
fn hex_id(parts: [u64; 2]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut id = String::with_capacity(32);
    for part in parts {
        for shift in (0..16).rev() {
            id.push(char::from(
                HEX[usize::try_from(part >> (shift * 4) & 0xf).unwrap_or(0)],
            ));
        }
    }
    id
}

/// The request's trace id (see [`trace_context`]).
#[cfg(test)]
fn trace_id(headers: &HeaderMap) -> String {
    trace_context(headers).id
}

#[cfg(test)]
mod tests {
    use http::HeaderMap;

    use super::{hex_id, trace_id};

    #[test]
    fn ids_are_the_hex_format_writes() {
        for parts in [
            [0, 0],
            [1, u64::MAX],
            [0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210],
        ] {
            assert_eq!(hex_id(parts), format!("{:016x}{:016x}", parts[0], parts[1]));
        }
    }

    #[test]
    fn a_valid_traceparent_gives_the_trace_id() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
                .parse()
                .unwrap(),
        );
        assert_eq!(trace_id(&headers), "4bf92f3577b34da6a3ce929d0e0e4736");
    }

    #[test]
    fn otherwise_a_fresh_id_each_time() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "traceparent",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01"
                .parse()
                .unwrap(),
        );
        let first = trace_id(&headers);
        let second = trace_id(&HeaderMap::new());
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(first, second);
        assert_ne!(first, "0".repeat(32));
    }
}
