//! A cache's minimum release age through the fetcher, with the test protocol's listings: a
//! listing is a line per version, `<version> <unix seconds>`, from the fake upstream's
//! `/rel/<version>:<seconds ago>,...`.
//!
//! - `/ml/rel/...`: a listing, filtered.
//! - `/mw/rel/...`: the same document in a short shape (the version names alone), read from
//!   `/ml/rel/...`, as npm's abbreviated packument is from the full one.
//! - `/mn/names/...`: versions without times, each dated by a further document `/mi/info/...`.
//! - `/mp/names/...`: the same, each further document planned from another one
//!   (`/x/i/pointer/mi/info/...`).
//! - `/mo/<version>/rel/...`: a listing that names one version, refused while it is held.
//! - `/mf/rel/...`: a package the policy exempts.
//! - `/mz/<version>/rel/...` and `/mg/...`: an artefact of a version of that listing, refused
//!   with 404 or 403.
//! - `/md/<version>/rel/...`: the same, dated by a listing planned from another document.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use cachedaddy_api::{
    Aged, Artefact, CacheKey, CacheName, Document, EntryKey, Error, HumanDuration, Listing,
    Released, Releases, Request, Result, Source, Sourced,
};

use super::{Harness, Setup};
use crate::min_age::{Defaults, Mode, Policy, Settings};

// ---------------------------------------------------------------------------------------------
// The test protocol's side.

