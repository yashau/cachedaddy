//! One protocol plugin under fuzz: a request classified, and a document rewritten, resolved,
//! read as a token answer or for checksums, through the plugin's whole pure interface.
//!
//! An input is text-framed so that a seed can be a real request and a real document:
//!
//! ```text
//! GET /typescript?query          request line: method and target
//! accept: application/json       the request's header fields, one per line
//! --                             (a line `--` between the parts)
//! <request body>                 git's negotiation, the Actions cache's twirp calls
//! --
//! content-type: application/json the document's header fields
//!                                (an empty line)
//! {"name": "typescript", ...}    the document: a packument, a Release file, a manifest...
//! ```
//!
//! An input that no client could send through the core (a target that is not an HTTP request
//! target, a header field hyper would refuse) is skipped, so a finding is one a client can cause.
//!
//! Invariants checked beyond "does not panic":
//! - `classify` is pure: twice on one request, the same plan.
//! - A plan's upstream URLs parse as absolute `http` or `https` URLs whose host is one the
//!   target's configuration names: no request reaches a host the operator did not configure.
//! - A plan has upstreams exactly when its class fetches (immutable, mutable, pass-through).
//! - A `dependency` is a path below the cache whose own plan is immutable or mutable, and a
//!   resolved plan is never dependent again.
//! - A rewritten document is rewritten again without error (it still parses), and one served as
//!   JSON, from a JSON document, is JSON.
//! - Under a minimum release age, a listing written without the versions released after the
//!   cutoff reads again and lists none of them.

use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use cachedaddy_api::{
    Aged, Class, Document, Factory, Freshness, Headers, Method, Plan, Protocol, Released, Request,
    Sourced,
};

use crate::split_at;

/// The line between an input's parts.
const MARKER: &[u8] = b"\n--\n";

/// The cache's URL as the client reached it, in every request.
pub const BASE_URL: &str = "https://cache.example.org/prefix";

/// A protocol plugin built from one configuration, and the hosts its upstream requests may name.
#[derive(Debug)]
pub struct Target {
    protocol: Arc<dyn Protocol>,
    hosts: Vec<&'static str>,
}

