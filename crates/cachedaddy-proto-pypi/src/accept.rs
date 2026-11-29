//! Content negotiation between the two serialisations of a simple-repository page (PEP 691):
//! JSON (`application/vnd.pypi.simple.v1+json`) and HTML (`application/vnd.pypi.simple.v1+html`,
//! or its alias `text/html`).

/// One serialisation of a page. Each is its own cached object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Json,
    Html,
}

impl Format {
    /// The suffix of the cache key.
    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Html => "html",
        }
    }

    /// The `Accept` sent upstream for it. HTML is asked for as `text/html`, the type every HTML
    /// client accepts (pip before 22.2 refuses a page of any other type); pypi.org serves the
    /// same bytes under either HTML type. JSON falls back to HTML, since many indexes (the
    /// `PyTorch` and NVIDIA ones among them) serve only HTML; the client then gets what upstream
    /// sent, with its own `Content-Type`.
    pub(crate) const fn upstream_accept(self) -> &'static str {
        match self {
            Self::Json => {
                "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.2, text/html;q=0.01"
            }
            Self::Html => "text/html, application/vnd.pypi.simple.v1+html;q=0.1",
        }
    }

    /// The serialisation a content type names, if it names one: the versioned types, the
    /// `latest` ones, and `text/html`.
    fn of(media: &str) -> Option<Self> {
        match media {
            "application/vnd.pypi.simple.v1+json" | "application/vnd.pypi.simple.latest+json" => {
                Some(Self::Json)
            }
            "application/vnd.pypi.simple.v1+html"
            | "application/vnd.pypi.simple.latest+html"
            | "text/html" => Some(Self::Html),
            _ => None,
        }
    }
}

/// How specifically a media range matched: an exact type beats `type/*`, which beats `*/*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    Any,
    Subtype,
    Exact,
}

/// The best quality `accept` gives `format` (in thousandths), with how specific its range was.
fn quality(accept: &str, format: Format) -> Option<(Match, u16)> {
    let mut best: Option<(Match, u16)> = None;
    for range in accept.split(',') {
        let mut parts = range.split(';');
        let media = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let q = parts
            .filter_map(|param| param.split_once('='))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
            .map_or(Some(1000), |(_, value)| thousandths(value.trim()));
        let Some(q) = q else { continue };
        let matched = if media == "*/*" {
            Match::Any
        } else if let Some(main) = media.strip_suffix("/*") {
            let ours = match format {
                Format::Json => main == "application",
                Format::Html => main == "application" || main == "text",
            };
            if !ours {
                continue;
            }
            Match::Subtype
        } else if Format::of(&media) == Some(format) {
            Match::Exact
        } else {
            continue;
        };
        // The most specific range that matches decides (RFC 9110, section 12.5.1).
        if best.is_none_or(|(level, _)| matched > level) {
            best = Some((matched, q));
        } else if let Some((level, value)) = best.as_mut()
            && matched == *level
        {
            *value = (*value).max(q);
        }
    }
    best
}

/// A `q` value, `0` to `1` with up to three decimals, in thousandths.
fn thousandths(value: &str) -> Option<u16> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole: u16 = match whole {
        "0" => 0,
        "1" => 1,
        _ => return None,
    };
    let fraction: u16 = format!("{fraction:0<3}").parse().ok()?;
    let q = whole * 1000 + fraction;
    (q <= 1000).then_some(q)
}

/// The serialisation to serve: the `format` query parameter if it names one (PEP 691: it takes
/// precedence when a server supports it), else the client's `Accept`: JSON only when the client
/// prefers it strictly. HTML when nothing acceptable is offered or the client says nothing, as
/// pypi.org answers and the spec allows ("a default content type"), since every installer reads
/// HTML.
pub(crate) fn choose(accept: Option<&str>, query: Option<&str>) -> Format {
    if let Some(format) = query.and_then(format_parameter) {
        return format;
    }
    let accept = accept.unwrap_or("*/*");
    let json = quality(accept, Format::Json).filter(|&(_, q)| q > 0);
    let html = quality(accept, Format::Html).filter(|&(_, q)| q > 0);
    match (json, html) {
        // A tie is HTML, as pypi.org decides it (its offers are text/html, then the v1 HTML
        // type, then JSON, and the first of the best quality wins).
        (Some((_, json)), Some((_, html))) if json > html => Format::Json,
        (Some(_), None) => Format::Json,
        _ => Format::Html,
    }
}

/// The `format=<content type>` parameter of a query, percent-decoded (`+` read as itself or, as
/// forms write it, a space).
fn format_parameter(query: &str) -> Option<Format> {
    query.split('&').find_map(|pair| {
        let value = pair.strip_prefix("format=")?;
        let decoded = decode(value)?.replace(' ', "+").to_ascii_lowercase();
        Format::of(&decoded)
    })
}

fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::{Format, choose};

    #[test]
    fn installers_get_json() {
        // pip's and uv's Accept.
        for accept in [
            "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html; q=0.1, text/html; q=0.01",
            "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.2, text/html;q=0.01",
            "application/vnd.pypi.simple.latest+json",
        ] {
            assert_eq!(choose(Some(accept), None), Format::Json, "{accept}");
        }
    }

    #[test]
    fn html_when_asked_for_or_nothing_is_said() {
        for accept in [
            None,
            Some("*/*"),
            Some("text/html"),
            Some("application/vnd.pypi.simple.v1+html"),
            Some("application/vnd.pypi.simple.v1+json;q=0.5, text/html"),
            Some("application/*"),
            Some("image/png"),
            Some("application/vnd.pypi.simple.v1+json;q=0, */*"),
            Some("application/vnd.pypi.simple.v2+json"),
            Some("application/vnd.pypi.simple.v1+json;q=2"),
        ] {
            assert_eq!(choose(accept, None), Format::Html, "{accept:?}");
        }
    }

    #[test]
    fn the_most_specific_range_decides() {
        assert_eq!(
            choose(Some("*/*;q=0.1, application/vnd.pypi.simple.v1+json"), None),
            Format::Json
        );
        assert_eq!(
            choose(
                Some("application/vnd.pypi.simple.v1+json, text/*;q=0.5"),
                None
            ),
            Format::Json
        );
        assert_eq!(
            choose(
                Some("application/vnd.pypi.simple.v1+json;q=0.5, text/*"),
                None
            ),
            Format::Html
        );
        assert_eq!(
            choose(Some("application/vnd.pypi.simple.v1+json, */*;q=0.1"), None),
            Format::Json
        );
        // A tie is HTML, as on pypi.org.
        assert_eq!(
            choose(Some("application/vnd.pypi.simple.v1+json, */*"), None),
            Format::Html
        );
        assert_eq!(
            choose(Some("application/vnd.pypi.simple.v1+json, text/html"), None),
            Format::Html
        );
    }

    #[test]
    fn the_format_parameter_takes_precedence() {
        let html = Some("text/html");
        assert_eq!(
            choose(html, Some("format=application/vnd.pypi.simple.v1+json")),
            Format::Json
        );
        assert_eq!(
            choose(
                html,
                Some("a=1&format=application%2Fvnd.pypi.simple.v1%2Bjson")
            ),
            Format::Json
        );
        assert_eq!(
            choose(html, Some("format=application/vnd.pypi.simple.v1 json")),
            Format::Json
        );
        assert_eq!(
            choose(
                Some("application/vnd.pypi.simple.v1+json"),
                Some("format=text/html")
            ),
            Format::Html
        );
        assert_eq!(choose(html, Some("format=image/png")), Format::Html);
        assert_eq!(choose(html, Some("format=%zz")), Format::Html);
    }
}
