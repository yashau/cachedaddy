//! The manager: one task per `[[certificate]]`, which keeps its certificate current.
//!
//! Every replica runs the same loop for every certificate. It serves what the metadata store
//! holds, picks up what another replica stored, and decides when to renew (the CA's ARI window,
//! else two-thirds of the lifetime). When renewal is due it asks the coordinator for the
//! certificate's lease; the replica granted it orders, the others wait and pick the result up from
//! the store. A failed order keeps the certificate being served, and the next try backs off.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cachedaddy_api::{
    Acquired, CacheKey, CacheName, Coordinator, Dns01Provider, EntryKey, InstanceName, Lease,
    LeaseKey, MetadataStore,
};
use cachedaddy_core::Certificates;
use cachedaddy_core::stats::rfc3339;
use instant_acme::CertificateIdentifier;
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Gauge, Meter};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::cert::{self, Parsed, Slot, Stored};
use crate::config::{Acme, Certificate};
use crate::order::{self, Context, Published};
use crate::store::{Failures, State};
use crate::timing;

/// How long a replica that found another holding the lease waits before looking again.
const HELD_WAIT: Duration = Duration::from_secs(15);

/// How often a task re-reads the store between its own looks, so a certificate another replica
/// renewed is served here within about a minute rather than at this replica's own renewal time
/// (up to 12 hours away): behind a load balancer, replicas serve the same certificate.
pub const PICK_UP: Duration = Duration::from_mins(1);

/// How long a shutdown waits for an order to delete its challenge records.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(10);

/// The part a certificate's lease names: the largest a coordinator stores (PostgreSQL's
/// `bigint`, so `i64::MAX`), which no fetch reaches, so no cache's key can collide with it.
const LEASE_PART: u64 = i64::MAX.unsigned_abs();

/// The lease key of a certificate's orders. Leases are keyed like fetches, with
/// [`LEASE_PART`] as the part.
fn lease_key(name: &InstanceName) -> LeaseKey {
    LeaseKey::Fetch {
        entry: EntryKey {
            cache: CacheName::new("acme").expect("a valid name"),
            key: CacheKey::new(format!("certificate/{name}")),
        },
        part: Some(LEASE_PART),
    }
}

/// Why a certificate is (or is not yet) to be ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Order now, for this reason.
    Order(&'static str),
    /// Renew at this time.
    At(SystemTime),
}

/// Whether to order `certificate` now, given what is served (`current`) and when the CA's
/// renewal information says to renew it (`ari`).
#[must_use]
pub fn decide(
    certificate: &Certificate,
    directory: &str,
    current: Option<(&Stored, &Parsed)>,
    ari: Option<SystemTime>,
    now: SystemTime,
) -> Decision {
    let Some((stored, parsed)) = current else {
        return Decision::Order("no certificate is stored");
    };
    if stored.names != certificate.identifiers() {
        return Decision::Order("the names changed");
    }
    if stored.directory != directory {
        return Decision::Order("the ACME directory changed");
    }
    if stored.profile != certificate.profile {
        return Decision::Order("the profile changed");
    }
    if parsed.not_after <= now {
        return Decision::Order("the certificate has expired");
    }
    let at = match ari {
        // The CA's time, but never so late that a failed order cannot be retried in time.
        Some(ari) => ari.min(timing::latest(parsed.not_before, parsed.not_after)),
        None => timing::fallback(parsed.not_before, parsed.not_after),
    };
    if at <= now {
        Decision::Order(if ari.is_some() {
            "the CA's renewal window has begun"
        } else {
            "two-thirds of its lifetime has passed"
        })
    } else {
        Decision::At(at)
    }
}

#[derive(Debug)]
struct Instruments {
    orders: Counter<u64>,
    not_after: Gauge<u64>,
    failures: Gauge<u64>,
}

