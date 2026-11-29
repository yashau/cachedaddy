//! Client writes: what a protocol asks the core to do for a request it classified
//! [`crate::Class::Write`], and what came of it. The one writing cache is the GitHub Actions
//! cache (R11), whose data is written by CI and cannot be refetched.
//!
//! The protocol parses the wire format (twirp calls, Azure Blob uploads, signed URLs) into a
//! [`WriteCall`] ([`crate::Protocol::write_call`]); the core verifies the job token, scopes the
//! call to the repository and refs the token allows, does it against the metadata and blob
//! stores, and hands the [`WriteOutcome`] back to the protocol to word
//! ([`crate::Protocol::write_answer`]). The core keeps everything as entries of the cache, so
//! reference counts, eviction and export are the same as for any cache.

use std::fmt;

/// One committed (or reserved) cache record: what a save names and a restore finds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Record {
    /// The repository's id, from the verified token (`repository_id`).
    pub repository: String,
    /// The ref scope it was saved in, such as `refs/heads/main`, from the token.
    pub scope: String,
    /// The client's `version`: a hash of the paths and compression, compared exactly.
    pub version: String,
    /// The client's key.
    pub key: String,
}

/// An upload the core issued at a reservation: the record it fills and its id. The protocol
/// signs both into the upload URL, so a signed URL names exactly one upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    /// The record the upload fills.
    pub record: Record,
    /// The upload's id, which the core chose at random when it reserved the record.
    pub id: String,
}

/// A job token as the client sent it (`Authorization: Bearer`). Never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct JobToken(pub String);

impl fmt::Debug for JobToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JobToken(<redacted>)")
    }
}

/// What a write request asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteCall {
    /// Reserve `key` at `version` in the token's writable scope, for an upload
    /// (`CreateCacheEntry`).
    Reserve {
        /// The job token.
        token: JobToken,
        /// The key.
        key: String,
        /// The version.
        version: String,
    },
    /// Make the reserved record's upload, of `size` bytes, the committed entry
    /// (`FinalizeCacheEntryUpload`).
    Finalize {
        /// The job token.
        token: JobToken,
        /// The key.
        key: String,
        /// The version.
        version: String,
        /// The upload's size as the client counts it.
        size: u64,
    },
    /// Find an entry for the first of `keys` that matches, exactly or as a prefix, in the
    /// token's readable scopes (`GetCacheEntryDownloadURL`).
    Lookup {
        /// The job token.
        token: JobToken,
        /// The primary key, then the restore keys, in order.
        keys: Vec<String>,
        /// The version.
        version: String,
    },
    /// Store the request body (streamed) as the whole upload (`block: None`, an Azure
    /// `Put Blob`) or as one block of it (an Azure `Put Block`).
    Upload {
        /// The upload, from its verified URL.
        upload: Upload,
        /// The block's id, or `None` for the whole upload.
        block: Option<String>,
        /// The most bytes the body may have; more fails the request.
        limit: u64,
    },
    /// Join the upload's blocks, in this order, into the whole upload (an Azure
    /// `Put Block List`).
    Assemble {
        /// The upload, from its verified URL.
        upload: Upload,
        /// The block ids in order; an id may repeat.
        blocks: Vec<String>,
    },
    /// Serve a committed entry's bytes (its verified download URL).
    Download {
        /// The entry.
        record: Record,
        /// The byte range asked for, as a `Range` value (`bytes=0-99`), already chosen by the
        /// protocol (Azure clients send `x-ms-range`).
        range: Option<String>,
    },
}

impl WriteCall {
    /// Whether the call's body is streamed to the core rather than read whole first.
    #[must_use]
    pub const fn streams_body(&self) -> bool {
        matches!(self, Self::Upload { .. })
    }
}

/// What came of a [`WriteCall`], for the protocol to word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    /// Reserved: the upload to sign into an upload URL.
    Reserved(Upload),
    /// The record is already reserved or committed: entries are immutable.
    Exists,
    /// Committed, with an id for the client.
    Committed {
        /// The entry's id (positive).
        id: i64,
    },
    /// No such upload: never reserved, expired, or already committed.
    NoUpload,
    /// The upload holds `stored` bytes, not the `claimed` the client finalized with.
    SizeMismatch {
        /// What the client said.
        claimed: u64,
        /// What was uploaded.
        stored: u64,
    },
    /// The entry found for a lookup: its record (with the key that matched) and size.
    Found {
        /// The record found.
        record: Record,
        /// Its size in bytes.
        size: u64,
    },
    /// No entry matched.
    Miss,
    /// The body or blocks were stored.
    Stored,
    /// A block the list names was never uploaded.
    MissingBlock(String),
    /// The body was larger than the call's limit.
    TooLarge {
        /// The limit.
        limit: u64,
    },
    /// The token is valid but allows no such access: no readable scope for a lookup
    /// (`write: false`), no writable one for a save (`write: true`).
    Denied {
        /// Whether a write was refused (else a read).
        write: bool,
    },
    /// The token was refused (bad signature, expired, wrong issuer, no cache scopes), or the
    /// cache has no validator: never trusted unverified.
    Unauthenticated(String),
    /// The token could not be checked now (the issuer's keys cannot be fetched).
    Unavailable(String),
}

/// A protocol's answer to a write: the status and the document sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteAnswer {
    /// The HTTP status.
    pub status: u16,
    /// The header fields and body.
    pub document: crate::Document,
}
