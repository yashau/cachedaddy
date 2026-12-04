//! One order, from account to certificate, with DNS-01 challenges: every record is created and
//! seen at every authoritative nameserver before the CA is asked to validate, and every record
//! created is deleted afterwards whatever happened.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cachedaddy_api::{Dns01Provider, RecordId, TxtRecord};
use hickory_proto::rr::Name;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, CertificateIdentifier, ChallengeType,
    Identifier, NewAccount, NewOrder, OrderStatus, RetryPolicy,
};
use tracing::{info, warn};

use crate::cert::Stored;
use crate::config::{Acme, Certificate};
use crate::dns;
use crate::http::Https;
use crate::store::State;

/// How long the CA has to validate every challenge, and then to issue.
const CA_TIMEOUT: Duration = Duration::from_secs(180);

/// Records created by an order, which its caller deletes once the order ends, also when the
/// order is dropped half-way (at shutdown).
pub type Published = Arc<Mutex<Vec<Created>>>;

/// A record and the provider's handle on it.
#[derive(Debug, Clone)]
pub struct Created {
    /// The record.
    pub record: TxtRecord,
    /// The provider's handle.
    pub id: RecordId,
}

/// What an order needs besides its certificate.
#[derive(Debug)]
pub struct Context {
    /// `[acme]`.
    pub acme: Acme,
    /// The recursive resolvers: `[acme] resolvers`, or the system's.
    pub resolvers: Vec<SocketAddr>,
    /// ACME's state.
    pub state: State,
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl Context {
    fn builder(&self) -> Result<instant_acme::AccountBuilder, String> {
        let https = Https::new(self.acme.ca_file.as_deref())?;
        Ok(Account::builder_with_http(Box::new(https)))
    }

    /// The account stored for the directory, without creating one: for renewal information.
    ///
    /// # Errors
    ///
    /// The metadata store's or the ACME server's error.
    pub async fn existing_account(&self) -> Result<Option<Account>, String> {
        let Some(credentials) = self
            .state
            .account(&self.acme.directory)
            .await
            .map_err(text)?
        else {
            return Ok(None);
        };
        let credentials: AccountCredentials = serde_json::from_value(credentials)
            .map_err(|error| format!("the stored ACME account does not parse: {error}"))?;
        let account = self
            .builder()?
            .from_credentials(credentials)
            .await
            .map_err(|error| format!("cannot reach the ACME server: {error}"))?;
        Ok(Some(account))
    }

    /// The account for the directory, created (and stored) if there is none.
    ///
    /// # Errors
    ///
    /// The metadata store's or the ACME server's error.
    pub async fn account(&self) -> Result<Account, String> {
        if let Some(account) = self.existing_account().await? {
            return Ok(account);
        }
        let contact: Vec<&str> = self.acme.contact.iter().map(String::as_str).collect();
        let (account, credentials) = self
            .builder()?
            .create(
                &NewAccount {
                    contact: &contact,
                    terms_of_service_agreed: self.acme.accept_terms,
                    only_return_existing: false,
                },
                self.acme.directory.clone(),
                None,
            )
            .await
            .map_err(|error| format!("cannot create an ACME account: {error}"))?;
        let credentials = serde_json::to_value(&credentials).map_err(text)?;
        self.state
            .put_account(&self.acme.directory, &credentials)
            .await
            .map_err(text)?;
        info!(directory = %self.acme.directory, id = account.id(), "ACME account created");
        Ok(account)
    }
}

/// Orders `certificate` and returns it, recording each challenge record it creates in
/// `published` (the caller deletes them). `replaces` names the certificate it renews, for ARI.
///
/// # Errors
///
/// Why the order failed, worded for a log line.
pub async fn order(
    context: &Context,
    certificate: &Certificate,
    provider: &dyn Dns01Provider,
    replaces: Option<CertificateIdentifier<'static>>,
    published: &Published,
) -> Result<Stored, String> {
    let account = context.account().await?;
    let names = certificate.identifiers();
    let identifiers: Vec<Identifier> = names.iter().cloned().map(Identifier::Dns).collect();
    let new_order = |replaces: Option<CertificateIdentifier<'static>>| {
        let mut order = NewOrder::new(&identifiers);
        if let Some(profile) = &certificate.profile {
            order = order.profile(profile);
        }
        if let Some(replaces) = replaces {
            order = order.replaces(replaces);
        }
        order
    };
    let mut order = match account.new_order(&new_order(replaces.clone())).await {
        Ok(order) => order,
        // A CA may refuse `replaces` (the old certificate was already replaced, or it is not
        // its own): order afresh, as lego does.
        Err(error) if replaces.is_some() => {
            warn!(certificate = %certificate.name, %error, "the CA refused the order as a renewal; ordering it afresh");
            account
                .new_order(&new_order(None))
                .await
                .map_err(|error| format!("the CA refused the order: {error}"))?
        }
        Err(error) => return Err(format!("the CA refused the order: {error}")),
    };