impl Instruments {
    fn new(meter: &Meter) -> Self {
        Self {
            orders: meter
                .u64_counter("cachedaddy.acme.orders")
                .with_description(
                    "Certificate orders finished, by certificate and result (issued, failed)",
                )
                .build(),
            not_after: meter
                .u64_gauge("cachedaddy.certificate.not_after")
                .with_unit("s")
                .with_description(
                    "When the certificate served expires, in seconds since the Unix epoch",
                )
                .build(),
            failures: meter
                .u64_gauge("cachedaddy.acme.failures")
                .with_description("Failed orders in a row since the certificate's last issuance")
                .build(),
        }
    }
}

/// Keeps every configured certificate current.
#[derive(Debug)]
pub struct Manager {
    slots: BTreeMap<String, Arc<Slot>>,
    stop: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

/// What [`Manager::start`] needs.
#[derive(Debug)]
pub struct Setup {
    /// `[acme]`.
    pub acme: Acme,
    /// Every `[[certificate]]`.
    pub certificates: Vec<Certificate>,
    /// The `[[dns]]` providers by name.
    pub providers: BTreeMap<InstanceName, Arc<dyn Dns01Provider>>,
    /// Where ACME's state lives.
    pub metadata: Arc<dyn MetadataStore>,
    /// Who orders when several replicas share the state.
    pub coordinator: Arc<dyn Coordinator>,
    /// How often each task re-reads the store for another replica's certificate: [`PICK_UP`].
    pub pick_up: Duration,
}

impl Manager {
    /// Loads every stored certificate into its slot, then keeps each current in the background.
    /// Never waits for the network: a certificate not stored yet is ordered in the background,
    /// and its listeners refuse handshakes until it is issued.
    ///
    /// # Errors
    ///
    /// No resolvers (none configured and none in `/etc/resolv.conf`), a certificate naming a
    /// provider that is not configured, or the metadata store's error.
    pub async fn start(setup: Setup, meter: &Meter) -> Result<Self, String> {
        let Setup {
            acme,
            certificates,
            providers,
            metadata,
            coordinator,
            pick_up,
        } = setup;
        let resolvers = if acme.resolvers.is_empty() && !certificates.is_empty() {
            let text = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
            let found = crate::dns::system_resolvers(&text);
            if found.is_empty() {
                return Err(
                    "acme: /etc/resolv.conf names no nameserver; set [acme] resolvers".to_owned(),
                );
            }
            found
        } else {
            acme.resolvers.clone()
        };
        let context = Arc::new(Context {
            acme,
            resolvers,
            state: State::new(metadata),
        });
        let instruments = Arc::new(Instruments::new(meter));
        let (stop, _) = watch::channel(false);
        let mut slots = BTreeMap::new();
        let mut tasks = Vec::new();
        for certificate in certificates {
            let provider = providers.get(&certificate.dns).cloned().ok_or_else(|| {
                format!(
                    "certificate.{}: no [[dns]] provider is named {:?}",
                    certificate.name, certificate.dns
                )
            })?;
            let slot = Arc::new(Slot::default());
            let current = load(&context.state, &certificate).await?;
            if let Some((_, parsed)) = &current {
                slot.set(Arc::clone(&parsed.certified));
                record_expiry(&instruments, &certificate.name, parsed);
            }
            slots.insert(certificate.name.as_str().to_owned(), Arc::clone(&slot));
            let keeper = Keeper {
                certificate,
                provider,
                context: Arc::clone(&context),
                coordinator: Arc::clone(&coordinator),
                slot,
                current,
                ari: None,
                instruments: Arc::clone(&instruments),
                pick_up,
                stop: stop.subscribe(),
            };
            tasks.push(tokio::spawn(keeper.run()));
        }
        Ok(Self {
            slots,
            stop,
            tasks: Mutex::new(tasks),
        })
    }

    /// Each certificate's resolver, by name, for the listeners.
    #[must_use]
    pub fn certificates(&self) -> Certificates {
        self.slots
            .iter()
            .map(|(name, slot)| (name.clone(), Arc::clone(slot) as _))
            .collect()
    }

