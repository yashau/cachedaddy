//! Redirects: an upstream's origin, a `Location` resolved against it, and followed only to
//! HTTPS on allowed hosts (or the protocol's), with the method a status keeps; a refused one
//! counted and warned of.

use bytes::Bytes;
use cachedaddy_api::Method;
use http::{StatusCode, Uri};

use super::{Call, Client};
use crate::fetch::attributes;
use crate::route::Route;
use crate::settings::host_matches;

/// The origin of a URL: scheme, host and port, compared to decide where credentials go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Origin {
    pub(super) scheme: String,
    pub(super) host: String,
    pub(super) port: u16,
}

/// A URI's host without the brackets of an IPv6 literal: what `server.address` and the
/// origin hold.
pub(super) fn unbracketed(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host)
}

pub(super) fn origin(uri: &Uri) -> Option<Origin> {
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let host = unbracketed(uri.host()?);
    // An IP address in its canonical form, so two spellings of one address are one origin.
    let host = host
        .parse::<std::net::IpAddr>()
        .map_or_else(|_| host.to_ascii_lowercase(), |address| address.to_string());
    Some(Origin {
        host,
        port: uri.port_u16().unwrap_or(default),
        scheme,
    })
}

/// `location` resolved against `base` (RFC 3986, enough for redirects: absolute, scheme-relative,
/// absolute-path and relative-path references).
fn resolve(base: &Uri, location: &str) -> Option<Uri> {
    if location.contains("://") {
        return location.parse().ok();
    }
    let scheme = base.scheme_str()?;
    let authority = base.authority()?.as_str();
    let text = if let Some(rest) = location.strip_prefix("//") {
        format!("{scheme}://{rest}")
    } else if location.starts_with('/') {
        format!("{scheme}://{authority}{location}")
    } else {
        let path = base.path();
        let dir = &path[..=path.rfind('/').unwrap_or(0)];
        format!("{scheme}://{authority}{dir}{location}")
    };
    text.parse().ok()
}

pub(super) fn method(method: Method) -> http::Method {
    match method {
        Method::Get => http::Method::GET,
        Method::Head => http::Method::HEAD,
        Method::Post => http::Method::POST,
        Method::Put => http::Method::PUT,
    }
}

/// The method and body the hop after a redirect of `status` sends: a 303, and a 301 or 302 of a
/// POST unless the protocol's client keeps it ([`Protocol::redirect_keeps_post`]), continue as
/// a GET without a body.
pub(super) fn as_redirected(
    call: &Call<'_>,
    status: StatusCode,
    verb: &mut http::Method,
    body: &mut Bytes,
) {
    let status = status.as_u16();
    let historical = matches!(status, 301 | 302)
        && *verb == http::Method::POST
        && !call.route.protocol.redirect_keeps_post(call.request);
    if status == 303 || historical {
        *verb = http::Method::GET;
        *body = Bytes::new();
    }
}

