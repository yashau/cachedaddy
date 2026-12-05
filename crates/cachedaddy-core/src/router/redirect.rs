//! A plain-HTTP listener's `redirect_to_https` (the docs, *TLS and listeners*): a request no
//! cache on the listener answers is sent to the same URL over HTTPS, `308` so the client keeps
//! its method and body, when a TLS listener of the same server serves that URL. The URL names
//! only a host the configuration serves over TLS, so the redirect never sends a client to a
//! name it made up; anything else stays the 404 it was.

use cachedaddy_api::Method;
use http::{HeaderValue, StatusCode, Uri, header};

use super::plain;
use crate::handler::Response;
use crate::listener::Settings;
use crate::route::{Authority, RouteTable};

/// Where a request on a plain listener with `redirect_to_https` goes: `https://<host>[:port]
/// <path>[?query]`, or `None` when the listener does not redirect, the client already used
/// HTTPS (through a trusted proxy), or no TLS listener serves the URL.
pub(super) fn location(
    routes: &RouteTable,
    settings: &Settings,
    scheme: &str,
    host: &str,
    method: Method,
    uri: &Uri,
) -> Option<String> {
    if !settings.redirect_to_https || scheme != "http" {
        return None;
    }
    let path = uri.path();
    let serves = |listener| {
        routes.route(listener, host, path).is_some()
            || (crate::docs::Doc::at(path).is_some_and(|doc| doc.on(routes.docs()))
                && matches!(method, Method::Get | Method::Head)
                && !routes.on_listener(listener, host).is_empty())
    };
    let serving: Vec<_> = routes
        .secure()
        .iter()
        .filter(|listener| serves(**listener))
        .collect();
    // The port clients know HTTPS on, when one of them listens there.
    let listener = serving
        .iter()
        .find(|listener| listener.port() == 443)
        .or_else(|| serving.first())?;
    let port = settings.https_port.unwrap_or_else(|| listener.port());
    // A TLS listener on port 0 has no port to name before it binds: `https_port` names it.
    if port == 0 {
        return None;
    }
    let named = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let authority = Authority::parse(&named, "https")?;
    let mut url = String::from("https://");
    authority.push_to(&mut url);
    url.push_str(path);
    if let Some(query) = uri.query() {
        url.push('?');
        url.push_str(query);
    }
    Some(url)
}

/// The `308` to `location`.
pub(super) fn redirect(location: &str) -> Option<Response> {
    let value = HeaderValue::from_str(location).ok()?;
    let mut response = plain(
        StatusCode::PERMANENT_REDIRECT,
        "redirect",
        format!("permanent redirect: {location}"),
    );
    response.headers_mut().insert(header::LOCATION, value);
    Some(response)
}
