use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use async_trait::async_trait;
use rusqlite::{Connection, params};
use server_access::Credentials;
use tokio::runtime::Handle;

use super::{SHARED_VIEWER_JOIN_WINDOW, revoke_shared_viewer};
use crate::workspace_catalog::ViewerGrantJournal;

// WHY: Coalesce recovery reads by room. Keep checking for late joins at the
// same interval as individual revocation until all original tokens expire.
struct Snapshot {
    started: tokio::time::Instant,
    participants: Option<BTreeSet<String>>,
}

#[derive(Default)]
struct RoomRecovery(tokio::sync::Mutex<Option<Snapshot>>);

impl RoomRecovery {
    async fn reconcile(
        &self,
        credentials: &Credentials,
        room: &str,
        identity: &str,
        deadline: tokio::time::Instant,
    ) {
        static LOOKUPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        const INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
        loop {
            let mut cached = self.0.lock().await;
            let now = tokio::time::Instant::now();
            if cached.as_ref().is_none_or(|previous| {
                previous.started < deadline
                    && (now >= deadline || now.duration_since(previous.started) >= INTERVAL)
            }) {
                let _permit = LOOKUPS.acquire().await;
                let started = tokio::time::Instant::now();
                let participants = match credentials.participant_identities(room).await {
                    Ok(present) => Some(present),
                    Err(error) => {
                        tracing::warn!(%error,"Could not list LiveKit participants during recovery");
                        None
                    }
                };
                *cached = Some(Snapshot {
                    started,
                    participants,
                });
            }
            let Some(snapshot) = cached.as_ref() else {
                continue;
            };
            // INVARIANT: Unknown presence still requires revocation. Only trust an absence
            // if the request itself began after the last possible join.
            if snapshot
                .participants
                .as_ref()
                .is_none_or(|present| present.contains(identity))
            {
                drop(cached);
                revoke_shared_viewer(credentials, room, identity, deadline).await;
                return;
            }
            if snapshot.started >= deadline {
                return;
            }
            let next = (snapshot.started + INTERVAL).min(deadline);
            drop(cached);
            tokio::time::sleep_until(next).await;
        }
    }
}

pub struct SharedCameraJournal {
    grants: Arc<dyn ViewerGrantJournal>,
}

impl SharedCameraJournal {
    // INVARIANT: Recovery owns only the grants pending at startup. They are read
    // before any new grant is recorded, so a new viewer is never revoked by it.
    pub async fn recover(
        runtime: &Handle,
        grants: Arc<dyn ViewerGrantJournal>,
        credentials: Credentials,
    ) -> Result<Arc<Self>> {
        let pending = grants.pending().await?;
        let journal = Arc::new(Self { grants });
        if !pending.is_empty() {
            let journal = Arc::clone(&journal);
            runtime.spawn(async move {
                let join_deadline = tokio::time::Instant::now() + SHARED_VIEWER_JOIN_WINDOW;
                let mut recoveries = tokio::task::JoinSet::new();
                let mut snapshots = BTreeMap::<String, Arc<RoomRecovery>>::new();
                let writes = Arc::new(tokio::sync::Semaphore::new(4));
                let started = tokio::time::Instant::now();
                let count = pending.len();
                tracing::info!(pending = count, "Recovering camera viewer grants");
                for (identity, rooms) in pending {
                    let credentials = credentials.clone();
                    let journal = Arc::clone(&journal);
                    let rooms: Vec<_> = rooms
                        .into_iter()
                        .map(|room| {
                            let recovery = Arc::clone(snapshots.entry(room.clone()).or_default());
                            (room, recovery)
                        })
                        .collect();
                    let writes = Arc::clone(&writes);
                    recoveries.spawn(async move {
                        futures_util::future::join_all(rooms.iter().map(|(room, recovery)| {
                            recovery.reconcile(&credentials, room, &identity, join_deadline)
                        }))
                        .await;
                        let _permit = writes.acquire().await;
                        journal.finish(identity).await;
                    });
                }
                while let Some(result) = recoveries.join_next().await {
                    if let Err(error) = result {
                        tracing::error!(%error, "Camera session recovery failed");
                    }
                }
                tracing::info!(
                    grants = count,
                    rooms = snapshots.len(),
                    cleanup_ms = started.elapsed().as_millis(),
                    "Camera viewer recovery pass ended"
                );
            });
        }
        Ok(journal)
    }

    pub(super) async fn record(&self, identity: String, rooms: BTreeSet<String>) -> Result<()> {
        self.grants.record(identity, rooms).await
    }

    pub(super) async fn finish(&self, identity: String) {
        if let Err(error) = self.grants.finish(identity).await {
            tracing::error!(%error, "Could not clear a revoked camera session from the recovery journal");
        }
    }
}

// WHY: A self-hosted server keeps viewer grants in a file beside its workspace
// database. The lock keeps a second server from revoking this one's viewers.
pub struct LocalViewerGrants {
    database: Arc<Mutex<Connection>>,
    _lock: File,
}

impl LocalViewerGrants {
    pub fn open(workspace_database: &Path) -> Result<Self> {
        let path = workspace_database.with_extension("camera-viewers.sqlite3");
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        lock.try_lock()
            .context("Another Rua process owns the camera session journal")?;
        let database = Connection::open(path)?;
        database.execute_batch(
            "CREATE TABLE IF NOT EXISTS viewer_grants (
                identity TEXT PRIMARY KEY NOT NULL,
                rooms TEXT NOT NULL
            );",
        )?;
        Ok(Self {
            database: Arc::new(Mutex::new(database)),
            _lock: lock,
        })
    }

    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let database = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let connection = database.lock().ok().context("Camera journal lock failed")?;
            operation(&connection)
        })
        .await?
    }
}

#[async_trait]
impl ViewerGrantJournal for LocalViewerGrants {
    async fn pending(&self) -> Result<Vec<(String, BTreeSet<String>)>> {
        self.run(|database| {
            let mut query = database.prepare("SELECT identity, rooms FROM viewer_grants")?;
            let rows = query.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut grants = Vec::new();
            for row in rows {
                let (identity, rooms) = row?;
                grants.push((identity, serde_json::from_str(&rooms)?));
            }
            Ok(grants)
        })
        .await
    }

    async fn record(&self, identity: String, rooms: BTreeSet<String>) -> Result<()> {
        let rooms = serde_json::to_string(&rooms)?;
        self.run(move |database| {
            database.execute(
                // INVARIANT: Recording a grant again keeps every room either
                // record named, so recovery revokes all of them.
                "INSERT INTO viewer_grants (identity, rooms) VALUES (?1, ?2)
                 ON CONFLICT (identity) DO UPDATE SET rooms = (
                     SELECT json_group_array(value) FROM (
                         SELECT value FROM json_each(viewer_grants.rooms)
                         UNION SELECT value FROM json_each(excluded.rooms)))",
                params![identity, rooms],
            )?;
            Ok(())
        })
        .await
    }

    async fn finish(&self, identity: String) -> Result<()> {
        self.run(move |database| {
            database.execute("DELETE FROM viewer_grants WHERE identity = ?1", [identity])?;
            Ok(())
        })
        .await
    }
}