    // Every record first, then wait for all of them, then tell the CA: one propagation wait for
    // all the names.
    let challenges = pending_challenges(&mut order).await?;
    let mut waits = Vec::new();
    for (identifier, domain, value) in &challenges {
        let (record, servers) = publish(
            &context.acme,
            &context.resolvers,
            provider,
            domain,
            value,
            published,
        )
        .await?;
        info!(certificate = %certificate.name, %identifier, record = %record.name, zone = %record.zone, "challenge record created");
        waits.push((record, servers));
    }
    for (record, servers) in &waits {
        let name = Name::from_ascii(&record.name).map_err(text)?;
        dns::wait_visible(
            servers,
            &name,
            &record.value,
            context.acme.propagation_timeout.0,
        )
        .await?;
    }
    set_ready(&mut order).await?;

    let retries = RetryPolicy::new()
        .initial_delay(Duration::from_millis(500))
        .backoff(1.5)
        .timeout(CA_TIMEOUT);
    let status = order.poll_ready(&retries).await.map_err(text)?;
    if status != OrderStatus::Ready {
        return Err(format!(
            "the CA did not validate the challenges ({status:?}): {}",
            failed_challenges(&mut order).await
        ));
    }
    let key = order
        .finalize()
        .await
        .map_err(|error| format!("the CA refused to finalise the order: {error}"))?;
    let chain = order
        .poll_certificate(&retries)
        .await
        .map_err(|error| format!("the CA did not issue the certificate: {error}"))?;
    Ok(Stored {
        directory: context.acme.directory.clone(),
        names,
        profile: certificate.profile.clone(),
        chain,
        key,
    })
}

/// The DNS-01 challenges still to answer: each identifier as the CA words it, its domain and
/// the TXT value.
async fn pending_challenges(
    order: &mut instant_acme::Order,
) -> Result<Vec<(String, String, String)>, String> {
    let mut challenges = Vec::new();
    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let mut authorization = authorization.map_err(text)?;
        match authorization.status {
            AuthorizationStatus::Pending => {}
            // Validated for this account recently: nothing to prove.
            AuthorizationStatus::Valid => continue,
            status => {
                return Err(format!(
                    "the authorisation for {} is {status:?}",
                    authorization.identifier()
                ));
            }
        }
        let identifier = authorization.identifier().to_string();
        let challenge = authorization
            .challenge(ChallengeType::Dns01)
            .ok_or_else(|| format!("the CA offers no DNS-01 challenge for {identifier}"))?;
        let domain = match challenge.identifier().identifier {
            Identifier::Dns(domain) => domain.clone(),
            other => return Err(format!("cannot answer a DNS challenge for {other:?}")),
        };
        let value = challenge.key_authorization().dns_value();
        challenges.push((identifier, domain, value));
    }
    Ok(challenges)
}

