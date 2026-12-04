//! The job token's own claims, once `cachedaddy-jwt` has verified its signature, issuer and
//! times. Pure.
//!
//! What GitHub's runtime token is (decoded from real runs, 2026-11-29 and 2026-12-04): `RS256`,
//! with a `kid` naming a key of `https://token.actions.githubusercontent.com/.well-known/jwks`;
//! `iss` that issuer exactly; `nbf` five minutes before `iat`; `exp` the job's timeout plus ten
//! minutes after `iat` (one token for the whole job, never refreshed per step); `aud` a
//! `vso:<guid>`, the same in every run seen (hosted and self-hosted runners, days apart); `scp` a
//! space-separated list holding `Actions.Results:<plan>:<job>`; `repository_id` and
//! `repository_owner_id` as strings; `ac` a JSON *string* holding the cache scopes,
//! `[{"Scope":"refs/heads/main","Permission":3}]`, bit 1 read and bit 2 write.
//!
//! The ID tokens a job with `id-token: write` requests come from the same issuer and verify
//! against the same keys. They carry `repository_id` too, and any audience the job asks for
//! (`vso:...` included), but never `scp` or `ac`: a token is a runtime token only with a
//! results-service scope.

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

/// What a verified token must also be, past its signature, issuer and times.
#[derive(Debug, Clone, Default)]
pub(crate) struct Expect {
    /// The exact audience; `None` takes any results-service audience (`vso:...`).
    pub audience: Option<String>,
    /// The repository owners allowed (`repository_owner_id`); empty, any.
    pub owners: Vec<String>,
    /// The repositories allowed (`repository_id`); empty, any.
    pub repositories: Vec<String>,
}

/// A numeric id claim as text, whether a string or a number.
fn id(claims: &Claims, name: &str) -> Option<String> {
    match claims.get(name) {
        Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
        Some(Value::Number(id)) => Some(id.to_string()),
        _ => None,
    }
}

/// Whether `aud` (a string or an array of them) holds an audience `wanted` takes.
fn audience(claims: &Claims, wanted: impl Fn(&str) -> bool) -> bool {
    match claims.get("aud") {
        Some(Value::String(aud)) => wanted(aud),
        Some(Value::Array(auds)) => auds.iter().filter_map(Value::as_str).any(wanted),
        _ => false,
    }
}

/// The repository and ref scopes a verified token's claims allow; why not, if none. Never holds a
/// claim's value.
pub(crate) fn scope(claims: &Claims, expect: &Expect) -> Result<JobScope, &'static str> {
    let audience_held = match &expect.audience {
        Some(exact) => audience(claims, |aud| aud == exact),
        None => audience(claims, |aud| aud.len() > 4 && aud.starts_with("vso:")),
    };
    if !audience_held {
        return Err("the token is for another audience: not an Actions runtime token");
    }
    let results = claims
        .get("scp")
        .and_then(Value::as_str)
        .is_some_and(|scp| {
            scp.split_whitespace()
                .any(|scope| scope.starts_with("Actions.Results:"))
        });
    if !results {
        return Err("the token grants no results-service scope: not an Actions runtime token");
    }
    let repository = id(claims, "repository_id").ok_or("the token names no repository")?;
    if !expect.owners.is_empty()
        && !id(claims, "repository_owner_id").is_some_and(|owner| expect.owners.contains(&owner))
    {
        return Err("the token's repository owner is not one this cache serves");
    }
    if !expect.repositories.is_empty() && !expect.repositories.contains(&repository) {
        return Err("the token's repository is not one this cache serves");
    }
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
