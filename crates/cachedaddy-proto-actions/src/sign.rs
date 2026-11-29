//! The upload and download URLs the cache issues: what they name, signed with the cache's key,
//! and when they stop working. A URL is `/<kind>/<payload>?sig=<signature>`: the payload is the
//! base64url of a small JSON array, the signature the base64url HMAC-SHA256 of the kind and the
//! payload. The toolkit masks the `sig` query parameter in job logs, as it does an Azure SAS.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cachedaddy_api::{Record, Upload};
use sha2::{Digest as _, Sha256};

/// What a URL may be used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Uploading an upload's bytes (Azure `Put Blob`, `Put Block`, `Put Block List`).
    Upload,
    /// Downloading a committed entry.
    Download,
}

impl Kind {
    pub(crate) const fn path(self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::Download => "download",
        }
    }
}

/// What a URL names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Claim {
    /// The record.
    pub(crate) record: Record,
    /// The upload's id, for an upload URL; empty for a download URL.
    pub(crate) upload: String,
    /// Seconds since the Unix epoch after which it no longer works.
    pub(crate) expires: u64,
}

impl Claim {
    pub(crate) fn upload(upload: &Upload, expires: u64) -> Self {
        Self {
            record: upload.record.clone(),
            upload: upload.id.clone(),
            expires,
        }
    }

    pub(crate) fn as_upload(&self) -> Upload {
        Upload {
            record: self.record.clone(),
            id: self.upload.clone(),
        }
    }
}

/// HMAC-SHA256 (RFC 2104) of `message` under `key`.
fn hmac(key: &[u8], message: &[&[u8]]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|b| b ^ byte);
    let mut inner = Sha256::new();
    inner.update(pad(0x36));
    for part in message {
        inner.update(part);
    }
    let mut outer = Sha256::new();
    outer.update(pad(0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// Whether two byte strings are equal, in time that does not depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The path and query of a URL for `claim`.
pub(crate) fn sign(key: &[u8], kind: Kind, claim: &Claim) -> String {
    let fields = serde_json::json!([
        claim.record.repository,
        claim.record.scope,
        claim.record.version,
        claim.record.key,
        claim.upload,
        claim.expires,
    ]);
    let payload = URL_SAFE_NO_PAD.encode(fields.to_string());
    let signature = URL_SAFE_NO_PAD.encode(hmac(
        key,
        &[kind.path().as_bytes(), b"/", payload.as_bytes()],
    ));
    format!("/{}/{payload}?sig={signature}", kind.path())
}

/// Why a URL is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Not one the cache issued, or altered.
    Signature,
    /// Past its time.
    Expired,
}

/// The claim of a URL whose payload and signature are these, if its signature holds and it has
/// not expired at `now` (seconds since the Unix epoch).
pub(crate) fn verify(
    key: &[u8],
    kind: Kind,
    payload: &str,
    signature: &str,
    now: u64,
) -> Result<Claim, Refused> {
    let given = URL_SAFE_NO_PAD
        .decode(signature.trim_end_matches('='))
        .map_err(|_| Refused::Signature)?;
    let expected = hmac(key, &[kind.path().as_bytes(), b"/", payload.as_bytes()]);
    if !same(&given, &expected) {
        return Err(Refused::Signature);
    }
    let fields: (String, String, String, String, String, u64) = URL_SAFE_NO_PAD
        .decode(payload)
        .ok()
        .and_then(|json| serde_json::from_slice(&json).ok())
        .ok_or(Refused::Signature)?;
    let (repository, scope, version, key_name, upload, expires) = fields;
    if now > expires {
        return Err(Refused::Expired);
    }
    Ok(Claim {
        record: Record {
            repository,
            scope,
            version,
            key: key_name,
        },
        upload,
        expires,
    })
}

#[cfg(test)]
mod tests {
    use super::{Claim, Kind, Refused, hmac, sign, verify};
    use cachedaddy_api::Record;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        })
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        // Test cases 1 and 2 of RFC 4231 (HMAC-SHA-256).
        assert_eq!(
            hex(&hmac(&[0x0b; 20], &[b"Hi There"])),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex(&hmac(b"Jefe", &[b"what do ya want ", b"for nothing?"])),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Case 6: a key longer than the block is hashed first.
        assert_eq!(
            hex(&hmac(
                &[0xaa; 131],
                &[b"Test Using Larger Than Block-Size Key - Hash Key First"]
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    fn claim() -> Claim {
        Claim {
            record: Record {
                repository: "1475932642".to_owned(),
                scope: "refs/heads/main".to_owned(),
                version: "v".repeat(64),
                key: "npm-linux-x64/a b,c?&=#%".to_owned(),
            },
            upload: "0123456789abcdef0123456789abcdef".to_owned(),
            expires: 2000,
        }
    }

    fn split(url: &str) -> (&str, &str) {
        let (path, sig) = url.split_once("?sig=").unwrap();
        (path.rsplit('/').next().unwrap(), sig)
    }

    #[test]
    fn a_signed_url_names_exactly_what_was_signed_until_it_expires() {
        let key = b"0123456789abcdef0123456789abcdef";
        let url = sign(key, Kind::Upload, &claim());
        assert!(url.starts_with("/upload/"), "{url}");
        let (payload, sig) = split(&url);
        assert_eq!(verify(key, Kind::Upload, payload, sig, 1999), Ok(claim()));
        assert_eq!(verify(key, Kind::Upload, payload, sig, 2000), Ok(claim()));
        assert_eq!(
            verify(key, Kind::Upload, payload, sig, 2001),
            Err(Refused::Expired)
        );
        // Another key, another kind, an altered payload or signature: refused.
        assert_eq!(
            verify(
                b"another key, as long as the first",
                Kind::Upload,
                payload,
                sig,
                1
            ),
            Err(Refused::Signature)
        );
        assert_eq!(
            verify(key, Kind::Download, payload, sig, 1),
            Err(Refused::Signature),
            "an upload URL is no download URL"
        );
        let mut forged = claim();
        forged.record.repository = "1".to_owned();
        let forged_url = sign(b"not the cache's key, but as long", Kind::Upload, &forged);
        let (forged_payload, _) = split(&forged_url);
        assert_eq!(
            verify(key, Kind::Upload, forged_payload, sig, 1),
            Err(Refused::Signature)
        );
        assert_eq!(
            verify(key, Kind::Upload, payload, "AAAA", 1),
            Err(Refused::Signature)
        );
        assert_eq!(
            verify(key, Kind::Upload, payload, "not base64!", 1),
            Err(Refused::Signature)
        );
    }
}
