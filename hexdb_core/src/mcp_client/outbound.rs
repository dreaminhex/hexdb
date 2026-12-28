//! Short-lived execution capacity belongs to an Overseer term. Never hold
//! the rate or credential maps across a provider request.
use super::Failure;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::{watch, Semaphore, SemaphorePermit};

pub(crate) struct Outbound {
    slots: Semaphore,
    backoff: Mutex<HashMap<String, Instant>>,
    term: watch::Sender<()>,
}

impl Default for Outbound {
    fn default() -> Self {
        Self {
            slots: Semaphore::new(8),
            backoff: Mutex::default(),
            term: watch::channel(()).0,
        }
    }
}

impl Outbound {
    pub(crate) fn stop(&self) {
        self.term.send_replace(());
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<()> {
        self.term.subscribe()
    }

    pub(super) fn enter(&self, provider: &str) -> Result<SemaphorePermit<'_>, Failure> {
        if let Some(until) = self.backoff.lock().unwrap().get(provider) {
            let delay = until.saturating_duration_since(Instant::now());
            if !delay.is_zero() {
                return Err(Failure::Throttled(delay.as_millis() as u64));
            }
        }
        self.slots.try_acquire().map_err(|_| Failure::Throttled(1000))
    }

    pub(super) fn record(&self, provider: &str, failure: &Failure) {
        let delay = match failure {
            Failure::Throttled(ms) => Duration::from_millis(*ms),
            Failure::Unavailable(_) | Failure::Timeout => Duration::from_secs(2),
            _ => return,
        };
        let until = Instant::now() + delay;
        let mut backoff = self.backoff.lock().unwrap();
        backoff.entry(provider.to_owned()).and_modify(|t| *t = (*t).max(until)).or_insert(until);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limits_are_bounded_and_an_outage_only_pauses_one_provider() {
        let state = Outbound::default();
        let term = state.subscribe();
        let slots: Vec<_> = (0..8).map(|_| state.enter("one").unwrap()).collect();
        assert!(state.enter("two").is_err());
        drop(slots);
        state.record("one", &Failure::Throttled(30000));
        assert!(matches!(state.enter("one"), Err(Failure::Throttled(_))));
        assert!(state.enter("two").is_ok());
        state.stop();
        assert!(term.has_changed().unwrap());
    }
}
