use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use hebbian_rua_core::postgres::AdvisoryLock;
use server_access::Credentials;
use sqlx_core::{connection::Connection as _, query_scalar::query_scalar};
use sqlx_postgres::PgConnection;
use tokio::runtime::Handle;

use super::{SHARED_VIEWER_JOIN_WINDOW, revoke_shared_viewer};
use crate::database::{Database, params, postgres};
use crate::workspace_catalog::ViewerGrantJournal;

static LOOKUPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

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
    credentials: Credentials,
    join_deadline: tokio::time::Instant,
    rooms: Mutex<BTreeSet<String>>,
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
        let join_deadline = tokio::time::Instant::now() + SHARED_VIEWER_JOIN_WINDOW;
        let journal = Arc::new(Self {
            grants,
            credentials: credentials.clone(),
            join_deadline,
            rooms: Mutex::default(),
        });
        if !pending.is_empty() {
            let journal = Arc::clone(&journal);
            runtime.spawn(async move {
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

    // WHY: A room can outlive its catalog. Reconcile only rooms served by this
    // process, once when mounted and once after outstanding tokens expire.
    pub fn recover_rooms(self: &Arc<Self>, runtime: &Handle, settings: &super::WebSettings) {
        let mut rooms = self
            .rooms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for room in settings
            .room
            .iter()
            .chain(settings.shared_cameras.values().map(|camera| &camera.room))
        {
            if rooms.insert(room.clone()) {
                let journal = Arc::clone(self);
                let room = room.clone();
                runtime.spawn(async move { journal.recover_room(&room).await });
            }
        }
    }

    pub(super) async fn recover_room(&self, room: &str) {
        loop {
            let started = tokio::time::Instant::now();
            let untracked = {
                let _permit = LOOKUPS.acquire().await;
                self.untracked_viewers(room).await
            };
            match untracked {
                Ok(viewers) => {
                    futures_util::future::join_all(viewers.iter().map(|identity| {
                        revoke_shared_viewer(&self.credentials, room, identity, self.join_deadline)
                    }))
                    .await;
                    if started >= self.join_deadline {
                        return;
                    }
                    tokio::time::sleep_until(self.join_deadline).await;
                }
                Err(error) => {
                    tracing::warn!(%error, "Could not reconcile camera viewers. Retrying.");
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                }
            }
        }
    }

    async fn untracked_viewers(&self, room: &str) -> Result<BTreeSet<String>> {
        let mut viewers = self.credentials.participant_identities(room).await?;
        viewers.retain(|identity| {
            identity
                .strip_prefix("workspace-viewer-")
                .is_some_and(|suffix| uuid::Uuid::parse_str(suffix).is_ok())
        });
        // INVARIANT: A viewer cannot join until its grant commits. Read the journal
        // after LiveKit so a concurrent admission always has its grant here.
        if !viewers.is_empty() {
            for (identity, rooms) in self.grants.pending().await? {
                if rooms.contains(room) {
                    viewers.remove(&identity);
                }
            }
        }
        Ok(viewers)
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

// INVARIANT: Only one server may recover and issue grants for a journal.
// A second server would revoke the first server's active viewers.
enum JournalLock {
    Sqlite { _file: File },
    Postgres(Mutex<PgConnection>),
}

const ALREADY_RUNNING: &str = "Another RUA process owns the camera session journal";

impl JournalLock {
    fn acquire(database: &Database) -> Result<Self> {
        match database {
            Database::Sqlite(path) => {
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .mode(0o600)
                    .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                    .open(path.with_extension("camera-viewers.lock"))?;
                file.try_lock().context(ALREADY_RUNNING)?;
                Ok(Self::Sqlite { _file: file })
            }
            Database::Postgres(postgres_database) => {
                // WHY: Session locks survive transaction boundaries. Detach
                // before acquisition so the pool can never lend out this lock.
                let (session, acquired) = postgres::wait(async {
                    let mut session = postgres_database.pool.acquire().await?.detach();
                    let lock = match database.workspace_policy() {
                        Some(policy) => query_scalar::<_, bool>(
                            "SELECT pg_try_advisory_lock(hashtextextended('rua/viewer-grants/' || $1, 0))",
                        )
                        .bind(policy.namespace()),
                        None => query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1, $2)")
                            .bind(AdvisoryLock::NAMESPACE)
                            .bind(AdvisoryLock::CameraViewerGrants as i32),
                    };
                    let acquired = lock.fetch_one(&mut session).await?;
                    Ok((session, acquired))
                })?;
                ensure!(acquired, ALREADY_RUNNING);
                Ok(Self::Postgres(Mutex::new(session)))
            }
        }
    }

    fn check_session(&self) -> Result<()> {
        if let Self::Postgres(session) = self {
            // INVARIANT: Fail closed after the session holding the lock ends.
            let mut session = session.lock().ok().context("Camera journal lock failed")?;
            postgres::wait(session.ping())?;
        }
        Ok(())
    }
}

pub(crate) struct LocalViewerGrants {
    database: Database,
    lock: Arc<JournalLock>,
}

impl LocalViewerGrants {
    #[cfg(test)]
    pub(super) fn open(workspace_database: &std::path::Path) -> Result<Self> {
        Self::from_database(Database::sqlite(workspace_database)?)
    }

    pub(crate) fn from_database(database: Database) -> Result<Self> {
        let lock = Arc::new(JournalLock::acquire(&database)?);
        Ok(Self { database, lock })
    }

    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let database = self.database.clone();
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            lock.check_session()?;
            operation(&database)
        })
        .await?
    }
}

#[async_trait]
impl ViewerGrantJournal for LocalViewerGrants {
    async fn pending(&self) -> Result<Vec<(String, BTreeSet<String>)>> {
        self.run(|database| {
            let rooms = database.read(|connection| {
                connection.query_all(
                    "SELECT identity, room FROM rua_viewer_grants",
                    params![],
                    |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
                )
            })?;
            let mut grants = BTreeMap::<String, BTreeSet<String>>::new();
            for (identity, room) in rooms {
                grants.entry(identity).or_default().insert(room);
            }
            Ok(grants.into_iter().collect())
        })
        .await
    }

    async fn record(&self, identity: String, rooms: BTreeSet<String>) -> Result<()> {
        self.run(move |database| {
            database.write(|connection| {
                for room in rooms {
                    connection.execute(
                        "INSERT INTO rua_viewer_grants (identity, room) VALUES ($1, $2)
                         ON CONFLICT DO NOTHING",
                        params![identity, room],
                    )?;
                }
                Ok(())
            })
        })
        .await
    }

    async fn finish(&self, identity: String) -> Result<()> {
        self.run(move |database| {
            database.write(|connection| {
                connection.execute(
                    "DELETE FROM rua_viewer_grants WHERE identity = $1",
                    params![identity],
                )?;
                Ok(())
            })
        })
        .await
    }
}