    /// Whether every certificate has something to serve.
    #[must_use]
    pub fn all_issued(&self) -> bool {
        self.slots.values().all(|slot| slot.is_set())
    }

    /// Stops every task. An order in flight is abandoned after its challenge records are
    /// deleted (for up to 10 s).
    pub async fn shutdown(&self) {
        self.stop.send_replace(true);
        let tasks = std::mem::take(
            &mut *self
                .tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for mut task in tasks {
            if tokio::time::timeout(SHUTDOWN_WAIT, &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

/// The certificate stored for `certificate`, if it parses; a document that does not is logged
/// and treated as absent, so it is ordered again.
async fn load(
    state: &State,
    certificate: &Certificate,
) -> Result<Option<(Stored, Parsed)>, String> {
    let stored = state
        .certificate(certificate.name.as_str())
        .await
        .map_err(|error| {
            format!(
                "certificate.{}: cannot read the stored certificate: {error}",
                certificate.name
            )
        })?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    match cert::parse(&stored) {
        Ok(parsed) => Ok(Some((stored, parsed))),
        Err(error) => {
            error!(certificate = %certificate.name, %error, "the stored certificate is unusable; ordering a new one");
            Ok(None)
        }
    }
}

fn record_expiry(instruments: &Instruments, name: &InstanceName, parsed: &Parsed) {
    let seconds = parsed
        .not_after
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    instruments.not_after.record(
        seconds,
        &[KeyValue::new("certificate", name.as_str().to_owned())],
    );
}

/// Where a certificate about to be served came from.
#[derive(Debug, Clone, Copy)]
enum Source {
    /// This replica's order.
    Issued,
    /// The metadata store: another replica's order, or a newer one.
    Store,
}

/// Logs that `parsed` is served from now on, with its validity as RFC 3339 timestamps.
fn log_serving(name: &str, parsed: &Parsed, source: Source) {
    let not_before = rfc3339(parsed.not_before);
    let not_after = rfc3339(parsed.not_after);
    match source {
        Source::Issued => {
            info!(certificate = name, serial = %parsed.serial, %not_before, %not_after, "certificate issued and serving");
        }
        Source::Store => {
            info!(certificate = name, serial = %parsed.serial, %not_before, %not_after, "serving the certificate from the store");
        }
    }
}

/// When the CA's renewal information says to renew, for one certificate.
#[derive(Debug, Clone, Copy)]
struct Ari {
    /// The certificate it is for, by its expiry (a new certificate needs new information).
    not_after: SystemTime,
    /// When to renew.
    renew_at: SystemTime,
    /// When to ask again.
    check_at: SystemTime,
}

/// The task keeping one certificate current.
struct Keeper {
    certificate: Certificate,
    provider: Arc<dyn Dns01Provider>,
    context: Arc<Context>,
    coordinator: Arc<dyn Coordinator>,
    slot: Arc<Slot>,
    current: Option<(Stored, Parsed)>,
    ari: Option<Ari>,
    instruments: Arc<Instruments>,
    pick_up: Duration,
    stop: watch::Receiver<bool>,
}

/// What one look at the certificate decided.
enum Next {
    /// Look again after this long.
    Sleep(Duration),
    /// Stop: the manager is shutting down.
    Stop,
}

impl Keeper {
    fn name(&self) -> &str {
        self.certificate.name.as_str()
    }

    fn attributes(&self, result: &'static str) -> [KeyValue; 2] {
        [
            KeyValue::new("certificate", self.name().to_owned()),
            KeyValue::new("result", result),
        ]
    }

    async fn run(mut self) {
        loop {
            let next = self.step().await;
            match next {
                Next::Stop => return,
                Next::Sleep(wait) => {
                    debug!(certificate = self.name(), wait = ?wait, "next look at the certificate");
                    tokio::select! {
                        _ = self.stop.wait_for(|stop| *stop) => return,
                        () = tokio::time::sleep(wait) => {}
                    }
                }
            }
        }
    }

    fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    /// Serves `stored` from the next handshake on.
    fn serve(&mut self, stored: Stored, parsed: Parsed) {
        self.slot.set(Arc::clone(&parsed.certified));
        record_expiry(&self.instruments, &self.certificate.name, &parsed);
        self.current = Some((stored, parsed));
    }

    /// Takes up a certificate in the store that is not the one served (another replica's, or a
    /// newer one), if it is valid longer.
    async fn pick_up(&mut self) {
        let loaded = match load(&self.context.state, &self.certificate).await {
            Ok(loaded) => loaded,
            Err(error) => {
                warn!(certificate = self.name(), %error, "cannot read the stored certificate");
                return;
            }
        };
        let Some((stored, parsed)) = loaded else {
            return;
        };
        let newer = match &self.current {
            None => true,
            Some((current, served)) => {
                current.chain != stored.chain && parsed.not_after > served.not_after
            }
        };
        if newer {
            log_serving(self.name(), &parsed, Source::Store);
            self.serve(stored, parsed);
        }
    }

    /// The CA's renewal window for the certificate served, asked at most as often as the CA's
    /// `Retry-After` allows; `None` without renewal information (no account stored yet, a CA
    /// without ARI, a certificate without an authority key identifier, or the CA not answering).
    async fn renewal_time(&mut self, now: SystemTime) -> Option<SystemTime> {
        let (_, parsed) = self.current.as_ref()?;
        let not_after = parsed.not_after;
        if let Some(ari) = self
            .ari
            .filter(|ari| ari.not_after == not_after && ari.check_at > now)
        {
            return Some(ari.renew_at);
        }
        let identifier: CertificateIdentifier<'static> = parsed.ari.clone()?;
        let account = match self.context.existing_account().await {
            Ok(Some(account)) => account,
            Ok(None) => return None,
            Err(error) => {
                debug!(certificate = self.name(), %error, "no renewal information");
                return self.ari.map(|ari| ari.renew_at);
            }
        };
        match account.renewal_info(&identifier).await {
            Ok((info, retry_after)) => {
                let window = info.suggested_window;
                let renew_at = timing::in_window(
                    window.start.into(),
                    window.end.into(),
                    now,
                    timing::random(),
                );
                let wait = retry_after.clamp(timing::MIN_CHECK, timing::MAX_CHECK);
                debug!(certificate = self.name(), renew_at = %rfc3339(renew_at), explanation = ?info.explanation_url, "renewal information");
                self.ari = Some(Ari {
                    not_after,
                    renew_at,
                    check_at: now + wait,
                });
                Some(renew_at)
            }
            Err(instant_acme::Error::Unsupported(_)) => None,
            Err(error) => {
                debug!(certificate = self.name(), %error, "the CA's renewal information did not answer");
                self.ari
                    .filter(|ari| ari.not_after == not_after)
                    .map(|ari| ari.renew_at)
            }
        }
    }

    async fn step(&mut self) -> Next {
        if self.stopping() {
            return Next::Stop;
        }
        self.pick_up().await;
        let now = SystemTime::now();
        let ari = self.renewal_time(now).await;
        let decision = decide(
            &self.certificate,
            &self.context.acme.directory,
            self.current.as_ref().map(|(s, p)| (s, p)),
            ari,
            now,
        );
        let check = self
            .ari
            .map_or(timing::MAX_CHECK, |ari| timing::until(ari.check_at, now));
        let reason = match decision {
            Decision::At(at) => {
                // Each look starts by picking up what the store holds.
                return Next::Sleep(
                    timing::until(at, now)
                        .min(check)
                        .min(self.pick_up)
                        .max(Duration::from_secs(1)),
                );
            }
            Decision::Order(reason) => reason,
        };
        let failures = match self.context.state.failures(self.name()).await {
            Ok(failures) => failures,
            Err(error) => {
                warn!(certificate = self.name(), %error, "cannot read the certificate's failures");
                return Next::Sleep(timing::backoff(1));
            }
        };
        self.instruments.failures.record(
            u64::from(failures.count),
            &[KeyValue::new("certificate", self.name().to_owned())],
        );
        if failures.count > 0 {
            let retry_at = failures.time() + timing::backoff(failures.count);
            if retry_at > now {
                debug!(
                    certificate = self.name(),
                    failures = failures.count,
                    "backing off after failed orders"
                );
                return Next::Sleep(timing::until(retry_at, now).max(Duration::from_secs(1)));
            }
        }
        let lease = match self
            .coordinator
            .acquire(lease_key(&self.certificate.name))
            .await
        {
            Ok(Acquired::Granted(lease)) => lease,
            Ok(Acquired::Held { owner }) => {
                debug!(certificate = self.name(), %owner, "another replica is ordering the certificate");
                return Next::Sleep(HELD_WAIT);
            }
            Err(error) => {
                warn!(certificate = self.name(), %error, "cannot ask for the certificate's lease");
                return Next::Sleep(HELD_WAIT);
            }
        };
        let next = self.with_lease(lease.clone(), reason, failures).await;
        // Renewals keep the key and token, so this releases the latest of them; a lease lost to
        // another replica (another token) is left alone.
        if let Err(error) = self.coordinator.release(lease).await {
            warn!(certificate = self.name(), %error, "cannot release the certificate's lease");
        }
        next
    }

    /// Orders under `lease`, keeping it alive meanwhile; stops the order if the lease is lost.
    async fn with_lease(&mut self, lease: Lease, reason: &'static str, failures: Failures) -> Next {
        // Another replica may have finished an order while this one waited for the lease.
        self.pick_up().await;
        let now = SystemTime::now();
        let ari = self.ari.filter(|ari| {
            self.current
                .as_ref()
                .is_some_and(|(_, parsed)| parsed.not_after == ari.not_after)
        });
        if let Decision::At(_) = decide(
            &self.certificate,
            &self.context.acme.directory,
            self.current.as_ref().map(|(s, p)| (s, p)),
            ari.map(|ari| ari.renew_at),
            now,
        ) {
            return Next::Sleep(Duration::from_secs(1));
        }
        let (lost_tx, mut lost) = watch::channel(false);
        let keepalive = tokio::spawn(keep_alive(Arc::clone(&self.coordinator), lease, lost_tx));
        info!(certificate = self.name(), names = ?self.certificate.names, reason, "ordering the certificate");
        let replaces = self
            .current
            .as_ref()
            .filter(|(stored, _)| stored.directory == self.context.acme.directory)
            .and_then(|(_, parsed)| parsed.ari.clone())
            .filter(|_| self.ari.is_some());
        let published: Published = Published::default();
        let ordered = {
            let order = order::order(
                &self.context,
                &self.certificate,
                &*self.provider,
                replaces,
                &published,
            );
            let mut stop = self.stop.clone();
            tokio::select! {
                result = order => Some(result),
                _ = stop.wait_for(|stop| *stop) => None,
                _ = lost.wait_for(|lost| *lost) => Some(Err("the certificate's lease was lost to another replica; it orders instead".to_owned())),
            }
        };
        order::clean_up(&*self.provider, &published).await;
        keepalive.abort();
        let Some(result) = ordered else {
            info!(certificate = self.name(), "order abandoned at shutdown");
            return Next::Stop;
        };
        self.finished(result, &failures).await
    }
    /// Serves and stores a new certificate, or records a failed order; says when to look again.
    async fn finished(&mut self, result: Result<Stored, String>, failures: &Failures) -> Next {
        let result = result.and_then(|stored| cert::parse(&stored).map(|parsed| (stored, parsed)));
        match result {
            Ok((stored, parsed)) => {
                if let Err(error) = self
                    .context
                    .state
                    .put_certificate(self.name(), &stored)
                    .await
                {
                    // Served from memory until the next restart; the store is retried on the
                    // next renewal.
                    error!(certificate = self.name(), %error, "cannot store the new certificate; serving it from memory");
                }
                if failures.count > 0
                    && let Err(error) = self
                        .context
                        .state
                        .put_failures(self.name(), &Failures::default())
                        .await
                {
                    warn!(certificate = self.name(), %error, "cannot clear the certificate's failures");
                }
                self.instruments.orders.add(1, &self.attributes("issued"));
                self.instruments
                    .failures
                    .record(0, &[KeyValue::new("certificate", self.name().to_owned())]);
                log_serving(self.name(), &parsed, Source::Issued);
                self.ari = None;
                self.serve(stored, parsed);
                Next::Sleep(Duration::from_secs(1))
            }
            Err(error) => {
                let failures = Failures {
                    count: failures.count.saturating_add(1),
                    at: SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                    error: error.clone(),
                };
                if let Err(error) = self
                    .context
                    .state
                    .put_failures(self.name(), &failures)
                    .await
                {
                    warn!(certificate = self.name(), %error, "cannot record the failed order");
                }
                self.instruments.orders.add(1, &self.attributes("failed"));
                self.instruments.failures.record(
                    u64::from(failures.count),
                    &[KeyValue::new("certificate", self.name().to_owned())],
                );
                let retry = timing::backoff(failures.count);
                if let Some((_, parsed)) = &self.current {
                    error!(certificate = self.name(), %error, failures = failures.count, retry_in = ?retry, serving_until = ?parsed.not_after, "the order failed; the certificate served stays");
                } else {
                    error!(certificate = self.name(), %error, failures = failures.count, retry_in = ?retry, "the order failed; the listeners have no certificate yet");
                }
                Next::Sleep(retry)
            }
        }
    }
}

/// Renews `lease` halfway to each expiry until aborted; sets `lost` if it is lost, or cannot be
/// renewed before it lapses. A renewal keeps the key and token, so the caller releases the lease
/// it was granted.
async fn keep_alive(
    coordinator: Arc<dyn Coordinator>,
    mut lease: Lease,
    lost: watch::Sender<bool>,
) {
    loop {
        // On the monotonic clock, as the lease is (see `Lease::expires_at`).
        let left = tokio::time::Instant::from_std(lease.expires_at)
            .saturating_duration_since(tokio::time::Instant::now());
        tokio::time::sleep((left / 2).max(Duration::from_millis(200))).await;
        match coordinator.renew(lease.clone()).await {
            Ok(Some(renewed)) => lease = renewed,
            Ok(None) => {
                lost.send_replace(true);
                return;
            }
            Err(error) => {
                warn!(%error, "cannot renew the certificate's lease");
                if tokio::time::Instant::from_std(lease.expires_at) <= tokio::time::Instant::now() {
                    lost.send_replace(true);
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use cachedaddy_api::InstanceName;

    use super::{Decision, Source, decide, lease_key, log_serving};
    use crate::cert::{self, tests::stored};
    use crate::config::Certificate;

    const DAY: u64 = 86_400;
    const START: u64 = 1_800_000_000;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(START + secs)
    }

    fn certificate(names: &[&str]) -> Certificate {
        Certificate {
            name: InstanceName::new("main").unwrap(),
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            dns: InstanceName::new("dns").unwrap(),
            profile: None,
        }
    }

    #[test]
    fn renewal_follows_the_lifetime_without_renewal_information() {
        let wanted = certificate(&["a.example.org", "*.a.example.org"]);
        let s = stored(&["a.example.org", "*.a.example.org"], START, 90);
        let p = cert::parse(&s).unwrap();
        let dir = s.directory.clone();
        assert_eq!(
            decide(&wanted, &dir, None, None, at(0)),
            Decision::Order("no certificate is stored")
        );
        assert_eq!(
            decide(&wanted, &dir, Some((&s, &p)), None, at(DAY)),
            Decision::At(at(60 * DAY))
        );
        assert_eq!(
            decide(&wanted, &dir, Some((&s, &p)), None, at(60 * DAY)),
            Decision::Order("two-thirds of its lifetime has passed")
        );
        assert_eq!(
            decide(&wanted, &dir, Some((&s, &p)), None, at(91 * DAY)),
            Decision::Order("the certificate has expired")
        );
    }

    #[test]
    fn renewal_information_moves_the_renewal() {
        let wanted = certificate(&["a.example.org"]);
        let s = stored(&["a.example.org"], START, 90);
        let p = cert::parse(&s).unwrap();
        let dir = s.directory.clone();
        // Earlier than two-thirds (a revocation coming), and later.
        assert_eq!(
            decide(&wanted, &dir, Some((&s, &p)), Some(at(5 * DAY)), at(DAY)),
            Decision::At(at(5 * DAY))
        );
        assert_eq!(
            decide(&wanted, &dir, Some((&s, &p)), Some(at(DAY)), at(DAY)),
            Decision::Order("the CA's renewal window has begun")
        );
        assert_eq!(
            decide(
                &wanted,
                &dir,
                Some((&s, &p)),
                Some(at(70 * DAY)),
                at(65 * DAY)
            ),
            Decision::At(at(70 * DAY))
        );
        // A window reaching into the last sixth of the lifetime renews at its start: a failed
        // order still has fifteen days to be retried.
        assert_eq!(
            decide(
                &wanted,
                &dir,
                Some((&s, &p)),
                Some(at(89 * DAY)),
                at(65 * DAY)
            ),
            Decision::At(at(75 * DAY))
        );
    }

    #[test]
    fn a_changed_order_is_ordered_at_once() {
        let s = stored(&["a.example.org"], START, 90);
        let p = cert::parse(&s).unwrap();
        let dir = s.directory.clone();
        assert_eq!(
            decide(
                &certificate(&["a.example.org", "b.example.org"]),
                &dir,
                Some((&s, &p)),
                None,
                at(DAY)
            ),
            Decision::Order("the names changed")
        );
        assert_eq!(
            decide(
                &certificate(&["a.example.org"]),
                "https://other.example/dir",
                Some((&s, &p)),
                None,
                at(DAY)
            ),
            Decision::Order("the ACME directory changed")
        );
        let mut profiled = certificate(&["a.example.org"]);
        profiled.profile = Some("shortlived".to_owned());
        assert_eq!(
            decide(&profiled, &dir, Some((&s, &p)), None, at(DAY)),
            Decision::Order("the profile changed")
        );
        // Names are compared lowercase, as ordered.
        assert_eq!(
            decide(
                &certificate(&["A.Example.org"]),
                &dir,
                Some((&s, &p)),
                None,
                at(DAY)
            ),
            Decision::At(at(60 * DAY))
        );
    }

    #[test]
    fn the_lease_key_is_no_fetch_s() {
        let cachedaddy_api::LeaseKey::Fetch { entry, part } =
            lease_key(&InstanceName::new("main").unwrap())
        else {
            panic!("a certificate's lease is keyed like a fetch");
        };
        assert_eq!(entry.cache.as_str(), "acme");
        assert_eq!(entry.key.as_str(), "certificate/main");
        // The PostgreSQL coordinator stores the part as a bigint and refuses anything larger.
        let part = part.unwrap();
        assert!(i64::try_from(part).is_ok(), "{part} does not fit a bigint");
        assert_eq!(part, i64::MAX.unsigned_abs());
    }

    /// A writer that keeps what a subscriber writes, for a test to read.
    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn serving_logs_the_validity_as_rfc3339() {
        // From 2027-01-15T08:00:00Z, for 90 days.
        let parsed = cert::parse(&stored(&["a.example.org"], 1_800_000_000, 90)).unwrap();
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            log_serving("main", &parsed, Source::Issued);
            log_serving("main", &parsed, Source::Store);
        });
        let logged = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2, "{logged}");
        for line in lines {
            assert!(
                line.contains("not_before=2027-01-15T08:00:00Z")
                    && line.contains("not_after=2027-04-15T08:00:00Z"),
                "{line}"
            );
        }
    }
}