/// Tells the CA every pending challenge is ready to validate.
async fn set_ready(order: &mut instant_acme::Order) -> Result<(), String> {
    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let mut authorization = authorization.map_err(text)?;
        if authorization.status != AuthorizationStatus::Pending {
            continue;
        }
        let identifier = authorization.identifier().to_string();
        let mut challenge = authorization
            .challenge(ChallengeType::Dns01)
            .ok_or_else(|| format!("the CA offers no DNS-01 challenge for {identifier}"))?;
        challenge.set_ready().await.map_err(text)?;
    }
    Ok(())
}

/// What the CA said of each failed challenge.
async fn failed_challenges(order: &mut instant_acme::Order) -> String {
    let mut reasons = Vec::new();
    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let Ok(mut authorization) = authorization else {
            continue;
        };
        if authorization.refresh().await.is_err() {
            continue;
        }
        let identifier = authorization.identifier().to_string();
        for challenge in &authorization.challenges {
            if let Some(error) = &challenge.error {
                reasons.push(format!("{identifier}: {error}"));
            }
        }
    }
    if reasons.is_empty() {
        "the CA gave no reason".to_owned()
    } else {
        reasons.join("; ")
    }
}

/// Finds where the record for `domain`'s challenge goes and creates it with `value`, recording
/// it in `published` ([`clean_up`] deletes it); returns it with the servers that must serve it
/// before the CA is asked to validate.
///
/// `_acme-challenge.<domain>` is followed through its CNAMEs (with `follow_cname`) by
/// `resolvers`; the record goes where they end, in the zone holding that name (its SOA), and the
/// servers are that zone's nameservers (its NS records, or `nameservers`), none when the
/// provider reports propagation itself. So when the challenge name is a CNAME into a challenge
/// zone, the record, the zone the provider is told and the servers waited on are all the
/// challenge zone's, never the certificate names' zone.
///
/// # Errors
///
/// A lookup that failed or the provider's error, worded for a log line.
pub async fn publish(
    acme: &Acme,
    resolvers: &[SocketAddr],
    provider: &dyn Dns01Provider,
    domain: &str,
    value: &str,
    published: &Published,
) -> Result<(TxtRecord, Vec<SocketAddr>), String> {
    let challenge = Name::from_ascii(format!("_acme-challenge.{domain}."))
        .map_err(|error| format!("_acme-challenge.{domain} is not a DNS name: {error}"))?;
    let name = if acme.follow_cname {
        dns::follow_cnames(resolvers, &challenge)
            .await
            .map_err(|error| format!("cannot look up {challenge}: {error}"))?
    } else {
        challenge
    };
    let zone = dns::find_zone(resolvers, &name)
        .await
        .map_err(|error| format!("cannot find the zone of {name}: {error}"))?;
    // A provider that reports propagation itself returns from `create` only once its service has
    // the record everywhere: nothing to ask.
    let servers = if provider.needs().reports_propagation {
        Vec::new()
    } else if acme.nameservers.is_empty() {
        dns::nameservers(resolvers, &zone)
            .await
            .map_err(|error| format!("cannot find {zone}'s nameservers: {error}"))?
    } else {
        acme.nameservers.clone()
    };
    let record = TxtRecord {
        name: fqdn(&name),
        zone: fqdn(&zone),
        value: value.to_owned(),
    };
    let id = provider
        .create(record.clone())
        .await
        .map_err(|error| format!("cannot create the TXT record {}: {error}", record.name))?;
    published
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Created {
            record: record.clone(),
            id,
        });
    Ok((record, servers))
}

/// A name as text, lowercase, with its trailing dot.
fn fqdn(name: &Name) -> String {
    let mut text = name.to_lowercase().to_ascii();
    if !text.ends_with('.') {
        text.push('.');
    }
    text
}

/// Deletes every record in `published`, logging the ones that fail.
pub async fn clean_up(provider: &dyn Dns01Provider, published: &Published) {
    let records = std::mem::take(&mut *published.lock().unwrap_or_else(PoisonError::into_inner));
    for created in records {
        if let Err(error) = provider.delete(created.record.clone(), created.id).await {
            warn!(record = %created.record.name, %error, "cannot delete a challenge record; delete it by hand");
        }
    }
}
