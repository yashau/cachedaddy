//! The checks across sections, once each has parsed: listeners and the caches on them, job
//! tokens' reach, `[internal]`, TLS and ACME, client authentication, and sockets.

use cachedaddy_acme::config::{Acme, Certificate};
use cachedaddy_api::{AuthScheme, CacheName, Dns01Provider, Exporter, Protocol};
use cachedaddy_core::net::sockets_clash;
use cachedaddy_core::net::{AddrPrefix, Host, PathPrefix};
use cachedaddy_core::settings::{Admin, Internal, Listener, TlsSource};
use toml::Value;

use super::{Cache, HEADER_SIZES, Instance, Log, Named, Problem, Problems};
use crate::registry::Builder;

/// Checks the listeners' names and the caches' `listeners`, and fills in a cache's left-out
/// `listeners` with every listener's name. Returns the warnings: a cache that takes credentials
/// reachable over plain HTTP.
///
/// That is a warning, not an error: a plain listener is also how cachedaddy runs behind a
/// TLS-terminating proxy, and on a trusted network or loopback it may be what is wanted. A
/// listener with `trusted_proxies` is taken to sit behind such a proxy and is not warned about.
pub(super) fn check_listeners(
    listeners: &[Labelled<Listener>],
    caches: &mut [Labelled<(Cache, Builder<dyn Protocol>)>],
    p: &mut Problems,
) -> Vec<Problem> {
    let names: Vec<String> = listeners.iter().map(|(_, l)| l.name()).collect();
    for (i, (label, listener)) in listeners.iter().enumerate() {
        if listener.name.is_some() && names[..i].contains(&names[i]) {
            p.push(
                &format!("{label}.name"),
                format!("another listener is named {:?}", names[i]),
            );
        }
    }
    let mut warnings = Vec::new();
    for (label, (cache, _)) in caches.iter_mut() {
        let common = &mut cache.common;
        let key = format!("{label}.listeners");
        match &common.listeners {
            // Without listeners there is nothing to list; left out still means every one.
            None if names.is_empty() => {}
            None => common.listeners = Some(names.clone()),
            Some(chosen) if chosen.is_empty() => p.push(
                &key,
                "names no listener, so no client could reach the cache; name at least one, \
                 or leave the key out for every listener",
            ),
            Some(chosen) => {
                for (j, name) in chosen.iter().enumerate() {
                    if !names.contains(name) {
                        p.push(
                            &format!("{key}[{j}]"),
                            if names.is_empty() {
                                format!("no [[listener]] is named {name:?}; there are none")
                            } else {
                                format!(
                                    "no [[listener]] is named {name:?}; there are {}",
                                    names.join(", ")
                                )
                            },
                        );
                    }
                }
            }
        }
        let credentials = if !common.auth.is_empty() {
            "client credentials, by `auth`"
        } else if cache.job_token.is_some() || common.type_name == "actions" {
            "the Actions cache's job tokens"
        } else {
            continue;
        };
        let chosen = common.listeners.as_deref().unwrap_or_default();
        for (name, (_, listener)) in names.iter().zip(listeners) {
            if chosen.contains(name)
                && listener.tls.is_none()
                && listener.trusted_proxies.is_empty()
            {
                warnings.push(Problem {
                    key: key.clone(),
                    message: format!(
                        "it takes {credentials}, and listener {name:?} serves it over plain HTTP, \
                         where they cross the network unencrypted; list only TLS listeners here, \
                         or give that listener `tls`, or `trusted_proxies` if a TLS-terminating \
                         proxy is in front of it"
                    ),
                });
            }
        }
    }
    warnings
}

/// Checks that the caches on one host agree on the HTTP version each TLS listener they share
/// offers there: a TLS connection agrees on it by ALPN in its handshake, knowing only the host
/// the client names (SNI), before any request names a path. A cache without `http_version`
/// takes the listener's `tls.http_version`. Run once [`check_listeners`] has filled in the
/// caches' `listeners`.
pub(super) fn check_http_versions(
    listeners: &[Labelled<Listener>],
    caches: &[Labelled<(Cache, Builder<dyn Protocol>)>],
    p: &mut Problems,
) {
    for (_, listener) in listeners {
        let Some(tls) = &listener.tls else { continue };
        let name = listener.name();
        let on: Vec<_> = caches
            .iter()
            .filter(|(_, (cache, _))| {
                cache
                    .common
                    .listeners
                    .as_ref()
                    .is_some_and(|chosen| chosen.contains(&name))
            })
            .map(|(label, (cache, _))| {
                let version = cache.common.http_version.unwrap_or(tls.http_version);
                (label, &cache.common, version)
            })
            .collect();
        for (i, (label, common, version)) in on.iter().enumerate() {
            let clash = on[..i].iter().find_map(|(_, other, theirs)| {
                let host = common
                    .hosts
                    .iter()
                    .find(|host| other.hosts.contains(host))?;
                (theirs != version).then_some((host, other, theirs))
            });
            if let Some((host, other, theirs)) = clash {
                p.push(
                    &format!("{label}.http_version"),
                    format!(
                        "{host} on listener {name:?} would be {version} here and {theirs} for \
                         cache {:?}: a TLS connection chooses its HTTP version in the handshake, \
                         from the host alone, before any request names a path; give every cache \
                         on {host} the same http_version (one left out takes the listener's \
                         tls.http_version, here {})",
                        other.name.as_str(),
                        tls.http_version
                    ),
                );
            }
        }
    }
}

