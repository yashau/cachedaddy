//! `[acme]` and `[[certificate]]`: the account and the certificates it keeps.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use cachedaddy_api::{HumanDuration, InstanceName};
use serde::{Deserialize, Serialize};

/// Let's Encrypt's staging directory: the default until a deployment names another, since its
/// certificates are untrusted but its rate limits are generous.
pub const LETS_ENCRYPT_STAGING: &str = "https://acme-staging-v02.api.letsencrypt.org/directory";

/// Let's Encrypt's production directory.
pub const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";

/// `[acme]`: the ACME server and account every `[[certificate]]` is ordered with, and how DNS
/// challenges are checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Acme {
    /// The ACME server's directory URL; Let's Encrypt's staging directory by default.
    #[serde(default = "default_directory")]
    pub directory: String,
    /// Agreement to the ACME server's terms of service, which creating an account accepts. Must
    /// be `true`: nothing is ordered on an operator's behalf without it.
    #[serde(default)]
    pub accept_terms: bool,
    /// Contact URLs for the account (`mailto:ops@example.org`), which the CA may use about
    /// problems with its certificates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contact: Vec<String>,
    /// A PEM file of further root certificates to trust for the ACME server's own HTTPS, beside
    /// the built-in public roots: for a private ACME server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// Recursive resolvers (`address:port`) for following `_acme-challenge` CNAMEs and finding
    /// each name's zone and nameservers; the system's (`/etc/resolv.conf`) when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolvers: Vec<SocketAddr>,
    /// The servers (`address:port`) that must all answer with a challenge's TXT record before
    /// the CA is asked to validate; when empty, every authoritative nameserver of the record's
    /// zone (its NS records, on port 53). For split-horizon DNS, or a zone served on another port.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nameservers: Vec<SocketAddr>,
    /// How long a challenge's record may take to reach every nameserver.
    #[serde(default = "default_propagation_timeout")]
    pub propagation_timeout: HumanDuration,
    /// Whether a `_acme-challenge` CNAME is followed, so the record is made where it points (a
    /// zone delegated for challenges). On by default.
    #[serde(default = "default_follow_cname")]
    pub follow_cname: bool,
}

impl Default for Acme {
    fn default() -> Self {
        Self {
            directory: default_directory(),
            accept_terms: false,
            contact: Vec::new(),
            ca_file: None,
            resolvers: Vec::new(),
            nameservers: Vec::new(),
            propagation_timeout: default_propagation_timeout(),
            follow_cname: default_follow_cname(),
        }
    }
}

fn default_directory() -> String {
    LETS_ENCRYPT_STAGING.to_owned()
}

const fn default_propagation_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(120))
}

const fn default_follow_cname() -> bool {
    true
}

impl Acme {
    /// What is wrong with it, by key.
    #[must_use]
    pub fn problems(&self) -> Vec<(&'static str, String)> {
        let mut problems = Vec::new();
        if !self.accept_terms {
            problems.push((
                "accept_terms",
                format!(
                    "must be true: ordering certificates creates an account at {}, which accepts \
                     its terms of service",
                    self.directory
                ),
            ));
        }
        match self.directory.parse::<http::Uri>() {
            Ok(uri) if uri.scheme_str() == Some("https") && uri.host().is_some() => {}
            _ => problems.push(("directory", "must be an https:// URL".to_owned())),
        }
        for contact in &self.contact {
            if !contact.contains(':') {
                problems.push((
                    "contact",
                    format!("{contact:?} is not a URL; write mailto:{contact}"),
                ));
            }
        }
        if self.propagation_timeout.0 < Duration::from_secs(1) {
            problems.push(("propagation_timeout", "must be at least 1s".to_owned()));
        }
        problems
    }
}

