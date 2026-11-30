//! The job token's own claims, once `cachedaddy-jwt` has verified its signature, issuer and
//! times. Pure.
//!
//! What GitHub's runtime token is (decoded from a real run, 2026-11-29): `RS256`, with a `kid`
//! naming a key of `https://token.actions.githubusercontent.com/.well-known/jwks`; `iss` that
//! issuer exactly; `nbf` five minutes before `iat`; `exp` the job's timeout plus ten minutes
//! after `iat` (one token for the whole job, never refreshed per step); `aud` a per-run
//! `vso:<guid>`, so it is not checked; `repository_id` as a string; `ac` a JSON *string* holding
//! the cache scopes, `[{"Scope":"refs/heads/main","Permission":3}]`, bit 1 read and bit 2 write.

use cachedaddy_api::{JobScope, RefScope};
use cachedaddy_jwt::Claims;
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct Grant {
    #[serde(rename = "Scope")]
    scope: String,
    #[serde(rename = "Permission")]
    permission: i64,
}

/// The repository and ref scopes a verified token's claims allow; why not, if none. Never holds a
/// claim's value.
pub(crate) fn scope(claims: &Claims) -> Result<JobScope, &'static str> {
    let repository = match claims.get("repository_id") {
        Some(Value::String(id)) if !id.is_empty() => id.clone(),
        Some(Value::Number(id)) => id.to_string(),
        _ => return Err("the token names no repository"),
    };
    let grants: Vec<Grant> = claims
        .get("ac")
        .and_then(Value::as_str)
        .and_then(|ac| serde_json::from_str(ac).ok())
        .ok_or("the token carries no cache scopes")?;
    let refs: Vec<RefScope> = grants
        .into_iter()
        .filter(|grant| !grant.scope.is_empty() && grant.permission > 0)
        .map(|grant| RefScope {
            git_ref: grant.scope,
            read: grant.permission & 1 != 0,
            write: grant.permission & 2 != 0,
        })
        .filter(|scope| scope.read || scope.write)
        .collect();
    if refs.is_empty() {
        return Err("the token carries no cache scopes");
    }
    Ok(JobScope { repository, refs })
}
