//! The rewrite of a repository's `index.yaml`: each chart version's `urls` pointed at the
//! cache, every other byte kept.
//!
//! An index can be megabytes (prometheus-community's was 6.9 MB on 2026-11-30), and it is YAML
//! (or JSON, which is YAML) holding each chart's whole `Chart.yaml`. So it is not parsed into a
//! tree and written back: a streaming parser reports each scalar with its span, the URLs under
//! `entries.<chart>[<n>].urls` are noted with their version's `digest`, and only those spans are
//! replaced, each with a double-quoted scalar (a JSON string, valid YAML in block and flow
//! style alike). The memory needed is the document and its copy.

use saphyr_parser::{Event, Parser, ScalarStyle};

/// A URL to replace: its byte range in the document and its value.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Link {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) url: String,
}

/// One chart version's links, as found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Version {
    /// The chart's name, the key it is listed under.
    pub(crate) chart: String,
    /// Its `digest`, as written, if it has one.
    pub(crate) digest: Option<String>,
    /// Its `urls`.
    pub(crate) urls: Vec<Link>,
}

/// Where a parser frame is.
#[derive(Debug)]
enum Frame {
    /// A mapping: the key of the value being read, once read.
    Map { key: Option<String> },
    /// A sequence.
    Seq,
}

/// Converts the parser's character indices to byte offsets, moving forward only.
struct Offsets<'a> {
    text: &'a str,
    chars: usize,
    bytes: usize,
}

impl Offsets<'_> {
    fn byte(&mut self, chars: usize) -> usize {
        if chars < self.chars {
            // Never happens for spans read in order; start again rather than be wrong.
            self.chars = 0;
            self.bytes = 0;
        }
        let rest = &self.text[self.bytes..];
        let mut it = rest.char_indices();
        while self.chars < chars {
            match it.next() {
                Some((_, c)) => {
                    self.chars += 1;
                    self.bytes += c.len_utf8();
                }
                None => break,
            }
        }
        self.bytes
    }
}

/// Whether the source of a scalar is its value as written: what a replacement may stand in
/// for. A plain scalar's source is its value; a quoted one's is in its quotes.
fn source_matches(source: &str, value: &str, style: ScalarStyle) -> bool {
    match style {
        ScalarStyle::Plain => source == value,
        ScalarStyle::SingleQuoted => {
            source.len() >= 2 && source.starts_with('\'') && source.ends_with('\'')
        }
        ScalarStyle::DoubleQuoted => {
            source.len() >= 2 && source.starts_with('"') && source.ends_with('"')
        }
        _ => false,
    }
}

/// The key the mapping at depth `depth` is reading a value of, if it is a mapping.
fn key(stack: &[Frame], depth: usize) -> Option<&str> {
    match stack.get(depth) {
        Some(Frame::Map { key }) => key.as_deref(),
        _ => None,
    }
}

/// Reads every chart version's links out of an index.
///
/// # Errors
///
/// A message if the document is not YAML, or its `entries` are not a mapping of sequences.
pub(crate) fn versions(text: &str) -> Result<Vec<Version>, String> {
    let mut parser = Parser::new_from_str(text);
    let mut offsets = Offsets {
        text,
        chars: 0,
        bytes: 0,
    };
    let mut stack: Vec<Frame> = Vec::new();
    let mut found = Vec::new();
    let mut current: Option<Version> = None;
    while let Some(event) = parser.next_event() {
        let (event, span) = event.map_err(|error| format!("not YAML: {error}"))?;
        // Whether this event is a mapping's key.
        let is_key = matches!(stack.last(), Some(Frame::Map { key: None }));
        match event {
            Event::Scalar(value, ..) if is_key => {
                if let Some(Frame::Map { key }) = stack.last_mut() {
                    *key = Some(value.into_owned());
                }
                continue;
            }
            Event::Scalar(value, style, ..) => {
                if let Some(version) = current.as_mut() {
                    if stack.len() == 4 && key(&stack, 3) == Some("digest") {
                        version.digest = Some(value.into_owned());
                    } else if stack.len() == 5 && key(&stack, 3) == Some("urls") {
                        let start = offsets.byte(span.start.index());
                        let end = offsets.byte(span.end.index());
                        // An empty span is a null (`-` alone), not a URL: a replacement there
                        // would follow the `-` with no space and end the document's YAML.
                        if start < end
                            && text
                                .get(start..end)
                                .is_some_and(|source| source_matches(source, &value, style))
                        {
                            version.urls.push(Link {
                                start,
                                end,
                                url: value.into_owned(),
                            });
                        }
                    }
                }
            }
            Event::MappingStart(..) => {
                // A chart version: `entries`, the chart, then an item of its list.
                if stack.len() == 3
                    && key(&stack, 0) == Some("entries")
                    && matches!(stack[2], Frame::Seq)
                    && let Some(chart) = key(&stack, 1)
                {
                    current = Some(Version {
                        chart: chart.to_owned(),
                        digest: None,
                        urls: Vec::new(),
                    });
                }
                stack.push(Frame::Map { key: None });
                continue;
            }
            Event::SequenceStart(..) => {
                stack.push(Frame::Seq);
                continue;
            }
            Event::MappingEnd => {
                stack.pop();
                if stack.len() == 3
                    && let Some(version) = current.take()
                {
                    found.push(version);
                }
            }
            Event::SequenceEnd => {
                stack.pop();
            }
            Event::Alias(_) => {}
            Event::StreamStart
            | Event::StreamEnd
            | Event::DocumentStart(_)
            | Event::DocumentEnd
            | Event::Nothing => continue,
        }
        // A value was read: its mapping waits for the next key.
        if let Some(Frame::Map { key }) = stack.last_mut() {
            *key = None;
        }
    }
    Ok(found)
}

/// The document with each link's span replaced by the double-quoted text `replace` gives for
/// it (none keeps it as it is).
pub(crate) fn rewrite(
    text: &str,
    versions: &[Version],
    mut replace: impl FnMut(&Version, &Link) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    let mut at = 0;
    let mut links: Vec<(&Version, &Link)> = versions
        .iter()
        .flat_map(|version| version.urls.iter().map(move |link| (version, link)))
        .collect();
    links.sort_by_key(|(_, link)| link.start);
    for (version, link) in links {
        if link.start < at {
            continue;
        }
        if let Some(url) = replace(version, link) {
            out.push_str(&text[at..link.start]);
            out.push_str(&serde_json::Value::String(url).to_string());
            at = link.end;
        }
    }
    out.push_str(&text[at..]);
    out
}
