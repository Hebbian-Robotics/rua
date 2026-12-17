use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, Weak};

use serde::Deserialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::Actor;

// WHY: Only the operator of a shared server knows what it can carry, so nothing is limited by default.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ConcurrencyLimits {
    pub(super) camera_viewers: ConcurrencyLimit,
    pub(super) event_streams: ConcurrencyLimit,
    pub(super) robot_connections: ConcurrencyLimit,
    pub(super) downloads: ConcurrencyLimit,
    pub(super) job_submissions: ConcurrencyLimit,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ConcurrencyLimit {
    total: Option<NonZeroU32>,
    per_account: Option<NonZeroU32>,
}

pub(super) struct SessionLimits {
    total: Option<Arc<Semaphore>>,
    per_account: Option<NonZeroU32>,
    accounts: Mutex<HashMap<(String, String), Weak<Semaphore>>>,
}

fn semaphore(permits: NonZeroU32) -> Arc<Semaphore> {
    Arc::new(Semaphore::new(permits.get() as usize))
}

impl SessionLimits {
    pub(super) fn new(limit: ConcurrencyLimit) -> Self {
        Self {
            total: limit.total.map(semaphore),
            per_account: limit.per_account,
            accounts: Mutex::default(),
        }
    }

    pub(super) fn reserve(&self, actor: &Actor) -> Option<Vec<OwnedSemaphorePermit>> {
        let (issuer, subject) = match actor {
            Actor::Account {
                issuer, subject, ..
            }
            | Actor::ApiToken {
                issuer, subject, ..
            }
            | Actor::ConnectedApp {
                issuer, subject, ..
            } => (issuer, subject),
            Actor::Local => return None,
        };
        let mut permits = Vec::new();
        if let Some(total) = &self.total {
            permits.push(Arc::clone(total).try_acquire_owned().ok()?);
        }
        if let Some(per_account) = self.per_account {
            let mut accounts = self.accounts.lock().ok()?;
            accounts.retain(|_, capacity| capacity.strong_count() != 0);
            let capacity = accounts
                .entry((issuer.clone(), subject.clone()))
                .or_default();
            let account = capacity.upgrade().unwrap_or_else(|| {
                let semaphore = semaphore(per_account);
                *capacity = Arc::downgrade(&semaphore);
                semaphore
            });
            permits.push(account.try_acquire_owned().ok()?);
        }
        Some(permits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(subject: &str) -> Actor {
        Actor::Account {
            issuer: "https://identity.example".into(),
            subject: subject.into(),
            operator: false,
            expires_at: u64::MAX,
        }
    }

    #[test]
    fn nothing_is_limited_by_default() {
        let limits = SessionLimits::new(ConcurrencyLimits::default().event_streams);
        let open: Vec<_> = (0..1000).map(|_| limits.reserve(&account("ada"))).collect();
        assert!(open.iter().all(Option::is_some));
    }

    #[test]
    fn configured_limits_apply_until_a_session_closes() -> anyhow::Result<()> {
        let configured: ConcurrencyLimits =
            serde_json::from_str(r#"{"event_streams": {"total": 3, "per_account": 2}}"#)?;
        let limits = SessionLimits::new(configured.event_streams);
        let first = limits.reserve(&account("ada"));
        let second = limits.reserve(&account("ada"));
        assert!(first.is_some() && second.is_some());
        assert!(limits.reserve(&account("ada")).is_none());
        let other = limits.reserve(&account("grace"));
        assert!(other.is_some());
        assert!(limits.reserve(&account("linus")).is_none());
        drop(first);
        assert!(limits.reserve(&account("ada")).is_some());
        Ok(())
    }
}
