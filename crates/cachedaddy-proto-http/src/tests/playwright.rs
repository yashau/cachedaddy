//! The `playwright` preset: Playwright's browser builds.

use cachedaddy_api::{Class, Headers, Method, Protocol as _, UpstreamRequest};

use super::{cache, expansion, is_not_found, plan, request, urls};
use crate::HttpConfig;

#[test]
fn playwright_expands_to_immutable_builds() {
    let printed = expansion("playwright");
    assert_eq!(
        printed,
        r#"preset = "playwright"
upstream = ["https://cdn.playwright.dev"]
paths = ["/builds/**", "/dbazure/download/playwright/builds/**"]
deny_paths = []
class = "immutable"
ttl = "10m"
negative_ttl = "1m"
query = "key"
group = 2
rewrite_links = false
rules = []
"#
    );
    let config: HttpConfig = toml::from_str(&printed).unwrap();
    assert_eq!(toml::to_string(&config).unwrap(), printed);
}

#[test]
fn playwright_serves_every_browser_build_and_nothing_else() {
    let http = cache("preset = 'playwright'");
    // What `playwright install` asks of PLAYWRIGHT_DOWNLOAD_HOST: Chrome for Testing by its
    // version (1.65), the other builds by revision (1.65, and Chromium's own builds in 1.50).
    for (path, group) in [
        (
            "/builds/cft/159.0.8154.6/linux64/chrome-linux64.zip",
            "builds/cft",
        ),
        (
            "/builds/cft/159.0.8154.6/linux64/chrome-headless-shell-linux64.zip",
            "builds/cft",
        ),
        (
            "/builds/firefox/1572/firefox-ubuntu-24.04.zip",
            "builds/firefox",
        ),
        (
            "/builds/webkit/2388/webkit-ubuntu-24.04.zip",
            "builds/webkit",
        ),
        ("/builds/ffmpeg/1013/ffmpeg-linux.zip", "builds/ffmpeg"),
        ("/builds/winldd/1007/winldd-win64.zip", "builds/winldd"),
        (
            "/builds/chromium/1155/chromium-linux.zip",
            "builds/chromium",
        ),
        (
            "/dbazure/download/playwright/builds/webkit/2388/webkit-ubuntu-24.04.zip",
            "dbazure/download",
        ),
    ] {
        for method in [Method::Get, Method::Head] {
            let plan = http.classify(&request(method, path)).unwrap();
            assert_eq!(plan.class, Class::Immutable, "{path}");
            assert_eq!(urls(&plan), [format!("https://cdn.playwright.dev{path}")]);
            assert_eq!(plan.upstreams[0].method, Method::Get, "{path}");
            assert_eq!(plan.group.as_deref(), Some(group), "{path}");
            assert!(!plan.rewrite && plan.expected_digest.is_none(), "{path}");
            assert!(!http.compressible(&plan), "{path}");
        }
    }
    for other in [
        "/",
        "/index.html",
        "/dbazure/download/playwright",
        "/dbazure/download/other/builds/x.zip",
    ] {
        assert!(is_not_found(&plan(&http, other)), "{other} was served");
    }
}

#[test]
fn playwright_follows_its_cdn_to_chrome_for_testing_and_the_mirror() {
    let upstream = UpstreamRequest {
        method: Method::Get,
        url: "https://cdn.playwright.dev/builds/cft/159.0.8154.6/linux64/chrome-linux64.zip"
            .to_owned(),
        headers: Headers::new(),
    };
    // Without `fetch.redirect_hosts`: the preset names the hosts its downloads redirect to.
    assert_eq!(
        cache("preset = 'playwright'").redirect_hosts(&upstream),
        [
            "storage.googleapis.com",
            "playwright.download.prss.microsoft.com"
        ]
    );
    // The same upstream written out names none.
    assert_eq!(
        cache("upstream = 'https://cdn.playwright.dev'\npaths = ['/builds/**']")
            .redirect_hosts(&upstream),
        [] as [&str; 0]
    );
}
