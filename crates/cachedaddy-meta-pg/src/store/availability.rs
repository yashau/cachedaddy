//! Whether PostgreSQL answers, as the store's calls and probes find it: the store's
//! [`MetadataCondition`] for `/readyz` and `/metrics`. Out of service from a call that could not
//! reach the server, in service again from the next that did; each time it goes out counts as
//! an outage.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use cachedaddy_api::{Error, MetadataCondition, Result};

/// The store's availability, updated by its calls.
#[derive(Debug, Default)]
pub(crate) struct Availability {
    out: AtomicBool,
    outages: AtomicU64,
}

impl Availability {
    /// Notes what a call found and passes its result on: [`Error::Unavailable`] (the server
    /// could not be reached) takes the store out of service; a result the server gave puts it
    /// back. Other errors (the store's own) change nothing.
    pub(crate) fn saw<T>(&self, result: Result<T>) -> Result<T> {
        match &result {
            Ok(_) => {
                if self.out.swap(false, Ordering::AcqRel) {
                    tracing::info!("the metadata store reaches PostgreSQL again");
                }
            }
            Err(Error::Unavailable(error)) => {
                if !self.out.swap(true, Ordering::AcqRel) {
                    self.outages.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(%error, "the metadata store cannot reach PostgreSQL: out of service until it can");
                }
            }
            Err(_) => {}
        }
        result
    }

    /// The condition it gives the store.
    pub(crate) fn condition(&self) -> MetadataCondition {
        MetadataCondition {
            in_service: !self.out.load(Ordering::Acquire),
            outages: self.outages.load(Ordering::Relaxed),
            ..MetadataCondition::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::Error;

    use super::Availability;

    #[test]
    fn unreachable_takes_it_out_once_and_an_answer_brings_it_back() {
        let availability = Availability::default();
        assert!(availability.condition().in_service);
        let unreachable = || Err::<(), _>(Error::Unavailable("refused".to_owned()));
        assert!(availability.saw(unreachable()).is_err());
        assert!(availability.saw(unreachable()).is_err());
        let condition = availability.condition();
        assert!(!condition.in_service);
        assert_eq!(
            condition.outages, 1,
            "one outage, however many calls failed"
        );
        // The store's own error says nothing of the server.
        let _ = availability.saw(Err::<(), _>(Error::Invalid("no".to_owned())));
        assert!(!availability.condition().in_service);
        assert_eq!(availability.saw(Ok(7)).unwrap(), 7);
        assert!(availability.condition().in_service);
        let _ = availability.saw(unreachable());
        assert_eq!(availability.condition().outages, 2);
    }
}
