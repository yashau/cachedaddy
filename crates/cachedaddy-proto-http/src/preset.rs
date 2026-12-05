//! Named presets: a ready set of `http` settings for a well-known upstream.
//!
//! A preset fills every key the cache leaves out; a key the cache sets replaces the preset's
//! value for that key whole (a list is not merged). `check-config` prints the expansion. Each
//! preset's URLs and redirects were checked against the upstream's documentation and its
//! answers on 2026-11-29 (the docs, *Generic HTTP*).

use std::time::Duration;

use cachedaddy_api::HumanDuration;
use serde::{Deserialize, Serialize};

use crate::config::{ClassName, GithubApi, QueryMode, Rule, Upstream, Written};
use crate::pattern::Pattern;

/// A preset's name, the cache's `preset` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Preset {
    /// GitHub's source archives, `codeload.github.com/<owner>/<repo>/<format>/<ref>` with format
    /// `tar.gz`, `zip`, `legacy.tar.gz` or `legacy.zip`: immutable when the ref is a full commit
    /// id, mutable (10 minutes) for a branch or tag. Answered directly, no redirect.
    Codeload,
    /// mise's version lists, `mise-versions.jdx.dev/data/...` (per-tool `<tool>.toml`, the
    /// `index.v1.json` index, `github/<owner>/<repo>/releases.json` and `tags.json`) and the older
    /// `/api/github/...` listings: mutable for 5 minutes. The host answers with an `ETag`.
    MiseVersions,
    /// GitHub release downloads, `github.com/<owner>/<repo>/releases/download/<tag>/<file>`:
    /// immutable, verified against the digest the release's JSON from `api.github.com` names
    /// (`github_api`), and fetched again when a revalidated JSON names another;
    /// `.../releases/latest/download/<file>` mutable (10 minutes). Each answers with a redirect to
    /// `release-assets.githubusercontent.com` (signed URLs that change every time, keyed by the
    /// client's URL): the preset's redirect host ([`Preset::redirect_hosts`]).
    GithubReleases,
    /// The GitHub REST API's release and tag listings, `api.github.com/repos/<owner>/<repo>/`
    /// `releases`, `releases/latest`, `releases/tags/<tag>` and `tags` (and the
    /// `/repositories/<id>/...` pages their `Link` fields name): mutable (5 minutes), revalidated
    /// with their `ETag`, the `Link` pointed at the cache. No other API path is served.
    GithubApi,
    /// Homebrew's JSON API, `formulae.brew.sh/api/...`: the signed `*.jws.json` files brew
    /// reads (`internal/packages.<tag>.jws.json` in brew 7; `formula.jws.json`, `cask.jws.json`
    /// and their tap migrations in brew 4), and the unsigned `formula.json`,
    /// `cask.json`, `formula/<name>.json` and `cask/<token>.json`: mutable for 5 minutes, served
    /// as upstream sent them (a rewrite would break their signatures). Analytics are not served.
    /// Bottles are OCI blobs on ghcr.io, for an `oci` cache (the docs, *Homebrew*).
    HomebrewApi,
    /// The Go vulnerability database, `vuln.go.dev`: `index/db.json`, `index/modules.json` and
    /// `index/vulns.json` mutable for 5 minutes; each report, `ID/<id>.json`, mutable for an hour
    /// (a report is amended in place, and the upstream says each file is fresh for an hour); the
    /// bulk `vulndb.zip` the same. Each as `.json` and `.json.gz` (govulncheck reads the
    /// gzipped ones), served as upstream sent them; revalidated with the `ETag`. No query, no
    /// legacy path (the docs, *Go vulnerability database*).
    GoVulndb,
    /// Julia's package servers, `pkg.julialang.org` (`JULIA_PKG_SERVER`): `/registries` (the
    /// server's current tree hash of each registry) and its `.conservative` and `.eager` forms
    /// mutable for a minute; `/registry/<uuid>/<tree hash>`, `/package/<uuid>/<tree hash>` and
    /// `/artifact/<tree hash>` immutable, as the protocol says. No query. The upstream answers
    /// from a regional `*.pkg.julialang.org`, which sends each tarball on to
    /// `storage.julialang.net`: the preset's redirect hosts ([`Preset::redirect_hosts`]). A
    /// tarball is fetched without `zstd` in `Accept-Encoding`, so it is the gzip one every Pkg
    /// reads (the docs, *Julia*).
    Julia,
    /// Playwright's browser builds, `cdn.playwright.dev` (`PLAYWRIGHT_DOWNLOAD_HOST`):
    /// `/builds/<browser>/<revision>/<zip>` and `/builds/cft/<version>/<platform>/<zip>` (Chrome
    /// for Testing), and the same files below `/dbazure/download/playwright/builds/`, every one
    /// immutable. A Chrome for Testing build is sent on to `storage.googleapis.com` and the
    /// `/dbazure/...` mirror to `playwright.download.prss.microsoft.com`: the preset's redirect
    /// hosts ([`Preset::redirect_hosts`]).
    Playwright,
}