pub(super) fn is_redirect(status: StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

/// Where a redirect from `uri` (of origin `here`, on a request to `home`) to `location` leads,
/// if it may be followed: an HTTP or HTTPS URL, never from HTTPS to plain HTTP, on the upstream's
/// own host, one of `fetch.redirect_hosts` or one of the protocol's for this upstream
/// ([`Protocol::redirect_hosts`]).
pub(super) fn follow(
    uri: &Uri,
    here: &Origin,
    home: &Origin,
    location: &str,
    fetch: &crate::settings::Fetch,
    protocol_hosts: &[String],
) -> Result<Uri, Unfollowed> {
    let next = resolve(uri, location).ok_or_else(|| {
        Unfollowed::Refused(format!("a redirect to an unreadable location {location:?}"))
    })?;
    let target = origin(&next)
        .ok_or_else(|| Unfollowed::Refused(format!("a redirect to a non-HTTP URL {location:?}")))?;
    if here.scheme == "https" && target.scheme != "https" {
        return Err(Unfollowed::Refused(format!(
            "a redirect from HTTPS to plain HTTP ({next})"
        )));
    }
    if target.host != home.host
        && !fetch.redirect_allowed(&target.host)
        && !host_matches(protocol_hosts, &target.host)
    {
        return Err(Unfollowed::Host(target.host));
    }
    Ok(next)
}

/// Why a redirect is not followed.
#[derive(Debug)]
pub(super) enum Unfollowed {
    /// An unreadable or non-HTTP location, or a downgrade to plain HTTP.
    Refused(String),
    /// To a host that is neither the upstream's own, nor in `fetch.redirect_hosts`, nor one of
    /// the protocol's for the upstream: one the operator may mean to allow.
    Host(String),
}

impl Client {
    /// A redirect from `from` to `host` was refused for its host: counted, and warned of at
    /// most once a minute per cache and host, naming the setting that would allow it. The
    /// client's 502 says it too, but clients rarely show a body (zypper: "temporarily
    /// unaccessible"), so without this an operator would see nothing on the server.
    pub(super) fn redirect_refused(&self, route: &Route, from: &Uri, host: &str) {
        self.metrics
            .upstream
            .redirects_refused
            .add(1, &attributes(route));
        let Some(suppressed) = self.refused.due(route.name.as_str(), host) else {
            return;
        };
        tracing::warn!(
            cache = %route.name,
            host,
            from = from.host().unwrap_or_default(),
            suppressed,
            "a redirect to a host this cache may not reach was refused (the client got 502); \
             add the host to the cache's fetch.redirect_hosts to follow it"
        );
    }
}

#[cfg(test)]
mod tests {
    use http::Uri;

    use super::{follow, origin, resolve};
    use crate::settings::Fetch;

    #[test]
    fn redirects_stay_on_https_and_on_allowed_hosts() {
        let fetch = Fetch {
            redirect_hosts: vec!["*.cdn.example".to_owned()],
            ..Fetch::default()
        };
        let base: Uri = "https://registry.example/a".parse().unwrap();
        let home = origin(&base).unwrap();
        let check = |location: &str| {
            follow(&base, &home, &home, location, &fetch, &[]).map(|u| u.to_string())
        };
        assert_eq!(check("/b").unwrap(), "https://registry.example/b");
        assert_eq!(
            check("https://x.cdn.example/blob").unwrap(),
            "https://x.cdn.example/blob"
        );
        assert!(check("http://registry.example/b").is_err(), "a downgrade");
        assert!(
            check("https://cdn.example/blob").is_err(),
            "the apex is not below itself"
        );
        assert!(check("https://elsewhere.example/").is_err());
        let protocol = ["blobs.example".to_owned(), "*.storage.example".to_owned()];
        for (location, allowed) in [
            ("https://blobs.example/x", true),
            ("https://eu.storage.example/x", true),
            ("https://elsewhere.example/", false),
        ] {
            assert_eq!(
                follow(&base, &home, &home, location, &fetch, &protocol).is_ok(),
                allowed,
                "{location}: the protocol's hosts are merged with fetch.redirect_hosts"
            );
        }
        assert!(check("ftp://registry.example/b").is_err());
        let plain: Uri = "http://registry.example/a".parse().unwrap();
        let here = origin(&plain).unwrap();
        assert!(
            follow(
                &plain,
                &here,
                &home,
                "https://registry.example/b",
                &fetch,
                &[]
            )
            .is_ok(),
            "an upgrade"
        );
    }

    #[test]
    fn an_ipv6_upstream_is_one_origin_however_its_address_is_spelled() {
        let base: Uri = "http://[2001:DB8:0::1]:8080/a".parse().unwrap();
        let home = origin(&base).unwrap();
        assert_eq!(home.host, "2001:db8::1");
        let fetch = Fetch {
            redirect_hosts: vec!["2001:db8::2".to_owned()],
            ..Fetch::default()
        };
        let check = |location: &str| follow(&base, &home, &home, location, &fetch, &[]).is_ok();
        assert!(check("http://[2001:db8::1]:8080/b"), "the same host");
        assert!(check("/b"), "a path on the same host");
        assert!(
            check("http://[2001:db8:0:0::2]/b"),
            "a redirect_hosts address"
        );
        assert!(!check("http://[2001:db8::3]/b"), "another address");
    }

    #[test]
    fn redirect_locations_resolve() {
        let base: Uri = "https://a.example/x/y?q=1".parse().unwrap();
        for (location, expected) in [
            ("https://b.example/z", "https://b.example/z"),
            ("//c.example/z", "https://c.example/z"),
            ("/z?w=2", "https://a.example/z?w=2"),
            ("z", "https://a.example/x/z"),
        ] {
            assert_eq!(resolve(&base, location).unwrap().to_string(), expected);
        }
    }
}