/// One `[[certificate]]`: a certificate ACME keeps for listeners that name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Certificate {
    /// Unique among certificates; a listener's `tls.certificate` names it.
    pub name: InstanceName,
    /// The DNS names it covers, the first as its subject; `*.example.org` for a wildcard.
    pub names: Vec<String>,
    /// The `[[dns]]` provider that answers its challenges.
    pub dns: InstanceName,
    /// The CA's certificate profile to order (Let's Encrypt's `classic`, `tlsserver`,
    /// `shortlived`); the CA's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl Certificate {
    /// What is wrong with it, by key.
    #[must_use]
    pub fn problems(&self) -> Vec<(&'static str, String)> {
        let mut problems = Vec::new();
        if self.names.is_empty() {
            problems.push(("names", "list at least one DNS name".to_owned()));
        }
        for (i, name) in self.names.iter().enumerate() {
            if let Err(error) = check_name(name) {
                problems.push(("names", format!("{name:?}: {error}")));
            } else if self.names[..i]
                .iter()
                .any(|other| other.eq_ignore_ascii_case(name))
            {
                problems.push(("names", format!("{name:?} is listed twice")));
            }
        }
        problems
    }

    /// Its names, lowercase, in order.
    #[must_use]
    pub fn identifiers(&self) -> Vec<String> {
        self.names.iter().map(|n| n.to_ascii_lowercase()).collect()
    }
}

/// Checks one DNS name of a certificate: letters, digits and hyphens in labels of 1 to 63, at
/// least two labels, a wildcard only as the whole first label.
fn check_name(name: &str) -> Result<(), &'static str> {
    let bare = name.strip_prefix("*.").unwrap_or(name);
    if bare.len() > 253 {
        return Err("longer than 253 characters");
    }
    let labels: Vec<&str> = bare.split('.').collect();
    if labels.len() < 2 {
        return Err("needs at least two labels, as example.org");
    }
    for label in labels {
        if label.is_empty() || label.len() > 63 {
            return Err("has an empty label or one longer than 63 characters");
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(
                "a wildcard is only `*.` at the start; labels hold letters, digits and `-` (IDNs as punycode)",
            );
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err("a label starts or ends with `-`");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Acme, Certificate, check_name};

    fn certificate(names: &[&str]) -> Certificate {
        Certificate {
            name: cachedaddy_api::InstanceName::new("main").unwrap(),
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            dns: cachedaddy_api::InstanceName::new("dns").unwrap(),
            profile: None,
        }
    }

    #[test]
    fn names_are_dns_names_with_an_optional_leading_wildcard() {
        for good in [
            "cache.example.org",
            "*.cache.example.org",
            "xn--bcher-kva.example",
            "a-b.c",
        ] {
            assert_eq!(check_name(good), Ok(()), "{good}");
        }
        for bad in [
            "example",
            "*.example",
            "a.*.example.org",
            "*example.org",
            "-a.example.org",
            "a..example.org",
            "a b.example.org",
            "bücher.example",
        ] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_certificate_lists_names_once() {
        assert_eq!(
            certificate(&["a.example.org", "*.a.example.org"]).problems(),
            []
        );
        let problems = certificate(&["a.example.org", "A.example.org"]).problems();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].1.contains("twice"));
        assert_eq!(certificate(&[]).problems()[0].0, "names");
        assert_eq!(
            certificate(&["A.Example.org"]).identifiers(),
            ["a.example.org"]
        );
    }

    #[test]
    fn the_account_needs_the_terms_accepted_and_an_https_directory() {
        let problems = Acme::default().problems();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].0, "accept_terms");
        assert!(problems[0].1.contains("acme-staging-v02"), "{problems:?}");
        let acme = Acme {
            accept_terms: true,
            directory: "http://acme.example.org/dir".to_owned(),
            contact: vec!["ops@example.org".to_owned()],
            ..Acme::default()
        };
        let keys: Vec<_> = acme.problems().into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["directory", "contact"]);
        let acme = Acme {
            accept_terms: true,
            contact: vec!["mailto:ops@example.org".to_owned()],
            ..Acme::default()
        };
        assert_eq!(acme.problems(), []);
    }
}
