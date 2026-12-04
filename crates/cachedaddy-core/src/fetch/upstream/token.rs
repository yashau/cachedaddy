//! A protocol's bearer-token flow: the `WWW-Authenticate` challenge parsed, and the token for
//! it fetched, or held from an earlier fetch while it has not lapsed.

use std::collections::HashMap;
use std::sync::PoisonError;
use std::time::Duration;

use bytes::Bytes;
use cachedaddy_api::{Challenge, Document, Headers, Protocol, Secret, Token, UpstreamRequest};
use http::{StatusCode, Uri};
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

impl Client {
    pub(super) fn tokens(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Secret, Instant)>> {
        self.tokens.lock().unwrap_or_else(PoisonError::into_inner)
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
    ) -> Result<Option<(Secret, Option<Instant>)>, Failure> {
        let protocol: &dyn Protocol = route.protocol.as_ref();
        let Some(token_request) = protocol.token_request(upstream, challenge) else {
            return Ok(None);
        };
        let key = format!("{}\n{:?}", route.name, challenge.params);
        if !fresh
            && let Some((token, until)) = self
                .tokens
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&key)
            && *until > Instant::now()
        {
            return Ok(Some((token.clone(), Some(*until))));
        }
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
            self.tokens
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key, (value.clone(), until));
        }
        Ok(Some((value, until)))
    }

    /// The token held for a scope key, if it has not lapsed.
    pub(super) fn held(&self, key: &str) -> Option<Secret> {
        let tokens = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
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
