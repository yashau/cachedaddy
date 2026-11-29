//! Client authentication: per-cache auth schemes and the Actions job-token validator.

use std::fmt::Debug;

use crate::{BoxFuture, Request, Result};

/// One way a cache's clients prove who they are: static bearer or basic tokens, or a protocol's
/// own scheme (registry token login, npm `_authToken`, pip basic auth), which its protocol plugin
/// registers.
///
/// **The core guarantees:** it runs the cache's schemes after the address allowlist and before
/// the protocol; a request is allowed when any scheme allows it; a denied request gets 401 with
/// every scheme's challenge; it logs the principal, never a credential.
///
/// **A plugin must:** decide from the request alone, without upstream calls on the hot path;
/// compare credentials in constant time; never log them.
pub trait AuthScheme: Send + Sync + Debug {
    /// Allows or denies one request.
    fn authenticate(&self, request: &Request) -> AuthDecision;

    /// The `WWW-Authenticate` value sent with a 401, if the scheme has one (`Basic
    /// realm="cache"`), so clients know to send credentials.
    fn challenge(&self) -> Option<String>;
}

/// The answer of an [`AuthScheme`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthDecision {
    /// Allowed, as this principal.
    Allow(Principal),
    /// Not allowed by this scheme: no credentials it recognises, or wrong ones.
    Deny,
}

/// Who a request was allowed as, for logs and stats: a token's name, a user name. Never a
/// credential.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Principal(pub String);

/// Verifies the job token (a JWT) on every GitHub Actions cache call (R11).
///
/// **The core guarantees:** it runs the validator on every Actions cache call that carries a
/// token, before anything else, and scopes reads and writes to the returned [`JobScope`]. A
/// cache with no validator refuses every such call: tokens are never trusted unverified.
///
/// **A plugin must:** verify the signature against the issuer's published keys, fetched and
/// cached (fetching again only for a key it has not seen), and the expiry; return the
/// repository and the refs the token may use.
pub trait JobTokenValidator: Send + Sync + Debug {
    /// Verifies `token` and returns its scope.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Unauthenticated`] for a bad, expired or unknown-key token, or one without
    /// cache scopes; [`crate::Error::Unavailable`] if the keys cannot be fetched.
    fn validate(&self, token: String) -> BoxFuture<'_, Result<JobScope>>;
}

/// What a valid job token allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobScope {
    /// The repository's id (the token's `repository_id`), which survives renames.
    pub repository: String,
    /// The refs whose caches it may use, in the issuer's order (its own ref first, then the
    /// base and default branches). Never empty.
    pub refs: Vec<RefScope>,
}

/// One ref a job token may use, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefScope {
    /// The ref, such as `refs/heads/main`.
    pub git_ref: String,
    /// Whether it may restore caches from it.
    pub read: bool,
    /// Whether it may save caches to it (`cache-mode: write-only` writes without reading).
    pub write: bool,
}
