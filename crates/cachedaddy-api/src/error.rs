//! The error every plugin returns.

/// The result of a plugin call.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What went wrong in a plugin call. The core maps each kind to its response: [`Error::NotFound`]
/// to 404, [`Error::Invalid`] to 400, [`Error::Unauthenticated`] to 401, [`Error::Unsupported`]
/// to 405, the rest to 5xx.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The object, entry or path does not exist, or no rule of a protocol allows it.
    #[error("not found")]
    NotFound,
    /// The request or the data is malformed; retrying it unchanged fails the same way.
    #[error("invalid: {0}")]
    Invalid(String),
    /// The request is well formed but the cache does not do it: a write to a read-only cache
    /// (a push to a registry mirror). Answered 405 with `Allow: GET, HEAD`.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// Credentials are missing, wrong or expired.
    #[error("unauthenticated: {0}")]
    Unauthenticated(String),
    /// A backend or remote service did not answer in time or refused; a retry may succeed.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// A local I/O error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Any other failure, with its cause kept as the source.
    #[error(transparent)]
    Other(Box<dyn std::error::Error + Send + Sync>),
}
