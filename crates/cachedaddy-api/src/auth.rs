//! Client authentication: per-cache auth schemes and the Actions job-token validator.

use std::fmt::{self, Debug};

use crate::{BoxFuture, Result};

/// One way a cache's clients prove who they are: principals with hashed secrets (`static`), and
/// later others (a directory, an identity provider).
///
/// The core reads the credential from the request the way every ecosystem's clients send one
/// (see [`Credential`]) and hands it to the cache's schemes, which only say whom it belongs to.
/// The request parsing, the challenge and the refusal are the core's, one path for every scheme
/// and protocol: each protocol's standard clients send `Authorization: Basic`, `Bearer` or, for
/// cargo, a bare token, and all of them answer a `Basic` challenge or need none.
///
/// **The core guarantees:** it runs the cache's schemes after the address allowlists and before
/// the protocol, only for a request that carries a credential; a request is allowed when any
/// scheme allows it, else answered 503 if a scheme was unavailable, else refused with 401 and a
/// `Basic` challenge; it limits the rate of
/// refused credentials per client address before asking any scheme; it logs and counts the
/// principal, never a credential; it never sends a client's credential upstream (R22).
///
/// **A plugin must:** decide from the credential alone, without upstream calls on the hot path
/// (fetching an issuer's new key, at most once a cooldown, is the one exception);
/// compare secrets in constant time; keep work that is slow by design (a password hash) off the
/// async threads and bounded in memory; never log a credential.
pub trait AuthScheme: Send + Sync + Debug {
    /// Allows or denies one credential.
    fn authenticate<'a>(&'a self, credential: &'a Credential) -> BoxFuture<'a, AuthDecision>;

    /// What a client brings to pass it, in a few words for the documents a deployment serves
    /// about itself (`a token, or a user name and password`); never a secret or a setting of
    /// the scheme's. The default says `a credential`.
    fn describe(&self) -> &'static str {
        "a credential"
    }
}

/// A credential as a client sent it. Never printed.
#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    /// `Authorization: Basic`: a user name and a password, which may be a token (pip, uv, Maven,
    /// Gradle, apt, Go, git, Composer's `http-basic`, OCI clients, npm's `_auth`).
    Password {
        /// The user name, as sent.
        user: String,
        /// The password, as sent.
        password: String,
    },
    /// `Authorization: Bearer <token>` (npm's `_authToken`, Composer's `bearer`), or a token
    /// with no scheme word, as cargo sends a registry token (`Authorization: <token>`).
    Token(String),
}

impl Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Password { .. } => f.write_str("Password(<redacted>)"),
            Self::Token(_) => f.write_str("Token(<redacted>)"),
        }
    }
}

/// The answer of an [`AuthScheme`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthDecision {
    /// Allowed, as this principal.
    Allow(Principal),
    /// Not allowed by this scheme: a credential it does not know, or a wrong secret.
    Deny,
    /// Neither allowed nor denied: what the scheme needs to judge the credential is out of reach
    /// for now (an identity provider's new signing key that cannot be fetched). Unless another
    /// scheme allows the request, the core answers 503, not 401, and does not count it as a
    /// refusal. The reason is logged; it never holds the credential.
    Unavailable(String),
}

/// Who a request was allowed as, for logs and metrics; never a credential.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Principal {
    /// The name the access line carries.
    pub name: String,
    /// Whether the name is one of the configuration's (a `static` principal), so there are few
    /// and metrics may carry it; a name taken from a token (a JWT's claim) is not.
    pub configured: bool,
}

impl Principal {
    /// A principal named in the configuration.
    #[must_use]
    pub fn configured(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            configured: true,
        }
    }

    /// A principal named by a verified credential itself, such as a token's claim.
    #[must_use]
    pub fn claimed(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            configured: false,
        }
    }

    /// The name logs and metrics give a request a cache admitted without a credential, from one
    /// of its `anonymous_from` prefixes. Reserved: no scheme may allow a principal by this name.
    pub const ANONYMOUS: &'static str = "anonymous";
}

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