/// The fake upstream's listing for `spec`: each `<version>:<seconds ago>` as `<version> <unix
/// seconds>`, `<version>:u` as `<version> ?` (no time), `!` as itself.
pub(crate) fn released(spec: &str) -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    spec.split(',')
        .map(|item| match item.split_once(':') {
            Some((version, "u")) => format!("{version} ?"),
            Some((version, ago)) => format!("{version} {}", now - ago.parse::<u64>().unwrap()),
            None => item.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The package of every test listing, but `mf`'s.
const PACKAGE: &str = "pkg";

pub(crate) fn aged(request: &Request) -> Option<Aged> {
    let path = request.path.trim_start_matches('/');
    let (kind, rest) = path.split_once('/')?;
    let listing = |source: Option<Source>, view: &str| {
        Some(Aged::Listing(Listing {
            package: PACKAGE.to_owned(),
            source,
            view: view.to_owned(),
        }))
    };
    match kind {
        "ml" | "mn" | "mp" | "mo" => listing(None, ""),
        "mw" => listing(Some(Source::path(format!("/ml/{rest}"))), "short"),
        "mf" => Some(Aged::Listing(Listing {
            package: "free-tools".to_owned(),
            source: None,
            view: String::new(),
        })),
        "mx" => {
            let mut parts = rest.splitn(3, '/');
            let (version, _, listed) = (parts.next()?, parts.next()?, parts.next()?);
            Some(Aged::Artefact(Artefact {
                package: PACKAGE.to_owned(),
                version: version.to_owned(),
                released: None,
                listing: Source::path(format!("/ml/{listed}")),
            }))
        }
        "mz" | "mg" => {
            let (version, listed) = rest.split_once('/')?;
            Some(Aged::Artefact(Artefact {
                package: PACKAGE.to_owned(),
                version: version.to_owned(),
                released: None,
                listing: Source::path(format!("/ml/{listed}")),
            }))
        }
        // Its listing's own path is in another document (`x`, `pointer`).
        "md" => {
            let (version, listed) = rest.split_once('/')?;
            Some(Aged::Artefact(Artefact {
                package: PACKAGE.to_owned(),
                version: version.to_owned(),
                released: None,
                listing: Source::path(format!("/x/i/pointer/ml/{listed}")),
            }))
        }
        _ => None,
    }
}

fn lines(document: &Document) -> Vec<String> {
    String::from_utf8_lossy(&document.body)
        .lines()
        .map(str::to_owned)
        .collect()
}

fn parse(line: &str) -> Result<(String, Released)> {
    if line == "!" {
        return Err(Error::Invalid("an unreadable listing".to_owned()));
    }
    let (version, at) = line
        .split_once(' ')
        .ok_or_else(|| Error::Invalid(format!("not a release: {line}")))?;
    let released = match at.parse::<u64>() {
        Ok(seconds) => Released::At(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
        Err(_) => Released::Unknown,
    };
    Ok((version.to_owned(), released))
}

pub(crate) fn release_times(
    request: &Request,
    document: &Document,
    sources: &[Sourced],
) -> Result<Releases> {
    let further = if request.path.starts_with("/mn/") {
        Some("/mi/info")
    } else if request.path.starts_with("/mp/") {
        Some("/x/i/pointer/mi/info")
    } else {
        None
    };
    if let Some(further) = further {
        if sources.is_empty() {
            return Ok(Releases {
                versions: Vec::new(),
                more: lines(document)
                    .iter()
                    .map(|item| Source::path(format!("{further}/{item}")))
                    .collect(),
            });
        }
        let versions = sources
            .iter()
            .map(|sourced| match &sourced.document {
                Some(document) => parse(&lines(document).concat()),
                None => Err(Error::Invalid("no info".to_owned())),
            })
            .collect::<Result<_>>()?;
        return Ok(Releases {
            versions,
            more: Vec::new(),
        });
    }
    Ok(Releases {
        versions: lines(document)
            .iter()
            .map(|line| parse(line))
            .collect::<Result<_>>()?,
        more: Vec::new(),
    })
}

pub(crate) fn withhold(request: &Request, document: Document, held: &[String]) -> Result<Document> {
    let version_of = |line: &str| line.split([' ', ':']).next().unwrap_or_default().to_owned();
    if let Some(rest) = request.path.strip_prefix("/mo/") {
        let (version, _) = rest.split_once('/').unwrap_or_default();
        if held.iter().any(|h| h == version) {
            return Err(Error::NotFound);
        }
    }
    let kept: Vec<String> = lines(&document)
        .into_iter()
        .filter(|line| !held.contains(&version_of(line)))
        .collect();
    let body = if request.path.starts_with("/mw/") {
        kept.iter()
            .map(|line| version_of(line))
            .collect::<Vec<_>>()
            .join(",")
    } else {
        kept.join("\n")
    };
    Ok(Document {
        headers: document.headers,
        body: Bytes::from(body),
    })
}

// ---------------------------------------------------------------------------------------------
// The tests.

const DAY: u64 = 86_400;

pub(crate) fn setup(age: Duration, mode: Mode) -> Setup {
    let settings = Settings {
        age: Some(HumanDuration(age)),
        mode: Some(mode),
        exempt: vec!["free-*".to_owned()],
        packages: BTreeMap::new(),
    };
    Setup {
        min_age: Policy::new(Some(&settings), &Defaults::default(), str::to_owned).map(Arc::new),
        ..Setup::default()
    }
}

async fn harness(age: Duration, mode: Mode) -> Harness {
    Harness::with(setup(age, mode)).await
}

fn versions(text: &str) -> Vec<&str> {
    text.lines()
        .map(|line| line.split(' ').next().unwrap())
        .collect()
}

#[tokio::test]
async fn a_listing_is_served_without_versions_younger_than_the_age_or_of_unknown_time() {
    let h = harness(Duration::from_secs(3 * DAY), Mode::Enforce).await;
    let path = format!("/ml/rel/1.0:{},1.1:3600,1.2:u,0.9:{}", 30 * DAY, 4 * DAY);
    let reply = h.get(&path).await;
    assert_eq!(reply.status, 200);
    assert_eq!(versions(&reply.text()), ["1.0", "0.9"]);
    assert_eq!(reply.header("content-type"), "text/plain");
    // Fresh no longer than the document, nor than the first held version takes to mature.
    let max_age: u64 = reply
        .header("cache-control")
        .strip_prefix("max-age=")
        .unwrap()
        .parse()
        .unwrap();
    assert!(max_age <= 3600 && max_age > 3500, "{max_age}");
    assert_eq!(h.metric("cachedaddy_min_age_withheld_total"), 2);
    // Warm: the same filtered bytes, nothing asked upstream, nothing counted again.
    let warm = h.get(&path).await;
    assert_eq!(warm.text(), reply.text());
    assert_eq!(h.upstream.count(&format!("/{}", &path[4..])), 1);
    assert_eq!(h.metric("cachedaddy_min_age_withheld_total"), 2);
    // Its validators answer 304, by ETag and by date.
    let etag = reply.header("etag").to_owned();
    assert!(etag.starts_with("\"sha256-"), "{etag}");
    let by_tag = h.get_with(&path, &[("if-none-match", &etag)]).await;
    assert_eq!(by_tag.status, 304);
    let modified = reply.header("last-modified").to_owned();
    let by_date = h.get_with(&path, &[("if-modified-since", &modified)]).await;
    assert_eq!(by_date.status, 304);
    // The core's own fields stay with the entry.
    assert!(
        !reply
            .headers
            .keys()
            .any(|name| name.as_str().starts_with("cachedaddy-")),
        "{:?}",
        reply.headers
    );
    h.stop().await;
}

#[tokio::test]
async fn a_held_version_appears_once_it_matures_without_asking_upstream_again() {
    let h = harness(Duration::from_secs(3), Mode::Enforce).await;
    let path = "/ml/rel/1.0:100,1.1:1";
    let young = h.get(path).await;
    assert_eq!(versions(&young.text()), ["1.0"]);
    let modified = young.header("last-modified").to_owned();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let matured = h.get(path).await;
    assert_eq!(versions(&matured.text()), ["1.0", "1.1"]);
    assert_eq!(h.upstream.count("/rel/1.0:100,1.1:1"), 1);
    // New bytes: the date a client holds no longer answers 304, and the tag changed.
    assert_ne!(matured.header("etag"), young.header("etag"));
    // `Last-Modified` has a resolution of a second; the new one is no earlier.
    let again = h
        .get_with(path, &[("if-none-match", young.header("etag"))])
        .await;
    assert_eq!(again.status, 200);
    assert!(
        httpdate::parse_http_date(matured.header("last-modified")).unwrap()
            >= httpdate::parse_http_date(&modified).unwrap()
    );
    h.stop().await;
}

#[tokio::test]
async fn a_shape_read_from_another_document_shares_its_fetch() {
    let h = harness(Duration::from_secs(3 * DAY), Mode::Enforce).await;
    let spec = format!("1.0:{},1.1:60", 10 * DAY);
    let full = h.get(&format!("/ml/rel/{spec}")).await;
    let short = h.get(&format!("/mw/rel/{spec}")).await;
    assert_eq!(versions(&full.text()), ["1.0"]);
    assert_eq!(short.text(), "1.0");
    // One document upstream, two entries filtered from it.
    assert_eq!(h.upstream.count(&format!("/rel/{spec}")), 1);
    assert_ne!(full.header("etag"), short.header("etag"));
    h.stop().await;
}

#[tokio::test]
async fn further_documents_date_a_listing_and_are_fetched_once() {
    let h = harness(Duration::from_secs(3 * DAY), Mode::Enforce).await;
    let spec = format!("1.0:{},2.0:60", 9 * DAY);
    let reply = h.get(&format!("/mn/names/{spec}")).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), format!("1.0:{}", 9 * DAY));
    assert_eq!(h.upstream.count(&format!("/info/1.0:{}", 9 * DAY)), 1);
    assert_eq!(h.upstream.count("/info/2.0:60"), 1);
    // A further document that cannot be read fails the listing closed.
    let missing = h.get("/mn/names/3.0:60,missing").await;
    assert_eq!(missing.status, 502, "{}", missing.text());
    h.stop().await;
}

#[tokio::test]
async fn further_documents_may_be_planned_from_another_document() {
    let h = harness(Duration::from_secs(3 * DAY), Mode::Enforce).await;
    let spec = format!("1.0:{},2.0:60", 9 * DAY);
    let reply = h.get(&format!("/mp/names/{spec}")).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.text(), format!("1.0:{}", 9 * DAY));
    // Each document naming a further one, and each further one, fetched once.
    assert_eq!(
        h.upstream
            .count(&format!("/pointer/mi/info/1.0:{}", 9 * DAY)),
        1
    );
    assert_eq!(h.upstream.count(&format!("/info/1.0:{}", 9 * DAY)), 1);
    assert_eq!(h.upstream.count("/info/2.0:60"), 1);
    // One that names nothing is as one upstream does not have: the listing fails closed.
    let missing = h.get("/mp/names/3.0:60,missing").await;
    assert_eq!(missing.status, 502, "{}", missing.text());
    h.stop().await;
}