/// A cache whose `github` job tokens any repository could present must name whose it takes.
/// GitHub signs runtime tokens for every repository on github.com, so a cache reachable from
/// anywhere sets `repository_owner_ids` or `repository_ids` in `[cache.job_token]`, unless it is
/// reachable only from private addresses ([`AddrPrefix::is_private`]): its own `allow`, or the
/// `allow` of every listener it answers on, lists private prefixes only.
pub(super) fn check_job_token_reach(
    listeners: &[Labelled<Listener>],
    caches: &[Labelled<(Cache, Builder<dyn Protocol>)>],
    p: &mut Problems,
) {
    let private =
        |allow: &[AddrPrefix]| !allow.is_empty() && allow.iter().all(AddrPrefix::is_private);
    for (label, (cache, _)) in caches {
        let Some(token) = &cache.job_token else {
            continue;
        };
        if token.type_name != "github" {
            continue;
        }
        let listed = ["repository_owner_ids", "repository_ids"]
            .iter()
            .any(|key| {
                token
                    .settings
                    .get(*key)
                    .and_then(Value::as_array)
                    .is_some_and(|ids| !ids.is_empty())
            });
        let chosen = cache.common.listeners.as_deref().unwrap_or_default();
        let on: Vec<&Listener> = listeners
            .iter()
            .map(|(_, listener)| listener)
            .filter(|listener| chosen.contains(&listener.name()))
            .collect();
        let reachable_privately = private(&cache.common.allow)
            || (!on.is_empty() && on.iter().all(|listener| private(&listener.allow)));
        if !listed && !reachable_privately {
            p.push(
                &format!("{label}.job_token.repository_owner_ids"),
                "GitHub signs job tokens for every repository on github.com, and this cache is \
                 reachable from public addresses: set `repository_owner_ids` (or \
                 `repository_ids`) to the owners whose jobs may use it, or restrict the cache's \
                 or its listeners' `allow` to private ranges only (10.0.0.0/8, 172.16.0.0/12, \
                 192.168.0.0/16, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, fc00::/7, ::1, \
                 fe80::/10)",
            );
        }
    }
}

/// A parsed section with the label its problems are reported under.
type Labelled<T> = (String, T);

/// Checks `[internal]`: its own keys, an address of its own, and replicas to stream between.
pub(super) fn check_internal(
    internal: &Internal,
    admin: &Admin,
    listeners: &[Labelled<Listener>],
    replicated: Option<bool>,
    p: &mut Problems,
) {
    for (key, message) in internal.problems() {
        p.push(&format!("internal.{key}"), message);
    }
    if replicated == Some(false) {
        p.push(
            "internal",
            "streaming between replicas needs replicas: `[coordination] type = \"postgres\"`",
        );
    }
    let internal_socket = (internal.address, false);
    if sockets_clash(internal_socket, (admin.address, false))
        || listeners
            .iter()
            .any(|(_, l)| sockets_clash(internal_socket, (l.address, l.ipv6_only)))
    {
        p.push(
            "internal.address",
            format!("{} is another listener's", internal.address),
        );
    }
}

