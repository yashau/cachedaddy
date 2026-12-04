//! A certificate as ACME keeps it: the chain and key in PEM, what the renewal decision reads
//! from it, and the rustls form listeners serve.

use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use instant_acme::CertificateIdentifier;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use serde::{Deserialize, Serialize};

/// A certificate as stored: what was ordered and what came back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    /// The directory it was ordered from.
    pub directory: String,
    /// The names ordered, lowercase, in configuration order.
    pub names: Vec<String>,
    /// The profile ordered, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The chain, leaf first, as the CA sent it.
    pub chain: String,
    /// The private key, PKCS#8 PEM.
    pub key: String,
}

/// What the renewal decision and the listeners need from a [`Stored`] certificate.
#[derive(Debug, Clone)]
pub struct Parsed {
    /// Its start of validity.
    pub not_before: SystemTime,
    /// Its end of validity.
    pub not_after: SystemTime,
    /// Its leaf's serial number, hex, for logs.
    pub serial: String,
    /// Its ARI identifier (RFC 9773), if the leaf has an authority key identifier.
    pub ari: Option<CertificateIdentifier<'static>>,
    /// The chain and key, ready to serve.
    pub certified: Arc<CertifiedKey>,
}

impl Parsed {
    /// How long it is valid for.
    #[must_use]
    pub fn lifetime(&self) -> Duration {
        self.not_after
            .duration_since(self.not_before)
            .unwrap_or_default()
    }
}

/// Reads a stored certificate: its chain, key and validity.
///
/// # Errors
///
/// If the chain or key cannot be read, they do not fit, or the leaf cannot be parsed.
pub fn parse(stored: &Stored) -> Result<Parsed, String> {
    let chain = CertificateDer::pem_slice_iter(stored.chain.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cannot read the certificate chain: {error}"))?;
    let leaf = chain
        .first()
        .ok_or_else(|| "the certificate chain is empty".to_owned())?
        .clone();
    let key = PrivateKeyDer::from_pem_slice(stored.key.as_bytes())
        .map_err(|error| format!("cannot read the private key: {error}"))?;
    let certified =
        CertifiedKey::from_der(chain, key, &rustls::crypto::aws_lc_rs::default_provider())
            .map_err(|error| format!("the certificate and key do not fit: {error}"))?;
    let (_, x509) = x509_parser::parse_x509_certificate(leaf.as_ref())
        .map_err(|error| format!("cannot parse the certificate: {error}"))?;
    let validity = x509.validity();
    let time = |t: x509_parser::time::ASN1Time| {
        let seconds = t.timestamp();
        u64::try_from(seconds)
            .map(|s| UNIX_EPOCH + Duration::from_secs(s))
            .map_err(|_| format!("the certificate's validity starts before 1970: {seconds}"))
    };
    let serial = crate::store::hex(x509.tbs_certificate.raw_serial());
    Ok(Parsed {
        not_before: time(validity.not_before)?,
        not_after: time(validity.not_after)?,
        serial,
        ari: CertificateIdentifier::try_from(&leaf)
            .ok()
            .map(CertificateIdentifier::into_owned),
        certified: Arc::new(certified),
    })
}

/// The certificate a listener serves, which renewal swaps. Each TLS handshake takes the one in
/// place when it starts; connections already open keep theirs.
#[derive(Debug, Default)]
pub struct Slot {
    current: RwLock<Option<Arc<CertifiedKey>>>,
}

impl Slot {
    /// Serves `certified` from the next handshake on.
    pub fn set(&self, certified: Arc<CertifiedKey>) {
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Some(certified);
    }

    /// Whether it has a certificate to serve.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }
}

impl ResolvesServerCert for Slot {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // Until the first certificate is issued a handshake fails (rustls sends an alert).
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::{Stored, parse};

    /// A self-signed certificate for `names`, valid from `from` for `days`, as stored.
    pub(crate) fn stored(names: &[&str], from: u64, days: u64) -> Stored {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(
            names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>(),
        )
        .unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(from);
        params.not_before = start.into();
        params.not_after = (start + Duration::from_secs(days * 86_400)).into();
        params.use_authority_key_identifier_extension = true;
        let cert = params.self_signed(&key).unwrap();
        Stored {
            directory: "https://acme.example.org/directory".to_owned(),
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            profile: None,
            chain: cert.pem(),
            key: key.serialize_pem(),
        }
    }

    #[test]
    fn a_stored_certificate_parses_to_its_validity() {
        let parsed = parse(&stored(&["a.example.org"], 1_800_000_007, 90)).unwrap();
        assert_eq!(
            parsed.not_before,
            UNIX_EPOCH + Duration::from_secs(1_800_000_007)
        );
        assert_eq!(parsed.lifetime(), Duration::from_hours(90 * 24));
        assert_ne!(parsed.serial, "");
        assert!(parsed.ari.is_some(), "the AKI makes an ARI identifier");
    }

    #[test]
    fn a_key_of_another_certificate_is_refused() {
        let mut one = stored(&["a.example.org"], 1_800_000_000, 90);
        one.key = stored(&["a.example.org"], 1_800_000_000, 90).key;
        let error = parse(&one).unwrap_err();
        assert!(error.contains("do not fit"), "{error}");
        one.chain = String::new();
        assert!(parse(&one).unwrap_err().contains("empty"));
    }
}
