use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::Actor;

pub(super) struct SessionLimits {
    total: Arc<Semaphore>,
    per_account: usize,
    accounts: Mutex<HashMap<(String, String), Weak<Semaphore>>>,
}

impl SessionLimits {
    pub(super) fn new(total: usize, per_account: usize) -> Self {
        Self {
            total: Arc::new(Semaphore::new(total)),
            per_account,
            accounts: Mutex::default(),
        }
    }

    pub(super) fn reserve(&self, actor: &Actor) -> Option<[OwnedSemaphorePermit; 2]> {
        let (issuer, subject) = match actor {
            Actor::Account {
                issuer, subject, ..
            }
            | Actor::ApiToken {
                issuer, subject, ..
            } => (issuer, subject),
            Actor::Local => return None,
        };
        let total = self.total.clone().try_acquire_owned().ok()?;
        let mut accounts = self.accounts.lock().ok()?;
        accounts.retain(|_, capacity| capacity.strong_count() != 0);
        let capacity = accounts
            .entry((issuer.clone(), subject.clone()))
            .or_default();
        let account = capacity.upgrade().unwrap_or_else(|| {
            let semaphore = Arc::new(Semaphore::new(self.per_account));
            *capacity = Arc::downgrade(&semaphore);
            semaphore
        });
        Some([total, account.try_acquire_owned().ok()?])
    }
}
