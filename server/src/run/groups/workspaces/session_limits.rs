use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::Actor;
use crate::ConcurrencyLimit;

pub(super) struct SessionLimits {
    total: Option<Arc<Semaphore>>,
    per_account: Option<usize>,
    accounts: Mutex<HashMap<(String, String), Weak<Semaphore>>>,
}

impl SessionLimits {
    pub(super) fn new(limit: ConcurrencyLimit) -> Self {
        Self {
            total: limit.total.map(|total| Arc::new(Semaphore::new(total))),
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
                let semaphore = Arc::new(Semaphore::new(per_account));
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
        let limits = SessionLimits::new(ConcurrencyLimit::default());
        let open: Vec<_> = (0..1000).map(|_| limits.reserve(&account("ada"))).collect();
        assert!(open.iter().all(Option::is_some));
    }

    #[test]
    fn configured_limits_apply_until_a_session_closes() {
        let limits = SessionLimits::new(ConcurrencyLimit {
            total: Some(3),
            per_account: Some(2),
        });
        let first = limits.reserve(&account("ada"));
        let second = limits.reserve(&account("ada"));
        assert!(first.is_some() && second.is_some());
        assert!(limits.reserve(&account("ada")).is_none());
        let other = limits.reserve(&account("grace"));
        assert!(other.is_some());
        assert!(limits.reserve(&account("linus")).is_none());
        drop(first);
        assert!(limits.reserve(&account("ada")).is_some());
    }
}