impl Target {
    /// Builds the plugin `factory` makes of `config` (TOML), whose upstream requests may go to
    /// `hosts` alone.
    ///
    /// # Panics
    ///
    /// If the configuration is refused or the factory waits on anything: a protocol factory is
    /// pure, so its future is ready when first polled.
    #[must_use]
    pub fn new<F>(factory: &F, config: &str, hosts: &[&'static str]) -> Self
    where
        F: Factory<Plugin = dyn Protocol>,
    {
        let config: F::Config = toml::from_str(config).expect("the target's configuration");
        let mut future = factory.build(config);
        let Poll::Ready(protocol) = future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("a protocol factory waited");
        };
        Self {
            protocol: protocol.expect("the target's plugin"),
            hosts: hosts.to_vec(),
        }
    }

    /// Runs one input through the plugin.
    ///
    /// # Panics
    ///
    /// When an invariant does not hold: that is the finding.
    pub fn run(&self, data: &[u8]) {
        let Some((request, document)) = parse(data) else {
            return;
        };
        let protocol = &*self.protocol;
        let _ = protocol.streams_body(&request);
        let _ = protocol.token(document.clone());
        let _ = protocol.error_document(&request.path, 404, "not found");
        let Ok(plan) = protocol.classify(&request) else {
            return;
        };
        assert_eq!(
            protocol.classify(&request).ok().as_ref(),
            Some(&plan),
            "classify is not pure"
        );
        self.check_plan(&plan);
        match plan.class {
            Class::Synthesised => {
                let _ = protocol.synthesise(&request);
            }
            Class::Write => {
                let _ = protocol.write_call(&request);
            }
            Class::Dependent => self.dependent(&request, &document),
            Class::Immutable | Class::Mutable { .. } | Class::PassThrough => {}
        }
        if plan.rewrite
            && let Ok(rewritten) = protocol.rewrite(&request, document.clone())
        {
            check_rewritten(protocol, &request, &document, rewritten);
        }
        let _ = protocol.request_checksums(&request, &plan);
        let _ = protocol.answer_checksums(&plan, &document.headers);
        for source in protocol.checksum_documents(&request, &plan) {
            let _ = protocol.document_checksums(&request, &source, document.clone());
        }
        let _ = protocol.older(&plan, &document.headers, &request.headers);
        let _ = protocol.cache_control(
            &plan,
            Freshness::Remaining(std::time::Duration::from_secs(60)),
            document.headers.get("cache-control"),
        );
        let _ = protocol.upstream_refused(&plan, 404);
        for upstream in &plan.upstreams {
            let _ = protocol.token_scope(upstream);
            let _ = protocol.redirect_hosts(upstream);
        }
        min_age(protocol, &request, &plan, &document);
    }

    fn dependent(&self, request: &Request, document: &Document) {
        let protocol = &*self.protocol;
        if let Ok(path) = protocol.dependency(request) {
            assert!(path.starts_with('/'), "dependency {path:?} is not a path");
            let (path, query) = match path.split_once('?') {
                Some((path, query)) => (path.to_owned(), Some(query.to_owned())),
                None => (path, None),
            };
            assert!(query.is_none(), "dependency {path:?} has a query");
            let of = Request {
                method: Method::Get,
                path,
                query: None,
                headers: Headers::new(),
                base_url: BASE_URL.to_owned(),
                body: Bytes::new(),
            };
            match protocol.classify(&of) {
                Ok(plan) => assert!(
                    matches!(plan.class, Class::Immutable | Class::Mutable { .. }),
                    "dependency {:?} is classified {:?}",
                    of.path,
                    plan.class
                ),
                Err(error) => panic!("dependency {:?} is refused: {error}", of.path),
            }
        }
        if let Ok(plan) = protocol.resolve(request, document.clone()) {
            assert!(
                plan.class != Class::Dependent,
                "a resolved plan is dependent"
            );
            self.check_plan(&plan);
        }
    }

    fn check_plan(&self, plan: &Plan) {
        let fetches = matches!(
            plan.class,
            Class::Immutable | Class::Mutable { .. } | Class::PassThrough
        );
        assert_eq!(
            !plan.upstreams.is_empty(),
            fetches,
            "a {:?} plan with {} upstreams",
            plan.class,
            plan.upstreams.len()
        );
        for upstream in &plan.upstreams {
            let uri: http::Uri = upstream
                .url
                .parse()
                .unwrap_or_else(|error| panic!("upstream URL {:?}: {error}", upstream.url));
            assert!(
                matches!(uri.scheme_str(), Some("http" | "https")),
                "upstream URL {:?} is not http or https",
                upstream.url
            );
            // Host names compare without case, as DNS does: `chaRts.example.org` is the host.
            let host = uri.host().unwrap_or_default();
            assert!(
                self.hosts
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(host)),
                "upstream URL {:?} names host {host:?}, which the configuration does not",
                upstream.url
            );
        }
    }
}

/// The policy's cutoff in every input: a version released after it is held. The documents'
/// release times are the fuzzer's, so they fall on both sides of it.
const CUTOFF_SECS: u64 = 1_700_000_000;

