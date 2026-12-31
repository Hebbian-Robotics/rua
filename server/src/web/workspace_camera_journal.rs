use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use server_access::Credentials;
use sqlx_core::{connection::Connection as _, query_scalar::query_scalar};
use sqlx_postgres::PgConnection;
use tokio::runtime::Handle;

use super::{SHARED_VIEWER_JOIN_WINDOW, revoke_shared_viewer};
use crate::database::{Connection, Database, params, postgres};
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
                    // WHY: Keep the original lock for unscoped databases across upgrades.
                    let lock = match database.namespace() {
                        Some(namespace) => query_scalar::<_, bool>(
                            "SELECT pg_try_advisory_lock(hashtextextended('rua/viewer-grants/' || $1, 0))",
                        )
                        .bind(namespace),
                        None => query_scalar::<_, bool>("SELECT pg_try_advisory_lock(1953853696, 2)"),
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

pub struct LocalViewerGrants {
    database: Database,
    lock: Arc<JournalLock>,
}

impl LocalViewerGrants {
    pub fn open(workspace_database: &Path) -> Result<Self> {
        Self::from_database(Database::sqlite(workspace_database)?)
    }

    pub(crate) fn from_database(database: Database) -> Result<Self> {
        let lock = Arc::new(JournalLock::acquire(&database)?);
        if let Database::Sqlite(path) = &database {
            move_previous_grants(&database, path)?;
        }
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

// WHY: Older servers recorded viewer grants in an adjacent SQLite file.
// Only clear it after the new records commit. Repeating the copy after a
// crash merges rooms without losing either journal's pending revocations.
fn move_previous_grants(database: &Database, path: &Path) -> Result<()> {
    let previous_path = path.with_extension("camera-viewers.sqlite3");
    if !previous_path.try_exists()? {
        return Ok(());
    }
    let previous = rusqlite::Connection::open_with_flags(
        previous_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let mut statement = previous.prepare("SELECT identity, rooms FROM viewer_grants")?;
    let mut rows = statement.query([])?;
    database.write(|connection| {
        while let Some(row) = rows.next()? {
            let identity: String = row.get(0)?;
            let rooms = serde_json::from_str(&row.get::<_, String>(1)?)?;
            record_rooms(connection, &identity, &rooms)?;
        }
        Ok(())
    })?;
    previous.execute("DELETE FROM viewer_grants", [])?;
    Ok(())
}

fn record_rooms(connection: &Connection, identity: &str, rooms: &BTreeSet<String>) -> Result<()> {
    for room in rooms {
        connection.execute(
            "INSERT INTO rua_viewer_grants (identity, room) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
            params![identity, room],
        )?;
    }
    Ok(())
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
            database.write(|connection| record_rooms(connection, &identity, &rooms))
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