fn patterns(texts: &[&str]) -> Vec<Pattern> {
    texts
        .iter()
        .map(|text| Pattern::new(text).expect("a preset's pattern is valid"))
        .collect()
}

fn rule(path: &str, class: ClassName, ttl: Option<Duration>) -> Rule {
    Rule {
        path: Pattern::new(path).expect("a preset's pattern is valid"),
        class,
        ttl: ttl.map(HumanDuration),
    }
}

/// codeload's archive formats.
const CODELOAD_FORMATS: [&str; 4] = ["tar.gz", "zip", "legacy.tar.gz", "legacy.zip"];

impl Preset {
    /// The settings it stands for.
    pub(crate) fn settings(self) -> Written {
        match self {
            Self::Codeload => {
                let paths: Vec<String> = CODELOAD_FORMATS
                    .iter()
                    .map(|format| format!("/*/*/{format}/**"))
                    .collect();
                let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
                Written {
                    paths: Some(patterns(&paths)),
                    rules: Some(
                        CODELOAD_FORMATS
                            .iter()
                            .map(|format| {
                                rule(
                                    &format!("/*/*/{format}/{{sha}}"),
                                    ClassName::Immutable,
                                    None,
                                )
                            })
                            .collect(),
                    ),
                    class: Some(ClassName::Mutable),
                    ttl: Some(HumanDuration(Duration::from_mins(10))),
                    group: Some(2),
                    ..Written::default()
                }
                .upstream(&["https://codeload.github.com"])
            }
            Self::MiseVersions => Written {
                paths: Some(patterns(&["/data/**", "/api/github/**"])),
                class: Some(ClassName::Mutable),
                ttl: Some(HumanDuration(Duration::from_mins(5))),
                group: Some(2),
                ..Written::default()
            }
            .upstream(&["https://mise-versions.jdx.dev"]),
            Self::GithubReleases => Written {
                paths: Some(patterns(&[
                    "/*/*/releases/download/**",
                    "/*/*/releases/latest/download/**",
                ])),
                rules: Some(vec![
                    rule("/*/*/releases/download/**", ClassName::Immutable, None),
                    rule(
                        "/*/*/releases/latest/download/**",
                        ClassName::Mutable,
                        Some(Duration::from_mins(10)),
                    ),
                ]),
                class: Some(ClassName::Mutable),
                ttl: Some(HumanDuration(Duration::from_mins(10))),
                group: Some(2),
                github_api: Some(GithubApi::Url(
                    Upstream::new("https://api.github.com").expect("a preset's API is valid"),
                )),
                ..Written::default()
            }
            .upstream(&["https://github.com"]),
            Self::GithubApi => Written {
                paths: Some(patterns(&[
                    "/repos/*/*/releases",
                    "/repos/*/*/releases/latest",
                    "/repos/*/*/releases/tags/*",
                    "/repos/*/*/tags",
                    "/repositories/*/releases",
                    "/repositories/*/tags",
                ])),
                class: Some(ClassName::Mutable),
                ttl: Some(HumanDuration(Duration::from_mins(5))),
                group: Some(3),
                rewrite_links: Some(true),
                ..Written::default()
            }
            .upstream(&["https://api.github.com"]),
            Self::HomebrewApi => Written {
                paths: Some(patterns(&[
                    "/*.jws.json",
                    "/formula.json",
                    "/cask.json",
                    "/internal/*.json",
                    "/formula/*.json",
                    "/cask/*.json",
                ])),
                class: Some(ClassName::Mutable),
                ttl: Some(HumanDuration(Duration::from_mins(5))),
                group: Some(1),
                ..Written::default()
            }
            .upstream(&["https://formulae.brew.sh/api"]),
            Self::GoVulndb => Written {
                paths: Some(patterns(&[
                    "/index/*.json",
                    "/index/*.json.gz",
                    "/ID/*.json",
                    "/ID/*.json.gz",
                    "/vulndb.zip",
                ])),
                rules: Some(vec![
                    rule("/ID/**", ClassName::Mutable, Some(Duration::from_hours(1))),
                    rule(
                        "/vulndb.zip",
                        ClassName::Mutable,
                        Some(Duration::from_hours(1)),
                    ),
                ]),
                class: Some(ClassName::Mutable),
                ttl: Some(HumanDuration(Duration::from_mins(5))),
                group: Some(1),
                ..Written::default()
            }
            .upstream(&["https://vuln.go.dev"]),
            Self::Julia => Written {
                paths: Some(patterns(&[
                    "/registries",
                    "/registries.conservative",
                    "/registries.eager",
                    "/registry/*/{sha}",
                    "/package/*/{sha}",
                    "/artifact/{sha}",
                ])),
                rules: Some(vec![
                    rule("/registry/*/{sha}", ClassName::Immutable, None),
                    rule("/package/*/{sha}", ClassName::Immutable, None),
                    rule("/artifact/{sha}", ClassName::Immutable, None),
                ]),
                class: Some(ClassName::Mutable),
                ttl: Some(HumanDuration(Duration::from_mins(1))),
                query: Some(QueryMode::Refuse),
                group: Some(1),
                ..Written::default()
            }
            .upstream(&["https://pkg.julialang.org"]),
            Self::Playwright => Written {
                paths: Some(patterns(&[
                    "/builds/**",
                    "/dbazure/download/playwright/builds/**",
                ])),
                class: Some(ClassName::Immutable),
                group: Some(2),
                ..Written::default()
            }
            .upstream(&["https://cdn.playwright.dev"]),
        }
    }

