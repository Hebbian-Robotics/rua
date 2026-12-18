use std::collections::HashMap;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

#[derive(Hash, Eq, PartialEq)]
pub(super) struct ViewerKey {
    pub issuer: String,
    pub subject: String,
    pub robot: Uuid,
    pub page: Uuid,
}

// INVARIANT: A dashboard page has one viewer per robot. Keep the lease through revocation,
// even after the browser has gone away. Independent tabs use different page IDs.
#[derive(Default)]
pub(super) struct Viewers(Mutex<HashMap<ViewerKey, Weak<AtomicBool>>>);

impl Viewers {
    pub(super) fn reserve(&self, key: ViewerKey) -> Option<Arc<AtomicBool>> {
        let mut viewers = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        viewers.retain(|_, lease| lease.strong_count() != 0);
        if let Some(previous) = viewers.get(&key).and_then(Weak::upgrade) {
            previous.store(true, Ordering::Release);
            return None;
        }
        let superseded = Arc::new(AtomicBool::new(false));
        viewers.insert(key, Arc::downgrade(&superseded));
        Some(superseded)
    }
}

#[test]
fn reconnecting_a_fleet_waits_for_cleanup_and_leaves_other_tabs_alone() {
    let viewers = Viewers::default();
    let page = Uuid::new_v4();
    let other_page = Uuid::new_v4();
    let key = |robot, page| ViewerKey {
        issuer: "issuer".into(),
        subject: "account".into(),
        robot,
        page,
    };
    let robots: Vec<_> = (0..20).map(|_| Uuid::new_v4()).collect();
    let reserve_page = |page| {
        robots
            .iter()
            .map(|robot| viewers.reserve(key(*robot, page)).unwrap())
            .collect::<Vec<_>>()
    };
    let first = reserve_page(page);
    let other = reserve_page(other_page);
    for _ in 0..100 {
        for robot in &robots {
            assert!(viewers.reserve(key(*robot, page)).is_none());
        }
    }
    assert!(first.iter().all(|lease| lease.load(Ordering::Acquire)));
    assert!(other.iter().all(|lease| !lease.load(Ordering::Acquire)));
    drop(first);
    assert_eq!(reserve_page(page).len(), 20);
}