/// Checks TLS across sections: each listener's `tls`, and ACME's `[acme]`, `[[certificate]]` and
/// `[[dns]]`, which name each other.
pub(super) fn check_tls(
    acme: Option<&Acme>,
    certificates: &[Labelled<Certificate>],
    providers: &[Labelled<(Instance, Builder<dyn Dns01Provider>)>],
    listeners: &[Labelled<Listener>],
    p: &mut Problems,
) {
    for (label, listener) in listeners {
        let Some(tls) = &listener.tls else {
            continue;
        };
        match tls.source() {
            Err(message) => p.push(&format!("{label}.tls"), message),
            Ok(TlsSource::Certificate(name)) => {
                if !certificates.iter().any(|(_, c)| c.name.as_str() == name) {
                    p.push(
                        &format!("{label}.tls.certificate"),
                        format!("no [[certificate]] is named {name:?}"),
                    );
                }
            }
            Ok(TlsSource::Files { .. }) => {}
        }
    }
    for (i, (label, certificate)) in certificates.iter().enumerate() {
        if certificates[..i]
            .iter()
            .any(|(_, c)| c.name == certificate.name)
        {
            p.push(
                &format!("{label}.name"),
                format!(
                    "another certificate is named {:?}",
                    certificate.name.as_str()
                ),
            );
        }
        for (key, message) in certificate.problems() {
            p.push(&format!("{label}.{key}"), message);
        }
        if !providers
            .iter()
            .any(|(_, (d, _))| d.name == certificate.dns)
        {
            p.push(
                &format!("{label}.dns"),
                format!(
                    "no [[dns]] provider is named {:?}",
                    certificate.dns.as_str()
                ),
            );
        }
    }
    for (i, (label, (provider, _))) in providers.iter().enumerate() {
        if providers[..i]
            .iter()
            .any(|(_, (d, _))| d.name == provider.name)
        {
            p.push(
                &format!("{label}.name"),
                format!("another DNS provider is named {:?}", provider.name.as_str()),
            );
        }
    }
    match acme {
        Some(acme) => {
            for (key, message) in acme.problems() {
                p.push(&format!("acme.{key}"), message);
            }
        }
        None if !certificates.is_empty() => p.push(
            "acme",
            "missing: a [[certificate]] is ordered with the ACME server and account [acme] names",
        ),
        None => {}
    }
}

/// Checks client authentication across sections: `[[auth]]` names unique, every scheme a cache
/// or `[admin]` names configured, every listener's (and the admin listener's) `auth_failures`
/// usable.
pub(super) fn check_auth(
    admin: &Admin,
    listeners: &[Labelled<Listener>],
    caches: &[Labelled<(Cache, Builder<dyn Protocol>)>],
    schemes: &[Labelled<(Instance, Builder<dyn AuthScheme>)>],
    declared: &[String],
    p: &mut Problems,
) {
    for (label, listener) in listeners {
        for (key, message) in listener.auth_failures.problems() {
            p.push(&format!("{label}.auth_failures.{key}"), message);
        }
    }
    for (key, message) in admin.auth_failures.problems() {
        p.push(&format!("admin.auth_failures.{key}"), message);
    }
    for (i, (label, (scheme, _))) in schemes.iter().enumerate() {
        if schemes[..i].iter().any(|(_, (s, _))| s.name == scheme.name) {
            p.push(
                &format!("{label}.name"),
                format!("another auth scheme is named {:?}", scheme.name.as_str()),
            );
        }
    }
    for (label, (cache, _)) in caches {
        if let Some(settings) = &cache.common.min_age {
            for (key, message) in settings.problems() {
                p.push(&format!("{label}.min_age.{key}"), message);
            }
        }
        for (i, entry) in cache.common.deny.iter().enumerate() {
            if let Err(message) = cachedaddy_core::deny::parse_entry(entry) {
                p.push(&format!("{label}.deny[{i}]"), message);
            }
        }
        if cache.common.auth.is_empty() && !cache.common.anonymous_from.is_empty() {
            p.push(
                &format!("{label}.anonymous_from"),
                "a cache without `auth` admits everyone already; name its `auth` schemes, or remove this".to_owned(),
            );
        }
    }
    let named = caches
        .iter()
        .map(|(label, (cache, _))| (label.as_str(), &cache.common.auth))
        .chain(std::iter::once(("admin", &admin.auth)));
    for (label, names) in named {
        for (j, name) in names.iter().enumerate() {
            if !declared.iter().any(|declared| declared == name.as_str()) {
                let known: Vec<_> = declared.iter().map(String::as_str).collect();
                p.push(
                    &format!("{label}.auth[{j}]"),
                    if known.is_empty() {
                        format!("no `[[auth]]` is named {:?}; there are none", name.as_str())
                    } else {
                        format!(
                            "no `[[auth]]` is named {:?}; there are {}",
                            name.as_str(),
                            known.join(", ")
                        )
                    },
                );
            }
        }
    }
}