/// A minimum release age (`min_age`) over the document: its release times read, the versions
/// released after the cutoff (or at no readable time) held, and the document written without
/// them. When the document is the listing itself (no separate source), the written document
/// must read again, and list none of the versions held.
fn min_age(protocol: &dyn Protocol, request: &Request, plan: &Plan, document: &Document) {
    let Some(aged) = protocol.aged(request, plan) else {
        return;
    };
    let cutoff = std::time::UNIX_EPOCH + std::time::Duration::from_secs(CUTOFF_SECS);
    let Ok(first) = protocol.release_times(request, document, &[], cutoff) else {
        return;
    };
    // Further documents a protocol asks for are answered with this one, once.
    let sources: Vec<Sourced> = first
        .more
        .iter()
        .map(|source| Sourced {
            source: source.clone(),
            document: Some(document.clone()),
        })
        .collect();
    let releases = if sources.is_empty() {
        first
    } else {
        match protocol.release_times(request, document, &sources, cutoff) {
            Ok(releases) => releases,
            Err(_) => return,
        }
    };
    let Aged::Listing(listing) = aged else {
        return;
    };
    let held: Vec<String> = releases
        .versions
        .iter()
        .filter(|(_, released)| match released {
            Released::At(at) => *at > cutoff,
            Released::Unknown => true,
        })
        .map(|(version, _)| version.clone())
        .collect();
    let Ok(withheld) = protocol.withhold(request, document.clone(), &sources, &held) else {
        return;
    };
    if listing.source.is_some() {
        return;
    }
    let again = protocol
        .release_times(request, &withheld, &sources, cutoff)
        .unwrap_or_else(|error| panic!("a withheld listing does not read again: {error}"));
    for (version, _) in &again.versions {
        assert!(
            !held.contains(version),
            "a withheld listing still lists {version:?}, which the policy holds"
        );
    }
}

fn check_rewritten(
    protocol: &dyn Protocol,
    request: &Request,
    original: &Document,
    rewritten: Document,
) {
    // A document that was not JSON may pass through as it came: what the upstream sent.
    if serde_json::from_slice::<serde_json::Value>(&original.body).is_ok()
        && rewritten
            .headers
            .get("content-type")
            .is_some_and(|value| value.contains("json"))
    {
        assert!(
            serde_json::from_slice::<serde_json::Value>(&rewritten.body).is_ok(),
            "a rewritten document served as JSON is not JSON"
        );
    }
    if let Err(error) = protocol.rewrite(request, rewritten) {
        panic!("a rewritten document does not rewrite again: {error}");
    }
}

/// Reads an input's request and document; `None` for one no client could send.
#[must_use]
pub fn parse(data: &[u8]) -> Option<(Request, Document)> {
    let (head, rest) = split_at(data, MARKER);
    let (body, document) = split_at(rest, MARKER);
    let head = std::str::from_utf8(head).ok()?;
    let mut lines = head.split('\n');
    let (method, target) = lines.next()?.split_once(' ')?;
    let method = match method {
        "GET" => Method::Get,
        "HEAD" => Method::Head,
        "POST" => Method::Post,
        "PUT" => Method::Put,
        _ => return None,
    };
    // What hyper would take as a request target in origin form.
    if !target.starts_with('/') {
        return None;
    }
    let target: http::uri::PathAndQuery = target.parse().ok()?;
    let request = Request {
        method,
        path: target.path().to_owned(),
        query: target.query().map(str::to_owned),
        headers: fields(lines)?,
        base_url: BASE_URL.to_owned(),
        body: Bytes::copy_from_slice(body),
    };
    let (fields_text, body) = match document.strip_prefix(b"\n") {
        Some(body) => (&[][..], body),
        None => split_at(document, b"\n\n"),
    };
    let fields_text = std::str::from_utf8(fields_text).ok()?;
    let document = Document {
        headers: fields(fields_text.split('\n').filter(|line| !line.is_empty()))?,
        body: Bytes::copy_from_slice(body),
    };
    Some((request, document))
}

/// Header fields from `name: value` lines, as the core passes them on: names lowercase, values
/// text. `None` if a line is not a field hyper would accept.
fn fields<'a>(lines: impl Iterator<Item = &'a str>) -> Option<Headers> {
    let mut headers = Headers::new();
    for line in lines {
        let (name, value) = line.split_once(':')?;
        let name = http::HeaderName::from_bytes(name.as_bytes()).ok()?;
        let value = http::HeaderValue::from_str(value.trim()).ok()?;
        headers.append(name.as_str(), value.to_str().ok()?);
    }
    Some(headers)
}