#[tokio::test]
async fn unreadable_times_fail_closed_with_502() {
    let h = harness(Duration::from_secs(3 * DAY), Mode::Enforce).await;
    let reply = h.get("/ml/rel/!").await;
    assert_eq!(reply.status, 502);
    assert!(reply.text().contains("min_age"), "{}", reply.text());
    // An artefact whose listing cannot be read is not served either.
    assert_eq!(h.get("/mz/1.0/rel/!").await.status, 502);
    assert_eq!(h.upstream.count("/blob/1.0"), 0);
    h.stop().await;
}

#[tokio::test]
async fn an_exempt_package_and_a_cache_without_a_policy_are_served_as_they_are() {
    let h = harness(Duration::from_secs(3 * DAY), Mode::Enforce).await;
    let reply = h.get("/mf/rel/1.0:60").await;
    assert_eq!(versions(&reply.text()), ["1.0"]);
    h.stop().await;
    let h = Harness::new().await;
    let reply = h.get("/ml/rel/1.0:60").await;
    assert_eq!(versions(&reply.text()), ["1.0"]);
    assert_eq!(h.get("/mz/1.0/rel/1.0:60").await.text(), "artefact 1.0");
    h.stop().await;
}

#[tokio::test]
async fn a_held_artefact_is_refused_and_an_old_one_served_with_its_time_recorded() {
    let h = harness(Duration::from_secs(3 * DAY), Mode::Enforce).await;
    let spec = format!("1.0:{},1.1:60", 10 * DAY);
    let refused = h.get(&format!("/mz/1.1/rel/{spec}")).await;
    assert_eq!(refused.status, 404);
    assert!(
        refused.text().contains("withheld by min_age"),
        "{}",
        refused.text()
    );
    assert_eq!(h.upstream.count("/blob/1.1"), 0);
    // Go's way: 403, so the client does not move on to another source.
    assert_eq!(h.get(&format!("/mg/1.1/rel/{spec}")).await.status, 403);
    // A version the listing does not name has no known time: held.
    assert_eq!(h.get(&format!("/mz/2.0/rel/{spec}")).await.status, 404);
    let served = h.get(&format!("/mz/1.0/rel/{spec}")).await;
    assert_eq!(served.status, 200);
    assert_eq!(served.text(), "artefact 1.0");
    assert_eq!(served.header("cachedaddy-released"), "");
    // The entry carries its release time, so a hit judges it without the listing.
    let entry = h
        .metadata
        .get_entry(EntryKey {
            cache: CacheName::new("test").unwrap(),
            key: CacheKey::new(format!("mz/1.0/rel/{spec}")),
        })
        .await
        .unwrap()
        .unwrap();
    assert!(entry.headers.get("cachedaddy-released").is_some());
    assert_eq!(h.upstream.count(&format!("/rel/{spec}")), 1);
    assert_eq!(h.metric("cachedaddy_min_age_withheld_total"), 3);
    h.stop().await;
}