/// Checks the listeners' sockets: none takes another's connections (see
/// [`sockets_clash`]), and `ipv6_only` is only on IPv6 addresses.
fn check_sockets(admin: &Admin, listeners: &[Labelled<Listener>], p: &mut Problems) {
    for (i, (label, listener)) in listeners.iter().enumerate() {
        let socket = (listener.address, listener.ipv6_only);
        if let Some((_, earlier)) = listeners[..i]
            .iter()
            .find(|(_, l)| sockets_clash(socket, (l.address, l.ipv6_only)))
        {
            let message = if earlier.address == listener.address {
                format!("{} is used by an earlier listener", listener.address)
            } else {
                // A wildcard takes the other's connections; `[::]` takes IPv4 too.
                let families = if listener.address.is_ipv4() == earlier.address.is_ipv4() {
                    ""
                } else {
                    ", which takes IPv4 as well as IPv6: set ipv6_only = true on the IPv6 one"
                };
                format!(
                    "{} overlaps an earlier listener's {}{families}",
                    listener.address, earlier.address
                )
            };
            p.push(&format!("{label}.address"), message);
        }
        // Port 0 is a fresh port for each, so it never clashes.
        if sockets_clash(socket, (admin.address, false)) {
            p.push(
                &format!("{label}.address"),
                format!("{} is the admin listener's", listener.address),
            );
        }
        if listener.ipv6_only && listener.address.is_ipv4() {
            p.push(
                &format!("{label}.ipv6_only"),
                format!("{} is an IPv4 address", listener.address),
            );
        }
    }
}

/// Checks `redirect_to_https` and `https_port`: a redirect from a plain-HTTP listener to a TLS
/// one, and a port only with it.
fn check_redirects(listeners: &[Labelled<Listener>], p: &mut Problems) {
    let secure = listeners.iter().any(|(_, listener)| listener.tls.is_some());
    for (label, listener) in listeners {
        if listener.redirect_to_https {
            if listener.tls.is_some() {
                p.push(
                    &format!("{label}.redirect_to_https"),
                    "a TLS listener has nothing to redirect: set it on a plain-HTTP listener",
                );
            } else if !secure {
                p.push(
                    &format!("{label}.redirect_to_https"),
                    "no listener has `tls` to redirect to",
                );
            }
        }
        match listener.https_port {
            Some(_) if !listener.redirect_to_https => p.push(
                &format!("{label}.https_port"),
                "is only read with redirect_to_https = true",
            ),
            Some(0) => p.push(&format!("{label}.https_port"), "must be from 1 to 65535"),
            _ => {}
        }
    }
}

/// Checks across sections, once each has parsed.
pub(super) fn check(
    log: &Log,
    admin: &Admin,
    listeners: &[Labelled<Listener>],
    caches: &[Labelled<(Cache, Builder<dyn Protocol>)>],
    exporters: &[Labelled<(Named, Builder<dyn Exporter>)>],
    p: &mut Problems,
) {
    if let Err(error) = cachedaddy_core::log_level::filter(&log.level) {
        p.push("log.level", error);
    }
    check_sockets(admin, listeners, p);
    check_redirects(listeners, p);
    for (label, listener) in listeners {
        if listener.max_connections == 0 {
            p.push(&format!("{label}.max_connections"), "must be at least 1");
        }
        if !HEADER_SIZES.contains(&listener.max_header_size.0) {
            p.push(
                &format!("{label}.max_header_size"),
                "must be from 1KiB to 1MiB",
            );
        }
        for (key, value) in [
            ("header_timeout", listener.header_timeout),
            ("body_timeout", listener.body_timeout),
            ("idle_timeout", listener.idle_timeout),
        ] {
            if value.0.is_zero() {
                p.push(&format!("{label}.{key}"), "must be longer than 0ms");
            }
        }
    }
    let mut routes: Vec<(&Host, &PathPrefix, &CacheName)> = Vec::new();
    for (i, (label, (cache, _))) in caches.iter().enumerate() {
        let common = &cache.common;
        if caches[..i]
            .iter()
            .any(|(_, (c, _))| c.common.name == common.name)
        {
            p.push(
                &format!("{label}.name"),
                format!("another cache is named {:?}", common.name.as_str()),
            );
        }
        if common.hosts.is_empty() {
            p.push(&format!("{label}.hosts"), "list at least one host");
        }
        for (key, message) in common.fetch.problems() {
            p.push(&format!("{label}.fetch.{key}"), message);
        }
        for host in &common.hosts {
            let taken = routes
                .iter()
                .find(|(h, prefix, _)| *h == host && **prefix == common.path_prefix);
            if let Some((_, _, other)) = taken {
                p.push(
                    &format!("{label}.hosts"),
                    format!(
                        "{host}{} is also cache {:?}",
                        common.path_prefix,
                        other.as_str()
                    ),
                );
            } else {
                routes.push((host, &common.path_prefix, &common.name));
            }
        }
    }
    for (i, (label, (exporter, _))) in exporters.iter().enumerate() {
        for (key, message) in exporter.export.problems() {
            p.push(&format!("{label}.{key}"), message);
        }
        if exporters[..i]
            .iter()
            .any(|(_, (e, _))| e.name == exporter.name)
        {
            p.push(
                &format!("{label}.name"),
                format!("another exporter is named {:?}", exporter.name.as_str()),
            );
        }
    }
}