    /// Hosts a redirect from the cache's upstream may lead to, besides the upstream's own and
    /// the cache's `fetch.redirect_hosts`: where the preset's upstream is known to send its
    /// answers. pkg.julialang.org answers every request with a 301 to the regional server
    /// nearest the cache (`<region>.pkg.julialang.org`), which answers a tarball with a 302 to
    /// `storage.julialang.net`. github.com answers a release download with a 302 to a signed URL
    /// on `release-assets.githubusercontent.com` (seen on 2026-12-05, for old and new releases,
    /// by tag and through `latest/download`). cdn.playwright.dev answers a Chrome for Testing
    /// build (`/builds/cft/...`) with a 307 to `storage.googleapis.com` and anything below
    /// `/dbazure/download/playwright/` with a 307 to `playwright.download.prss.microsoft.com`; it
    /// serves its other builds itself (seen on 2026-12-05, for Playwright 1.65, 1.50 and 1.40's
    /// builds of every browser, ffmpeg and winldd).
    pub(crate) const fn redirect_hosts(self) -> &'static [&'static str] {
        match self {
            Self::Julia => &["*.pkg.julialang.org", "storage.julialang.net"],
            Self::GithubReleases => &["release-assets.githubusercontent.com"],
            Self::Playwright => &[
                "storage.googleapis.com",
                "playwright.download.prss.microsoft.com",
            ],
            Self::Codeload
            | Self::MiseVersions
            | Self::GithubApi
            | Self::HomebrewApi
            | Self::GoVulndb => &[],
        }
    }
}