#[tokio::test]
async fn an_artefact_is_dated_by_a_listing_planned_from_another_document() {
    let h = harness(Duration::from_secs(3 * DAY), Mode::Enforce).await;
    let spec = format!("1.0:{},1.1:60", 10 * DAY);
    let refused = h.get(&format!("/md/1.1/rel/{spec}")).await;
    assert_eq!(refused.status, 404, "{}", refused.text());
    assert!(
        refused.text().contains("withheld by min_age"),
        "{}",
        refused.text()
    );
    assert_eq!(h.upstream.count("/blob/1.1"), 0);
    let served = h.get(&format!("/md/1.0/rel/{spec}")).await;
    assert_eq!(served.status, 200, "{}", served.text());
    assert_eq!(served.text(), "artefact 1.0");
    // The document naming the listing and the listing, each fetched once.
    assert_eq!(h.upstream.count(&format!("/pointer/ml/rel/{spec}")), 1);
    assert_eq!(h.upstream.count(&format!("/rel/{spec}")), 1);
    h.stop().await;
}

#[tokio::test]
async fn a_listing_that_names_a_held_version_is_refused_with_the_protocols_status() {
    let h = harness(Duration::from_secs(3 * DAY), Mode::Enforce).await;
    let spec = format!("1.0:{},1.1:60", 10 * DAY);
    assert_eq!(h.get(&format!("/mo/1.1/rel/{spec}")).await.status, 404);
    assert_eq!(h.get(&format!("/mo/1.0/rel/{spec}")).await.status, 200);
    h.stop().await;
}

#[tokio::test]
async fn report_mode_serves_everything_and_counts_what_it_would_hold() {
    let h = harness(Duration::from_secs(3 * DAY), Mode::Report).await;
    let spec = format!("1.0:{},1.1:60", 10 * DAY);
    let listing = h.get(&format!("/ml/rel/{spec}")).await;
    assert_eq!(versions(&listing.text()), ["1.0", "1.1"]);
    // Judged once per change, not per request.
    let _ = h.get(&format!("/ml/rel/{spec}")).await;
    let artefact = h.get(&format!("/mz/1.1/rel/{spec}")).await;
    assert_eq!(artefact.status, 200);
    assert_eq!(artefact.text(), "artefact 1.1");
    let text = h.metrics.render().unwrap();
    let line = |what: &str| {
        text.lines()
            .find(|line| {
                line.starts_with("cachedaddy_min_age_withheld_total")
                    && line.contains(&format!("what=\"{what}\""))
                    && line.contains("mode=\"report\"")
            })
            .map(|line| line.rsplit(' ').next().unwrap().to_owned())
    };
    assert_eq!(line("version").as_deref(), Some("1"));
    assert_eq!(line("artefact").as_deref(), Some("1"));
    h.stop().await;
}
