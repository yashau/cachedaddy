//! A protocol's bearer-token flow: the `WWW-Authenticate` challenge parsed, and the token for
//! it fetched, or held from an earlier fetch while it has not lapsed. Requests needing the same
//! token at once share one fetch of it, and a request whose scope has no token held yet gets one
//! for the challenge its upstream's origin sent last, before it is sent, instead of meeting that
//! challenge first.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{
    Challenge, Document, Headers, Protocol, Secret, Token, TokenRequest, UpstreamRequest,
};
use http::{StatusCode, Uri};
use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::{Client, Extra, Failure, MAX_TOKEN_ANSWER, Origin, method, origin};
use crate::route::Route;

/// The first challenge of a `WWW-Authenticate` value.
pub(crate) fn parse_challenge(value: &str) -> Option<Challenge> {
    let value = value.trim();
    let (scheme, mut rest) = value.split_once(' ').unwrap_or((value, ""));
    if scheme.is_empty() {
        return None;
    }
    let mut params = Vec::new();
    loop {
        rest = rest.trim_start_matches([' ', ',']);
        if rest.is_empty() {
            break;
        }
        let (name, after) = rest.split_once('=')?;
        let name = name.trim().to_ascii_lowercase();
        let (value, after) = if let Some(quoted) = after.strip_prefix('"') {
            let mut value = String::new();
            let mut chars = quoted.char_indices();
            let mut end = None;
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => {
                        if let Some((_, escaped)) = chars.next() {
                            value.push(escaped);
                        }
                    }
                    '"' => {
                        end = Some(i + 1);
                        break;
                    }
                    c => value.push(c),
                }
            }
            (value, &quoted[end?..])
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (after[..end].trim().to_owned(), &after[end..])
        };
        // A second challenge starts here (`, Basic realm=...`): only the first is read.
        if name.contains(' ') {
            break;
        }
        params.push((name, value));
        rest = after;
    }
    Some(Challenge {
        scheme: scheme.to_ascii_lowercase(),
        params,
    })
}

/// The key a token is held under for a [`Protocol::token_scope`]: the cache, the upstream's
/// origin and the scope.
pub(super) fn scope_key(route: &Route, home: &Origin, scope: &str) -> String {
    format!(
        "{}\n{}://{}:{}\n{scope}",
        route.name, home.scheme, home.host, home.port
    )
}

/// A token and until when it is held (`None`: not held, for an answer without `expires_in`).
type Fetched = (Secret, Option<Instant>);

/// One fetch of a token, which every request needing that token while it runs awaits. If the
/// request running it leaves, the next waiter runs it.
type Landing = Arc<OnceCell<Result<Option<Fetched>, Failure>>>;

/// The tokens a client holds and fetches.
#[derive(Default)]
pub(super) struct Tokens {
    /// By token request ([`token_key`]) and by scope ([`scope_key`]), until when each is held.
    held: Mutex<HashMap<String, (Secret, Instant)>>,
    /// The token fetches in flight, by token request.
    flights: Mutex<HashMap<String, Landing>>,
    /// Per cache and upstream origin ([`origin_key`]), the bearer challenge it last sent that a
    /// token answered, without its `scope` and `error`.
    challenges: Mutex<HashMap<String, Challenge>>,
}

/// The key a token is held and fetched under: the cache and everything the token request sends
/// (its URL, whether the cache's credentials go with it, and a hash of the protocol's own).
fn token_key(route: &Route, token_request: &TokenRequest) -> String {
    let mut hasher = DefaultHasher::new();
    token_request
        .authorization
        .as_ref()
        .map(Secret::expose)
        .hash(&mut hasher);
    format!(
        "{}\n{}\n{}\n{:x}",
        route.name,
        token_request.request.url,
        token_request.credentials,
        hasher.finish()
    )
}

/// The key of an upstream origin's last challenge: the cache and the origin.
fn origin_key(route: &Route, home: &Origin) -> String {
    format!(
        "{}\n{}://{}:{}",
        route.name, home.scheme, home.host, home.port
    )
}

impl Client {
    pub(super) fn tokens(&self) -> MutexGuard<'_, HashMap<String, (Secret, Instant)>> {
        self.tokens
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The token fetch for `key`: the one in flight, or a new one.
    fn landing(&self, key: &str) -> Landing {
        let mut flights = self
            .tokens
            .flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match flights.get(key) {
            Some(landing) if !landing.initialized() => Arc::clone(landing),
            _ => {
                let landing = Landing::default();
                flights.insert(key.to_owned(), Arc::clone(&landing));
                landing
            }
        }
    }

