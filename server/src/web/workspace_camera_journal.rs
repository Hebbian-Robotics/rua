use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use server_access::Credentials;
use tokio::runtime::Handle;

use super::{SHARED_VIEWER_JOIN_WINDOW, revoke_viewer_rooms};

pub struct SharedCameraJournal {
    database: Mutex<Connection>,
    ready: AtomicBool,
    _lock: File,
}

impl SharedCameraJournal {
    pub fn recover(
        runtime: &Handle,
        workspace_database: &Path,
        credentials: Credentials,
    ) -> Result<Arc<Self>> {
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
        let grants = {
            let mut query = database.prepare("SELECT identity, rooms FROM viewer_grants")?;
            let rows = query.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut grants = Vec::new();
            for row in rows {
                let (identity, rooms) = row?;
                grants.push((identity, serde_json::from_str(&rooms)?));
            }
            grants
        };
        let journal = Arc::new(Self {
            database: Mutex::new(database),
            ready: AtomicBool::new(grants.is_empty()),
            _lock: lock,
        });
        if !grants.is_empty() {
            let journal = Arc::clone(&journal);
            runtime.spawn(async move {
                let join_deadline = tokio::time::Instant::now() + SHARED_VIEWER_JOIN_WINDOW;
                // WHY: A single unavailable room can retry indefinitely. Start every
                // identity immediately and retire each grant independently.
                let mut recoveries = tokio::task::JoinSet::new();
                for (identity, rooms) in grants {
                    let credentials = credentials.clone();
                    let journal = Arc::clone(&journal);
                    recoveries.spawn(async move {
                        revoke_viewer_rooms(&credentials, &rooms, &identity, join_deadline).await;
                        journal.finish(identity).await;
                    });
                }
                let mut completed = true;
                while let Some(result) = recoveries.join_next().await {
                    if let Err(error) = result {
                        tracing::error!(%error, "Camera session recovery failed");
                        completed = false;
                    }
                }
                journal.ready.store(completed, Ordering::Release);
            });
        }
        Ok(journal)
    }

    pub(super) async fn record(
        self: &Arc<Self>,
        identity: String,
        rooms: BTreeSet<String>,
    ) -> Result<()> {
        ensure!(
            self.ready.load(Ordering::Acquire),
            "Camera session recovery is in progress"
        );
        let journal = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            journal
                .database
                .lock()
                .ok()
                .context("Camera journal lock failed")?
                .execute(
                    "INSERT INTO viewer_grants (identity, rooms) VALUES (?1, ?2)",
                    params![identity, serde_json::to_string(&rooms)?],
                )?;
            Ok(())
        })
        .await?
    }

    pub(super) async fn finish(self: &Arc<Self>, identity: String) {
        let journal = Arc::clone(self);
        let result = tokio::task::spawn_blocking(move || -> Result<()> {
            journal
                .database
                .lock()
                .ok()
                .context("Camera journal lock failed")?
                .execute("DELETE FROM viewer_grants WHERE identity = ?1", [identity])?;
            Ok(())
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            tracing::error!("Could not clear a revoked camera session from the recovery journal");
        }
    }
}