    /// A token fetch has landed: it leaves the flights, unless a newer one took its place.
    fn landed(&self, key: &str, landing: &Landing) {
        let mut flights = self
            .tokens
            .flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if flights
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, landing))
        {
            flights.remove(key);
        }
    }

    /// A token for `upstream` before it is sent, when none is held for its scope: for the
    /// challenge `home` last sent that a token answered, with its scope left to the protocol to
    /// name from `upstream` ([`Protocol::token_request`]). `None` if there is no such challenge,
    /// the protocol does not answer it, or the token flow fails: the request then meets its own
    /// challenge as usual, as it does if the upstream refuses this token.
    pub(super) async fn foreseen(
        &self,
        route: &Route,
        upstream: &UpstreamRequest,
        home: &Origin,
    ) -> Option<Fetched> {
        let challenge = self
            .tokens
            .challenges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&origin_key(route, home))
            .cloned()?;
        self.token(route, upstream, &challenge, false)
            .await
            .ok()
            .flatten()
    }

    /// The upstream took the token `fetched` for a request of `scope`: it is held for the scope,
    /// and the challenge it `answered`, if any, is kept as its origin's last.
    pub(super) fn took(
        &self,
        route: &Route,
        home: &Origin,
        scope: Option<String>,
        fetched: Option<Fetched>,
        answered: Option<Challenge>,
    ) {
        let (Some(key), Some((token, Some(until)))) = (scope, fetched) else {
            return;
        };
        self.tokens().insert(key, (token, until));
        if let Some(mut challenge) = answered {
            challenge
                .params
                .retain(|(name, _)| name != "scope" && name != "error");
            self.tokens
                .challenges
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(origin_key(route, home), challenge);
        }
    }

    /// The token for `challenge` to `upstream`, and until when it is held: from the cache of
    /// tokens (unless `fresh`) or the protocol's token flow; `None` if the protocol does not
    /// answer this challenge.
    pub(super) async fn token(
        &self,
        route: &Route,
        upstream: &UpstreamRequest,
        challenge: &Challenge,
        fresh: bool,
    ) -> Result<Option<Fetched>, Failure> {
        let protocol: &dyn Protocol = route.protocol.as_ref();
        let Some(token_request) = protocol.token_request(upstream, challenge) else {
            return Ok(None);
        };
        let key = token_key(route, &token_request);
        if !fresh
            && let Some((token, until)) = self.tokens().get(&key)
            && *until > Instant::now()
        {
            return Ok(Some((token.clone(), Some(*until))));
        }
        // Requests needing this token at once share one fetch of it.
        let landing = self.landing(&key);
        let fetched = landing
            .get_or_init(|| self.fetch_token(route, upstream, token_request, key.clone()))
            .await
            .clone();
        self.landed(&key, &landing);
        fetched
    }

    /// Fetches the token `token_request` asks for, and holds it under `key` until shortly
    /// before it lapses.
    async fn fetch_token(
        &self,
        route: &Route,
        upstream: &UpstreamRequest,
        token_request: TokenRequest,
        key: String,
    ) -> Result<Option<Fetched>, Failure> {
        let protocol: &dyn Protocol = route.protocol.as_ref();
        let request = &token_request.request;
        let uri: Uri = request.url.parse().map_err(|_| {
            Failure::Refused(format!("a token URL that is not one: {}", request.url))
        })?;
        let Some(realm) = origin(&uri) else {
            return Err(Failure::Refused(format!(
                "a token URL that is not http or https: {}",
                request.url
            )));
        };
        // The realm is the upstream's to choose: one on another host reaches no private
        // address unless `fetch.redirect_private` allows it, as a redirect would (SSRF).
        let guarded = upstream
            .url
            .parse::<Uri>()
            .ok()
            .and_then(|uri| origin(&uri))
            .is_none_or(|home| home.host != realm.host);
        let extra = Extra {
            credentials: token_request.credentials,
            validators: None,
            bearer: None,
            authorization: token_request.authorization.as_ref(),
            accept_encoding: "identity",
            range: None,
            // A token is the cache's, whichever request needed it.
            group: None,
        };
        let answer = self
            .hop(
                route,
                request,
                &method(request.method),
                &uri,
                &Bytes::new(),
                &extra,
                guarded,
            )
            .await?;
        if answer.status != StatusCode::OK {
            return Err(Failure::Refused(format!(
                "the token endpoint answered {}",
                answer.status
            )));
        }
        let mut headers = Headers::new();
        for (name, value) in &answer.headers {
            if let Ok(value) = value.to_str() {
                headers.append(name.as_str(), value);
            }
        }
        let body = answer
            .read_whole(MAX_TOKEN_ANSWER, &self.metrics)
            .await
            .map_err(|error| Failure::Unreachable(format!("the token answer: {error}")))?;
        let Token { value, expires_in } = protocol
            .token(Document { headers, body })
            .map_err(|error| Failure::Refused(format!("the token answer: {error}")))?;
        // Kept until a tenth of its life (at most a minute) before it lapses.
        let until = expires_in.and_then(|lifetime| {
            let margin = (lifetime / 10).min(Duration::from_secs(60));
            Instant::now().checked_add(lifetime.saturating_sub(margin))
        });
        if let Some(until) = until {
            self.tokens().insert(key, (value.clone(), until));
        }
        Ok(Some((value, until)))
    }

    /// The token held for a scope key, if it has not lapsed.
    pub(super) fn held(&self, key: &str) -> Option<Secret> {
        let tokens = self.tokens();
        let (token, until) = tokens.get(key)?;
        (*until > Instant::now()).then(|| token.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_challenge;

    #[test]
    fn bearer_challenges_parse() {
        let challenge = parse_challenge(
            r#"Bearer realm="https://auth.example/token",service="registry.example",scope="repository:a/b:pull""#,
        )
        .unwrap();
        assert_eq!(challenge.scheme, "bearer");
        assert_eq!(challenge.param("realm"), Some("https://auth.example/token"));
        assert_eq!(challenge.param("Scope"), Some("repository:a/b:pull"));
        let quoted = parse_challenge(r#"Bearer realm="a\"b", error=invalid_token"#).unwrap();
        assert_eq!(quoted.param("realm"), Some("a\"b"));
        assert_eq!(quoted.param("error"), Some("invalid_token"));
        assert!(parse_challenge("").is_none());
    }
}
