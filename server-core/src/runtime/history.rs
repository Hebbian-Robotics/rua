use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use hebbian_contracts::{
    AgentHistoryEvent, AgentHistoryPage, CompiledJob, ExecutionFailure, ExecutionTrace,
    HistoryJobMatch, HistoryMatches, HistoryQuery, HistoryTaskMatch, JobRecordingReference, JobRun,
    JobRunPhase, JobSubmissionRecord, OperatorRole, RobotId, SessionId, UnixNanos,
};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::watch;

use super::submissions::OperationId;

mod postgres;
pub use postgres::PostgresHistoryPool;
mod sessions;

#[derive(Clone)]
enum HistoryStorage {
    Sqlite(Arc<Mutex<Connection>>),
    Postgres(postgres::PostgresHistory),
}

#[derive(Clone)]
pub struct JobHistory {
    storage: HistoryStorage,
    active_recording: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    current_robot: Arc<dyn Fn() -> Option<RobotId> + Send + Sync>,
    current_session: Arc<dyn Fn() -> Option<SessionId> + Send + Sync>,
    changes: watch::Sender<()>,
}

// WHY: History reads live facts from the server when it records: the active
// recording, the open session and the robot the controller currently is.
pub struct HistorySources {
    pub active_recording: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub current_robot: Arc<dyn Fn() -> Option<RobotId> + Send + Sync>,
    pub current_session: Arc<dyn Fn() -> Option<SessionId> + Send + Sync>,
}

impl HistorySources {
    // WHY: Servers without recordings or robot records still keep history.
    #[must_use]
    pub fn none() -> Self {
        Self {
            active_recording: Arc::new(|| None),
            current_robot: Arc::new(|| None),
            current_session: Arc::new(|| None),
        }
    }
}

pub(super) enum JobEvent {
    Submitted(Box<JobSubmissionRecord>),
    Recording(JobRecordingReference),
    Compiled(Box<CompiledJob>),
    Rejected(String),
    RunState(Box<JobRun>),
}

pub enum AgentEventReceipt {
    Recorded,
    AlreadyRecorded,
    ConflictingId,
}

impl JobHistory {
    pub(super) fn open(path: &Path, sources: HistorySources) -> Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(path)
            .with_context(|| format!("Cannot open job history at {}", path.display()))?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS job_submissions (
                 run_id TEXT PRIMARY KEY NOT NULL,
                 server_instance_id TEXT NOT NULL,
                 submitted_unix_nano TEXT NOT NULL,
                 robot_id TEXT,
                 session_id TEXT
             ) STRICT;
             CREATE INDEX IF NOT EXISTS job_submissions_by_robot ON job_submissions(robot_id)
                 WHERE robot_id IS NOT NULL;
             CREATE INDEX IF NOT EXISTS job_submissions_by_session ON job_submissions(session_id)
                 WHERE session_id IS NOT NULL;
             CREATE TABLE IF NOT EXISTS job_events (
                 sequence INTEGER PRIMARY KEY,
                 run_id TEXT NOT NULL REFERENCES job_submissions(run_id),
                 received_unix_nano TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 payload TEXT NOT NULL CHECK (json_valid(payload))
             ) STRICT;
             CREATE INDEX IF NOT EXISTS job_events_by_run
                 ON job_events(run_id, kind, sequence DESC);
             CREATE TABLE IF NOT EXISTS agent_events (
                 sequence INTEGER PRIMARY KEY,
                 event_id TEXT NOT NULL UNIQUE,
                 task_id TEXT NOT NULL,
                 received_unix_nano TEXT NOT NULL,
                 payload TEXT NOT NULL CHECK (json_valid(payload)),
                 robot_id TEXT,
                 session_id TEXT
             ) STRICT;
             CREATE INDEX IF NOT EXISTS agent_events_by_task ON agent_events(task_id, sequence);
             CREATE INDEX IF NOT EXISTS agent_events_by_robot ON agent_events(robot_id, task_id)
                 WHERE robot_id IS NOT NULL;
             CREATE INDEX IF NOT EXISTS agent_events_by_session ON agent_events(session_id, task_id)
                 WHERE session_id IS NOT NULL;",
        )?;
        sessions::create_tables(&connection)?;
        connection.execute_batch(include_str!("history_search.sql"))?;
        Ok(Self {
            storage: HistoryStorage::Sqlite(Arc::new(Mutex::new(connection))),
            active_recording: sources.active_recording,
            current_robot: sources.current_robot,
            current_session: sources.current_session,
            changes: watch::channel(()).0,
        })
    }

    pub(super) fn open_postgres(
        pool: &PostgresHistoryPool,
        group: Arc<str>,
        sources: HistorySources,
    ) -> Self {
        Self {
            storage: HistoryStorage::Postgres(postgres::PostgresHistory::new(pool, group)),
            active_recording: sources.active_recording,
            current_robot: sources.current_robot,
            current_session: sources.current_session,
            changes: watch::channel(()).0,
        }
    }

    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    async fn access<Value: Send + 'static>(
        &self,
        operation: impl FnOnce(&Connection) -> Result<Value> + Send + 'static,
    ) -> Result<Value> {
        let HistoryStorage::Sqlite(connection) = &self.storage else {
            anyhow::bail!("Expected the SQLite history backend");
        };
        let connection = Arc::clone(connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection
                .lock()
                .map_err(|_| anyhow::anyhow!("Job history lock was poisoned"))?;
            operation(&connection)
        })
        .await
        .context("Job history worker stopped")?
    }

    pub(super) async fn reserve(
        &self,
        id: OperationId,
        server_instance_id: String,
        submission: JobSubmissionRecord,
    ) -> Result<bool> {
        let robot = (self.current_robot)();
        let session = (self.current_session)();
        if let HistoryStorage::Postgres(history) = &self.storage {
            let run_id = id.canonical_string();
            let attempt_id = uuid::Uuid::new_v4();
            let reservation = postgres::with_deadline(history.persist_reservation(
                &run_id,
                &server_instance_id,
                (robot.as_ref(), session.as_ref()),
                submission.clone(),
                attempt_id,
                postgres::ReservationState::Pending,
            ))
            .await;
            let inserted = match reservation {
                Ok(inserted) => inserted,
                Err(error) => {
                    let repaired = postgres::with_deadline(history.persist_reservation(
                        &run_id,
                        &server_instance_id,
                        (robot.as_ref(), session.as_ref()),
                        submission,
                        attempt_id,
                        postgres::ReservationState::Unconfirmed,
                    ))
                    .await;
                    match repaired {
                        Ok(_) => {
                            self.changes.send_replace(());
                        }
                        Err(repair_error) => {
                            tracing::warn!(%repair_error, "Cannot record unconfirmed job admission");
                        }
                    }
                    return Err(error);
                }
            };
            if inserted {
                self.changes.send_replace(());
            }
            return Ok(inserted);
        }
        let changes = self.changes.clone();
        self.access(move |connection| {
            let transaction = connection.unchecked_transaction()?;
            let rows = transaction.execute(
                "INSERT INTO job_submissions
                 (run_id, server_instance_id, submitted_unix_nano, robot_id, session_id)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(run_id) DO NOTHING",
                params![
                    id.canonical_string(),
                    server_instance_id,
                    UnixNanos::now().0.to_string(),
                    robot.as_ref().map(RobotId::as_str),
                    session.as_ref().map(SessionId::as_str)
                ],
            )?;
            if rows == 1 {
                insert_event(
                    &transaction,
                    &id.canonical_string(),
                    JobEvent::Submitted(Box::new(submission)),
                )?;
            }
            transaction.commit()?;
            if rows == 1 {
                changes.send_replace(());
            }
            Ok(rows == 1)
        })
        .await
    }

    pub(super) async fn append(&self, id: String, event: JobEvent) -> Result<()> {
        if let HistoryStorage::Postgres(history) = &self.storage {
            postgres::with_deadline(history.append(&id, event)).await?;
            self.changes.send_replace(());
            return Ok(());
        }
        let changes = self.changes.clone();
        self.access(move |connection| {
            insert_event(connection, &id, event)?;
            changes.send_replace(());
            Ok(())
        })
        .await
    }

    // INVARIANT: An agent event is tagged with the robot the server is at
    // ingest, never with anything the agent claims.
    pub async fn append_agent_event(&self, event: AgentHistoryEvent) -> Result<AgentEventReceipt> {
        let robot = (self.current_robot)();
        let session = (self.current_session)();
        if let HistoryStorage::Postgres(history) = &self.storage {
            let receipt = postgres::with_deadline(history.append_agent_event(
                event,
                robot.as_ref(),
                session.as_ref(),
            ))
            .await?;
            if matches!(receipt, AgentEventReceipt::Recorded) {
                self.changes.send_replace(());
            }
            return Ok(receipt);
        }
        let changes = self.changes.clone();
        self.access(move |connection| {
            let payload = serde_json::to_string(&event)?;
            let inserted = connection.execute(
                "INSERT INTO agent_events (event_id, task_id, received_unix_nano, payload, robot_id, session_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(event_id) DO NOTHING",
                params![
                    event.event_id,
                    event.task_id,
                    UnixNanos::now().0.to_string(),
                    payload,
                    robot.as_ref().map(RobotId::as_str),
                    session.as_ref().map(SessionId::as_str)
                ],
            )?;
            if inserted == 1 {
                changes.send_replace(());
                return Ok(AgentEventReceipt::Recorded);
            }
            let existing: String = connection.query_row(
                "SELECT payload FROM agent_events WHERE event_id = ?1",
                [&event.event_id],
                |row| row.get(0),
            )?;
            if serde_json::from_str::<AgentHistoryEvent>(&existing)? == event {
                Ok(AgentEventReceipt::AlreadyRecorded)
            } else {
                Ok(AgentEventReceipt::ConflictingId)
            }
        })
        .await
    }

    pub async fn task_events(&self, task_id: String, after: i64) -> Result<AgentHistoryPage> {
        const PAGE_SIZE: u16 = 100;
        if let HistoryStorage::Postgres(history) = &self.storage {
            return postgres::with_deadline(history.task_events(&task_id, after)).await;
        }
        self.access(move |connection| {
            let mut query = connection.prepare(
                "SELECT sequence, payload FROM agent_events WHERE task_id = ?1 AND sequence > ?2
                 ORDER BY sequence LIMIT ?3",
            )?;
            let mut events = query
                .query_map(params![task_id, after, PAGE_SIZE + 1], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let next_after = if events.len() > usize::from(PAGE_SIZE) {
                events.truncate(usize::from(PAGE_SIZE));
                events.last().map(|(sequence, _)| sequence.to_string())
            } else {
                None
            };
            let events = events
                .into_iter()
                .map(|(_, payload)| serde_json::from_str(&payload))
                .collect::<serde_json::Result<_>>()?;
            Ok(AgentHistoryPage { events, next_after })
        })
        .await
    }

    // INVARIANT: Retention deletes a run only when its last event is older than
    // the cutoff and it can no longer move: it finished, was refused, or was
    // left unfinished by an earlier server instance. Agent events received
    // before the cutoff are deleted too.
    pub async fn forget_before(&self, cutoff: UnixNanos, current_instance: String) -> Result<u64> {
        if let HistoryStorage::Postgres(history) = &self.storage {
            return postgres::with_deadline(history.forget_before(cutoff, &current_instance)).await;
        }
        self.access(move |connection| {
            let transaction = connection.unchecked_transaction()?;
            let cutoff = cutoff.0.to_string();
            transaction.execute_batch("CREATE TEMP TABLE IF NOT EXISTS forgotten_runs (run_id TEXT PRIMARY KEY)")?;
            transaction.execute("DELETE FROM forgotten_runs", [])?;
            transaction.execute(
                "INSERT INTO forgotten_runs
                 SELECT run_id FROM job_submissions jobs
                 WHERE (SELECT max(CAST(received_unix_nano AS INTEGER)) FROM job_events
                        WHERE run_id = jobs.run_id) < CAST(?1 AS INTEGER)
                   AND (jobs.server_instance_id <> ?2
                        OR EXISTS (SELECT 1 FROM job_events WHERE run_id = jobs.run_id AND kind = 'rejected')
                        OR (SELECT payload ->> '$.phase.state' FROM job_events
                            WHERE run_id = jobs.run_id AND kind = 'run_state'
                            ORDER BY sequence DESC LIMIT 1) IN ('completed', 'canceled', 'stopped'))",
                params![cutoff, current_instance],
            )?;
            transaction.execute(
                "DELETE FROM job_event_text WHERE rowid IN (
                     SELECT sequence FROM job_events WHERE run_id IN (SELECT run_id FROM forgotten_runs))",
                [],
            )?;
            transaction.execute(
                "DELETE FROM job_events WHERE run_id IN (SELECT run_id FROM forgotten_runs)",
                [],
            )?;
            let runs = transaction.execute(
                "DELETE FROM job_submissions WHERE run_id IN (SELECT run_id FROM forgotten_runs)",
                [],
            )?;
            transaction.execute(
                "DELETE FROM agent_event_text WHERE rowid IN (
                     SELECT sequence FROM agent_events
                     WHERE CAST(received_unix_nano AS INTEGER) < CAST(?1 AS INTEGER))",
                params![cutoff],
            )?;
            let events = transaction.execute(
                "DELETE FROM agent_events WHERE CAST(received_unix_nano AS INTEGER) < CAST(?1 AS INTEGER)",
                params![cutoff],
            )?;
            transaction.commit()?;
            Ok(u64::try_from(runs + events)?)
        })
        .await
    }

    pub async fn search(
        &self,
        query: HistoryQuery,
        current_instance: String,
    ) -> Result<HistoryMatches> {
        if let HistoryStorage::Postgres(history) = &self.storage {
            return postgres::with_deadline(history.search(query, &current_instance)).await;
        }
        self.access(move |connection| {
            let text = query.text.as_deref().and_then(search_terms);
            let role = query.operator.map(|holder| match holder {
                OperatorRole::Agent => "agent",
                OperatorRole::Manual => "manual",
            });
            let session_ids = query
                .session_ids
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            let filters = params![
                text,
                query.task_id,
                query.model,
                query.failures_only,
                role,
                SEARCH_FETCH_LIMIT,
                current_instance,
                query.robot_id.as_ref().map(RobotId::as_str),
                session_ids,
                sessions::signed(query.from_unix_nano)?,
                sessions::signed(query.until_unix_nano)?
            ];
            let tasks = search_tasks(connection, filters)?;
            let jobs = search_jobs(connection, filters)?;
            Ok(search_matches(tasks, jobs, &current_instance))
        })
        .await
    }

    pub(super) async fn append_run(&self, run: JobRun) -> Result<()> {
        let changes = self.changes.clone();
        let recording = (self.active_recording)().map(|name| JobRecordingReference {
            name,
            captured_unix_nano: UnixNanos::now(),
        });
        if let HistoryStorage::Postgres(history) = &self.storage {
            postgres::with_deadline(history.append_run(run, recording)).await?;
            self.changes.send_replace(());
            return Ok(());
        }
        self.access(move |connection| {
            let transaction = connection.unchecked_transaction()?;
            let id = run.id.clone();
            if let Some(recording) = recording {
                insert_event(&transaction, &id, JobEvent::Recording(recording))?;
            }
            insert_event(&transaction, &id, JobEvent::RunState(Box::new(run)))?;
            transaction.commit()?;
            changes.send_replace(());
            Ok(())
        })
        .await
    }

    pub(super) async fn execution_trace(
        &self,
        id: String,
        current_instance: String,
    ) -> Result<Option<ExecutionTrace>> {
        if let HistoryStorage::Postgres(history) = &self.storage {
            return postgres::with_deadline(history.execution_trace(id, &current_instance)).await;
        }
        self.access(move |connection| {
            let metadata: Option<(String, String)> = connection
                .query_row(
                    "SELECT server_instance_id, submitted_unix_nano
                 FROM job_submissions WHERE run_id = ?1",
                    [&id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((server_instance_id, submitted_unix_nano)) = metadata else {
                return Ok(None);
            };
            let mut recording_query = connection.prepare(
                "SELECT payload FROM job_events WHERE run_id = ?1 AND kind = 'recording'
                 ORDER BY sequence",
            )?;
            let recordings = recording_query
                .query_map([&id], |row| row.get::<_, String>(0))?
                .map(|payload| Ok(serde_json::from_str(&payload?)?))
                .collect::<Result<Vec<JobRecordingReference>>>()?;
            let run = inspect_sqlite_run(connection, &id, &current_instance)?;
            let rejection = resolve_interrupted_submission(
                latest_event(connection, &id, "rejected")?,
                run.is_some(),
                &server_instance_id,
                &current_instance,
            );
            Ok(Some(ExecutionTrace {
                submitted_unix_nano: UnixNanos(submitted_unix_nano.parse()?),
                submission: latest_event(connection, &id, "submitted")?
                    .context("Missing saved job submission")?,
                compilation: latest_event(connection, &id, "compiled")?,
                rejection,
                recordings,
                run,
                run_id: id,
                server_instance_id,
            }))
        })
        .await
    }

    pub(super) async fn inspect_run(
        &self,
        id: String,
        current_instance: String,
    ) -> Result<Option<JobRun>> {
        if let HistoryStorage::Postgres(history) = &self.storage {
            return postgres::with_deadline(history.inspect_run(&id, &current_instance)).await;
        }
        self.access(move |connection| inspect_sqlite_run(connection, &id, &current_instance))
            .await
    }
}

fn inspect_sqlite_run(
    connection: &Connection,
    id: &str,
    current_instance: &str,
) -> Result<Option<JobRun>> {
    let saved: Option<(String, String, String)> = connection
        .query_row(
            "SELECT events.payload, submissions.server_instance_id, events.received_unix_nano
             FROM job_events events JOIN job_submissions submissions USING (run_id)
             WHERE events.run_id = ?1 AND events.kind = 'run_state'
             ORDER BY events.sequence DESC LIMIT 1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    saved
        .map(|(payload, recorded_instance, checkpoint_at)| {
            let run = serde_json::from_str(&payload).context("Invalid saved job run")?;
            Ok(resolve_interrupted_run(
                run,
                &recorded_instance,
                current_instance,
                UnixNanos(checkpoint_at.parse()?),
            ))
        })
        .transpose()
}

fn insert_event(connection: &Connection, id: &str, event: JobEvent) -> Result<()> {
    let (kind, payload) = event_payload(event)?;
    connection.execute(
        "INSERT INTO job_events (run_id, received_unix_nano, kind, payload)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            id,
            UnixNanos::now().0.to_string(),
            kind,
            payload.to_string()
        ],
    )?;
    Ok(())
}

fn event_payload(event: JobEvent) -> Result<(&'static str, serde_json::Value)> {
    Ok(match event {
        JobEvent::Submitted(submission) => ("submitted", serde_json::to_value(submission)?),
        JobEvent::Recording(recording) => ("recording", serde_json::to_value(recording)?),
        JobEvent::Compiled(compiled) => ("compiled", serde_json::to_value(compiled)?),
        JobEvent::Rejected(detail) => ("rejected", serde_json::to_value(detail)?),
        JobEvent::RunState(run) => ("run_state", serde_json::to_value(run)?),
    })
}

fn latest_event<Value: serde::de::DeserializeOwned>(
    connection: &Connection,
    id: &str,
    kind: &str,
) -> Result<Option<Value>> {
    let payload: Option<String> = connection.query_row(
        "SELECT payload FROM job_events WHERE run_id = ?1 AND kind = ?2 ORDER BY sequence DESC LIMIT 1",
        [id, kind],
        |row| row.get(0),
    ).optional()?;
    payload
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .with_context(|| format!("Invalid saved {kind} event"))
}

fn resolve_interrupted_run(
    mut run: JobRun,
    recorded_instance: &str,
    current_instance: &str,
    checkpoint_at: UnixNanos,
) -> JobRun {
    if recorded_instance != current_instance && run.phase.is_active() {
        for control_group in run
            .steps
            .iter_mut()
            .flatten()
            .filter(|control_group| control_group.record.is_pending())
        {
            control_group.record.phase = hebbian_contracts::CommandPhase::OutcomeUnknown {
                finished_unix_nano: checkpoint_at,
                detail: Some("Server restarted before recording the command outcome".into()),
            };
        }
    }
    run.phase = resolve_interrupted_phase(run.phase, recorded_instance, current_instance);
    run
}

fn resolve_interrupted_submission(
    rejection: Option<String>,
    has_checkpoint: bool,
    recorded_instance: &str,
    current_instance: &str,
) -> Option<String> {
    // INVARIANT: The runtime persists its first checkpoint before dispatching any job step.
    rejection.or_else(|| {
        (!has_checkpoint && recorded_instance != current_instance)
            .then(|| "The server restarted before the first job step was dispatched".into())
    })
}

fn resolve_interrupted_phase(
    phase: JobRunPhase,
    recorded_instance: &str,
    current_instance: &str,
) -> JobRunPhase {
    if recorded_instance == current_instance {
        return phase;
    }
    match phase {
        JobRunPhase::Preparing { step } | JobRunPhase::Canceling { step, dispatch_started: false } => {
            JobRunPhase::Stopped {
                failure: ExecutionFailure::DispatchNotStarted {
                    step,
                    detail: "The server restarted before dispatching the step".into(),
                },
            }
        }
        JobRunPhase::DispatchIntent { step } | JobRunPhase::Running { step } | JobRunPhase::Stopping { step } | JobRunPhase::Canceling { step, dispatch_started: true } => {
            JobRunPhase::Stopped {
                failure: ExecutionFailure::AdmissionUnknown {
                    step,
                    detail: "The server restarted before recording the final outcome; the step may have acted".into(),
                },
            }
        }
        terminal @ (JobRunPhase::Completed | JobRunPhase::Canceled { .. } | JobRunPhase::Stopped { .. }) => terminal,
    }
}

fn search_terms(text: &str) -> Option<String> {
    use std::fmt::Write;

    let mut terms = String::new();
    for term in text.split_whitespace() {
        if !terms.is_empty() {
            terms.push_str(" AND ");
        }
        let _ = write!(terms, "\"{}\"", term.replace('"', "\"\""));
    }
    (!terms.is_empty()).then_some(terms)
}

const SEARCH_LIMIT: u16 = 100;
const SEARCH_FETCH_LIMIT: i64 = SEARCH_LIMIT as i64 + 1;

struct SearchRows<T> {
    rows: Vec<T>,
    truncated: bool,
}

struct TaskSearchRow {
    task_id: String,
    description: Option<String>,
    model: Option<String>,
    last_event_unix_nano: UnixNanos,
}

struct JobSearchRow {
    run_id: String,
    task_id: Option<String>,
    operator: Option<hebbian_contracts::JobOperator>,
    demonstration_label: Option<String>,
    phase: Option<JobRunPhase>,
    rejection: Option<String>,
    submitted_unix_nano: UnixNanos,
    robot_id: Option<RobotId>,
    session_id: Option<SessionId>,
    recorded_instance: String,
}

fn search_matches(
    tasks: SearchRows<TaskSearchRow>,
    jobs: SearchRows<JobSearchRow>,
    current_instance: &str,
) -> HistoryMatches {
    let truncated = tasks.truncated || jobs.truncated;
    let tasks = tasks
        .rows
        .into_iter()
        .map(|row| HistoryTaskMatch {
            task_id: row.task_id,
            description: row.description,
            model: row.model,
            last_event_unix_nano: row.last_event_unix_nano,
        })
        .collect();
    let jobs = jobs
        .rows
        .into_iter()
        .map(|row| HistoryJobMatch {
            run_id: row.run_id,
            task_id: row.task_id,
            operator: row.operator,
            demonstration_label: row.demonstration_label,
            rejection: resolve_interrupted_submission(
                row.rejection,
                row.phase.is_some(),
                &row.recorded_instance,
                current_instance,
            ),
            phase: row.phase.map(|phase| {
                resolve_interrupted_phase(phase, &row.recorded_instance, current_instance)
            }),
            submitted_unix_nano: row.submitted_unix_nano,
            robot_id: row.robot_id,
            session_id: row.session_id,
        })
        .collect();
    HistoryMatches {
        tasks,
        jobs,
        truncated,
    }
}

fn search_tasks(
    connection: &Connection,
    filters: &[&dyn rusqlite::ToSql],
) -> Result<SearchRows<TaskSearchRow>> {
    let mut statement = connection.prepare(include_str!("history_tasks.sql"))?;
    let mut rows = statement.query(filters)?;
    let mut matches = Vec::new();
    while let Some(row) = rows.next()? {
        if matches.len() == usize::from(SEARCH_LIMIT) {
            return Ok(SearchRows {
                rows: matches,
                truncated: true,
            });
        }
        let time: String = row.get(3)?;
        matches.push(TaskSearchRow {
            task_id: row.get(0)?,
            description: row.get(1)?,
            model: row.get(2)?,
            last_event_unix_nano: UnixNanos(time.parse()?),
        });
    }
    Ok(SearchRows {
        rows: matches,
        truncated: false,
    })
}

fn search_jobs(
    connection: &Connection,
    filters: &[&dyn rusqlite::ToSql],
) -> Result<SearchRows<JobSearchRow>> {
    let mut statement = connection.prepare(include_str!("history_jobs.sql"))?;
    let mut rows = statement.query(filters)?;
    let mut matches = Vec::new();
    while let Some(row) = rows.next()? {
        if matches.len() == usize::from(SEARCH_LIMIT) {
            return Ok(SearchRows {
                rows: matches,
                truncated: true,
            });
        }
        let operator: Option<String> = row.get(2)?;
        let phase: Option<String> = row.get(4)?;
        let time: String = row.get(6)?;
        let recorded_instance: String = row.get(7)?;
        let robot_id: Option<String> = row.get(8)?;
        let session_id: Option<String> = row.get(9)?;
        let phase = phase.as_deref().map(serde_json::from_str).transpose()?;
        matches.push(JobSearchRow {
            run_id: row.get(0)?,
            task_id: row.get(1)?,
            operator: operator.as_deref().map(serde_json::from_str).transpose()?,
            demonstration_label: row.get(3)?,
            phase,
            rejection: row.get(5)?,
            recorded_instance,
            submitted_unix_nano: UnixNanos(time.parse()?),
            robot_id: robot_id
                .map(RobotId::try_from)
                .transpose()
                .map_err(anyhow::Error::msg)?,
            session_id: session_id
                .map(SessionId::try_from)
                .transpose()
                .map_err(anyhow::Error::msg)?,
        });
    }
    Ok(SearchRows {
        rows: matches,
        truncated: false,
    })
}

#[cfg(test)]
pub(super) fn test_submission(program: hebbian_contracts::JobProgram) -> JobSubmissionRecord {
    JobSubmissionRecord {
        request_fingerprint: "test-job".into(),
        purpose: "Inspect a submitted job".into(),
        request: hebbian_contracts::RecordedJobRequest {
            program,
            expected_revisions: std::collections::BTreeMap::new(),
            await_first_admission: false,
            capture_cameras: vec![],
            required_cameras: vec![],
        },
        operator: None,
        demonstration_label: None,
        trace_context: None,
    }
}

#[cfg(test)]
mod tests {
    use super::{JobEvent, JobHistory, OperationId};
    use hebbian_contracts::{
        ExecutionFailure, HistoryQuery, JobRun, JobRunPhase, JobSubmissionRecord,
    };

    fn sample_submission() -> JobSubmissionRecord {
        super::test_submission(hebbian_contracts::JobProgram::Compiled {
            compilation_id: "compiled".into(),
            continuation: None,
        })
    }

    async fn reserve_job(history: &JobHistory, instance: &str) -> anyhow::Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        let operation_id = OperationId::parse(&id).expect("generated UUID");
        assert!(
            history
                .reserve(operation_id, instance.to_owned(), sample_submission(),)
                .await?
        );
        Ok(id)
    }

    async fn record_unknown_phase(history: &JobHistory, id: String) -> anyhow::Result<()> {
        history.access(move |connection| {
            connection.execute(
                "INSERT INTO job_events (run_id, received_unix_nano, kind, payload) VALUES (?1, '1', 'run_state', ?2)",
                rusqlite::params![id, r#"{"phase":{"state":"future_phase"}}"#],
            )?;
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn search_limits_tasks_and_jobs_independently() -> anyhow::Result<()> {
        use hebbian_contracts::{AgentHistoryEvent, AgentHistoryPayload, UnixNanos};

        for overflow_tasks in [true, false] {
            let directory = tempfile::tempdir()?;
            let history = JobHistory::open(
                &directory.path().join("history.sqlite3"),
                crate::runtime::HistorySources::none(),
            )?;
            let mut task_ids = Vec::new();
            let mut job_ids = Vec::new();
            for index in 0..100 {
                let task_id = format!("task-{index}");
                history
                    .append_agent_event(AgentHistoryEvent {
                        event_id: format!("event-{index}"),
                        task_id: task_id.clone(),
                        occurred_unix_nano: UnixNanos(index + 1),
                        event: AgentHistoryPayload::TaskStarted {
                            description: format!("task {index}"),
                        },
                    })
                    .await?;
                task_ids.push(task_id);
                job_ids.push(reserve_job(&history, "instance").await?);
            }
            let exact = history
                .search(HistoryQuery::default(), "instance".into())
                .await?;
            assert!(!exact.truncated);
            assert_eq!(
                exact
                    .tasks
                    .iter()
                    .map(|task| &task.task_id)
                    .collect::<Vec<_>>(),
                task_ids.iter().rev().collect::<Vec<_>>()
            );
            assert_eq!(
                exact.jobs.iter().map(|job| &job.run_id).collect::<Vec<_>>(),
                job_ids.iter().rev().collect::<Vec<_>>()
            );
            if overflow_tasks {
                history
                    .append_agent_event(AgentHistoryEvent {
                        event_id: "overflow".into(),
                        task_id: "overflow".into(),
                        occurred_unix_nano: UnixNanos(101),
                        event: AgentHistoryPayload::TaskStarted {
                            description: "overflow".into(),
                        },
                    })
                    .await?;
                task_ids.push("overflow".into());
                task_ids.remove(0);
            } else {
                job_ids.push(reserve_job(&history, "instance").await?);
                let excluded = job_ids.remove(0);
                record_unknown_phase(&history, excluded).await?;
            }
            let overflow = history
                .search(HistoryQuery::default(), "instance".into())
                .await?;
            assert!(overflow.truncated);
            assert_eq!(
                overflow
                    .tasks
                    .iter()
                    .map(|task| &task.task_id)
                    .collect::<Vec<_>>(),
                task_ids.iter().rev().collect::<Vec<_>>()
            );
            assert_eq!(
                overflow
                    .jobs
                    .iter()
                    .map(|job| &job.run_id)
                    .collect::<Vec<_>>(),
                job_ids.iter().rev().collect::<Vec<_>>()
            );
            if !overflow_tasks {
                let included = job_ids.last().expect("newest job").clone();
                record_unknown_phase(&history, included).await?;
                let error = history
                    .search(HistoryQuery::default(), "instance".into())
                    .await
                    .unwrap_err();
                assert!(
                    error.to_string().contains("unknown variant `future_phase`"),
                    "{error:#}"
                );
            }
        }
        Ok(())
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(32))]
        #[test]
        fn retries_across_restarts_only_reserve_each_job_once(
            attempts in proptest::collection::vec((0_u8..4, proptest::bool::ANY), 1..24),
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let directory = tempfile::tempdir().unwrap();
                let path = directory.path().join("history.sqlite3");
                let mut history = JobHistory::open(&path, crate::runtime::HistorySources::none()).unwrap();
                let mut server_instance = 0;
                let mut accepted_ids = std::collections::BTreeSet::new();
                let request_ids: [_; 4] = std::array::from_fn(|_| uuid::Uuid::new_v4());
                for (job_number, restart) in attempts {
                    if restart {
                        history = JobHistory::open(&path, crate::runtime::HistorySources::none()).unwrap();
                        server_instance += 1;
                    }
                    let request_id = request_ids[usize::from(job_number)];
                    let operation_id = OperationId::parse(&request_id.to_string()).unwrap();
                    let accepted = history
                        .reserve(operation_id, server_instance.to_string(), sample_submission())
                        .await
                        .unwrap();
                    proptest::prop_assert_eq!(accepted, accepted_ids.insert(request_id));
                }
                Ok(())
            })?;
        }
    }

    #[tokio::test]
    #[ignore = "set RUA_HISTORY_TEST_DATABASE_URL to a disposable PostgreSQL database"]
    async fn concurrent_groups_can_reuse_task_and_event_ids() -> anyhow::Result<()> {
        use hebbian_contracts::{AgentHistoryEvent, AgentHistoryPayload, UnixNanos};

        let pool =
            super::PostgresHistoryPool::connect(&std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?)
                .await?;
        let mut writers = tokio::task::JoinSet::new();
        for _ in 0..48 {
            let group = uuid::Uuid::new_v4().to_string();
            let history = JobHistory::open_postgres(
                &pool,
                group.clone().into(),
                crate::runtime::HistorySources::none(),
            );
            writers.spawn(async move {
                let event = AgentHistoryEvent {
                    event_id: "event".into(),
                    task_id: "task".into(),
                    occurred_unix_nano: UnixNanos::now(),
                    event: AgentHistoryPayload::TaskStarted { description: group },
                };
                history.append_agent_event(event.clone()).await?;
                Ok::<_, anyhow::Error>((history, event))
            });
        }
        let histories = writers.join_all().await;
        for result in histories {
            let (history, expected) = result?;
            assert_eq!(
                history.task_events("task".into(), 0).await?.events,
                vec![expected.into()]
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "set RUA_HISTORY_TEST_DATABASE_URL to a disposable PostgreSQL database"]
    async fn postgres_history_survives_reconnect_and_isolates_groups() -> anyhow::Result<()> {
        use hebbian_contracts::{AgentHistoryEvent, AgentHistoryPayload, UnixNanos};
        use std::sync::Arc;

        let url = std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?;
        let group: Arc<str> = Arc::from(uuid::Uuid::new_v4().to_string());
        let separate_group = Arc::from(uuid::Uuid::new_v4().to_string());
        let original = uuid::Uuid::new_v4().to_string();
        let replacement = uuid::Uuid::new_v4().to_string();
        let pool = super::PostgresHistoryPool::connect(&url).await?;
        let history =
            JobHistory::open_postgres(&pool, group.clone(), crate::runtime::HistorySources::none());
        let isolated_history = JobHistory::open_postgres(
            &pool,
            separate_group,
            crate::runtime::HistorySources::none(),
        );
        let id = reserve_job(&history, &original).await?;
        let task = AgentHistoryEvent {
            event_id: "event".into(),
            task_id: "task".into(),
            occurred_unix_nano: UnixNanos::now(),
            event: AgentHistoryPayload::TaskStarted {
                description: "red cube".into(),
            },
        };
        assert!(matches!(
            history.append_agent_event(task.clone()).await?,
            super::AgentEventReceipt::Recorded
        ));
        assert!(matches!(
            history.append_agent_event(task.clone()).await?,
            super::AgentEventReceipt::AlreadyRecorded
        ));
        assert_eq!(
            isolated_history.task_events("task".into(), 0).await?.events,
            []
        );
        drop(history);

        let history = JobHistory::open_postgres(
            &super::PostgresHistoryPool::connect(&url).await?,
            group,
            crate::runtime::HistorySources::none(),
        );
        assert_eq!(
            history.task_events("task".into(), 0).await?.events,
            vec![task.into()]
        );
        let matches = history
            .search(
                HistoryQuery {
                    text: Some("red".into()),
                    ..HistoryQuery::default()
                },
                replacement.clone(),
            )
            .await?;
        assert_eq!(matches.tasks.len(), 1);
        let trace = history
            .execution_trace(id.clone(), replacement.clone())
            .await?
            .expect("saved trace");
        assert!(trace.rejection.is_some());
        assert!(
            isolated_history
                .execution_trace(id, replacement)
                .await?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "set RUA_HISTORY_TEST_DATABASE_URL to a disposable PostgreSQL database"]
    async fn postgres_recognizes_retried_numeric_agent_events() -> anyhow::Result<()> {
        use hebbian_contracts::{AgentHistoryEvent, AgentHistoryPayload, UnixNanos};

        let url = std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?;
        let group = std::sync::Arc::from(uuid::Uuid::new_v4().to_string());
        let history = JobHistory::open_postgres(
            &super::PostgresHistoryPool::connect(&url).await?,
            group,
            crate::runtime::HistorySources::none(),
        );
        let turn = AgentHistoryEvent {
            event_id: "event".into(),
            task_id: "task".into(),
            occurred_unix_nano: UnixNanos::now(),
            event: AgentHistoryPayload::ModelTurn {
                turn_id: "turn".into(),
                provider: "fixture".into(),
                model: "fixture".into(),
                provider_response_id: None,
                settings: serde_json::json!({"temperature": 0.0}),
                input: serde_json::json!([1.0]),
                output: serde_json::json!([2.0]),
                reasoning_summary: None,
                tool_calls: Vec::new(),
            },
        };
        assert!(matches!(
            history.append_agent_event(turn.clone()).await?,
            super::AgentEventReceipt::Recorded
        ));
        assert!(matches!(
            history.append_agent_event(turn.clone()).await?,
            super::AgentEventReceipt::AlreadyRecorded
        ));
        let mut equivalent = turn;
        if let AgentHistoryPayload::ModelTurn { settings, .. } = &mut equivalent.event {
            *settings = serde_json::json!({"temperature": 0});
        }
        assert!(matches!(
            history.append_agent_event(equivalent).await?,
            super::AgentEventReceipt::AlreadyRecorded
        ));
        assert_eq!(history.task_events("task".into(), 0).await?.events.len(), 1);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "set RUA_HISTORY_TEST_DATABASE_URL to a disposable PostgreSQL database"]
    async fn an_unconfirmed_reservation_is_recorded_as_not_dispatched() -> anyhow::Result<()> {
        use super::{HistoryStorage, postgres::ReservationState};

        let url = std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?;
        let instance = uuid::Uuid::new_v4().to_string();
        let group = std::sync::Arc::from(uuid::Uuid::new_v4().to_string());
        let history = JobHistory::open_postgres(
            &super::PostgresHistoryPool::connect(&url).await?,
            group,
            crate::runtime::HistorySources::none(),
        );
        let committed_id = uuid::Uuid::new_v4().to_string();
        let attempt_id = uuid::Uuid::new_v4();
        let rolled_back_id = uuid::Uuid::new_v4().to_string();
        let HistoryStorage::Postgres(backend) = &history.storage else {
            anyhow::bail!("Expected the Postgres history backend");
        };

        backend
            .persist_reservation(
                &committed_id,
                &instance,
                (None, None),
                sample_submission(),
                attempt_id,
                ReservationState::Pending,
            )
            .await?;
        backend
            .persist_reservation(
                &committed_id,
                &instance,
                (None, None),
                sample_submission(),
                uuid::Uuid::new_v4(),
                ReservationState::Unconfirmed,
            )
            .await?;
        let trace = history
            .execution_trace(committed_id.clone(), instance.clone())
            .await?
            .expect("admitted trace");
        assert!(trace.rejection.is_none());

        for id in [committed_id, rolled_back_id] {
            backend
                .persist_reservation(
                    &id,
                    &instance,
                    (None, None),
                    sample_submission(),
                    attempt_id,
                    ReservationState::Unconfirmed,
                )
                .await?;
            let trace = history
                .execution_trace(id.clone(), instance.clone())
                .await?
                .expect("recorded outcome");
            assert!(
                trace
                    .rejection
                    .as_deref()
                    .is_some_and(|reason| reason.contains("No job step was dispatched"))
            );
            assert!(trace.run.is_none());
            assert!(
                !history
                    .reserve(
                        OperationId::parse(&id).expect("generated UUID"),
                        instance.clone(),
                        sample_submission()
                    )
                    .await?
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "set RUA_HISTORY_TEST_DATABASE_URL to a disposable PostgreSQL database"]
    async fn a_blocked_postgres_checkpoint_returns_an_error_without_advancing() -> anyhow::Result<()>
    {
        let url = std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?;
        let instance = uuid::Uuid::new_v4().to_string();
        let group: std::sync::Arc<str> = std::sync::Arc::from(uuid::Uuid::new_v4().to_string());
        let history = JobHistory::open_postgres(
            &super::PostgresHistoryPool::connect(&url).await?,
            group.clone(),
            crate::runtime::HistorySources::none(),
        );
        let id = reserve_job(&history, &instance).await?;
        let lock_pool = sqlx_postgres::PgPool::connect(&url).await?;
        let mut locked = lock_pool.begin().await?;
        sqlx_core::query::query(
            "SELECT run_id FROM rua_history.job_submissions
             WHERE api_group = $1 AND run_id = $2 FOR UPDATE",
        )
        .bind(group.as_ref())
        .bind(&id)
        .execute(&mut *locked)
        .await?;
        let error = history
            .append_run(JobRun {
                id: id.clone(),
                compilation_id: Some("compiled".into()),
                control_groups: vec!["arm".into()],
                phase: JobRunPhase::Running { step: 1 },
                continuation: None,
                requested_steps: Vec::new(),
                steps: Vec::new(),
            })
            .await
            .expect_err("a blocked database must fail the history write");
        assert!(
            error
                .to_string()
                .contains("Postgres history operation timed out")
        );
        locked.rollback().await?;
        assert!(history.inspect_run(id, instance).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn retention_forgets_finished_runs_but_never_one_that_may_still_move()
    -> anyhow::Result<()> {
        use hebbian_contracts::UnixNanos;
        let directory = tempfile::tempdir()?;
        let history = JobHistory::open(
            &directory.path().join("history.sqlite3"),
            crate::runtime::HistorySources::none(),
        )?;
        let run = |id: &str, phase: JobRunPhase| JobRun {
            id: id.to_owned(),
            compilation_id: Some("compiled".into()),
            control_groups: vec!["arm".into()],
            phase,
            continuation: None,
            requested_steps: Vec::new(),
            steps: Vec::new(),
        };
        let finished = reserve_job(&history, "instance").await?;
        history
            .append_run(run(&finished, JobRunPhase::Completed))
            .await?;
        let moving = reserve_job(&history, "instance").await?;
        history
            .append_run(run(&moving, JobRunPhase::Running { step: 0 }))
            .await?;
        let abandoned = reserve_job(&history, "earlier-instance").await?;
        history
            .append_run(run(&abandoned, JobRunPhase::Running { step: 0 }))
            .await?;
        let before_all = UnixNanos(1);
        assert_eq!(
            history.forget_before(before_all, "instance".into()).await?,
            0
        );
        history
            .forget_before(UnixNanos::now(), "instance".into())
            .await?;
        let remaining = history
            .search(HistoryQuery::default(), "instance".into())
            .await?;
        assert_eq!(
            remaining
                .jobs
                .iter()
                .map(|job| job.run_id.as_str())
                .collect::<Vec<_>>(),
            vec![moving.as_str()]
        );
        assert!(
            history
                .inspect_run(finished, "instance".into())
                .await?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn runs_and_agent_events_keep_the_robot_they_ran_as() -> anyhow::Result<()> {
        use hebbian_contracts::{AgentHistoryEvent, AgentHistoryPayload, RobotId, UnixNanos};
        use std::sync::{Arc, Mutex};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history.sqlite3");
        let first = RobotId::try_from("7f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f".to_owned())
            .map_err(anyhow::Error::msg)?;
        let second = RobotId::try_from("0b1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f".to_owned())
            .map_err(anyhow::Error::msg)?;
        let current = Arc::new(Mutex::new(Some(first.clone())));
        let robot = Arc::clone(&current);
        let history = JobHistory::open(
            &path,
            crate::runtime::HistorySources {
                active_recording: Arc::new(|| None),
                current_robot: Arc::new(move || robot.lock().unwrap().clone()),
                current_session: Arc::new(|| None),
            },
        )?;
        let on_first = reserve_job(&history, "instance").await?;
        history
            .append_agent_event(AgentHistoryEvent {
                event_id: "started".into(),
                task_id: "task-on-first".into(),
                occurred_unix_nano: UnixNanos::now(),
                event: AgentHistoryPayload::TaskStarted {
                    description: "stack".into(),
                },
            })
            .await?;
        *current.lock().unwrap() = Some(second.clone());
        let on_second = reserve_job(&history, "instance").await?;
        let everything = history
            .search(HistoryQuery::default(), "instance".into())
            .await?;
        assert_eq!(everything.jobs.len(), 2);
        let first_only = history
            .search(
                HistoryQuery {
                    robot_id: Some(first.clone()),
                    ..HistoryQuery::default()
                },
                "instance".into(),
            )
            .await?;
        assert_eq!(
            first_only
                .jobs
                .iter()
                .map(|job| (job.run_id.as_str(), job.robot_id.as_ref()))
                .collect::<Vec<_>>(),
            vec![(on_first.as_str(), Some(&first))]
        );
        assert_eq!(
            first_only
                .tasks
                .iter()
                .map(|task| task.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["task-on-first"]
        );
        let second_only = history
            .search(
                HistoryQuery {
                    robot_id: Some(second),
                    ..HistoryQuery::default()
                },
                "instance".into(),
            )
            .await?;
        assert_eq!(second_only.jobs.len(), 1);
        assert_eq!(second_only.jobs[0].run_id, on_second);
        assert!(second_only.tasks.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn search_and_trace_agree_when_a_server_restarts_mid_run() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history.sqlite3");
        let history = JobHistory::open(&path, crate::runtime::HistorySources::none())?;
        let id = reserve_job(&history, "original").await?;
        history
            .append_run(JobRun {
                id: id.clone(),
                compilation_id: Some("compiled".into()),
                control_groups: vec!["arm".into()],
                phase: JobRunPhase::DispatchIntent { step: 1 },
                continuation: None,
                requested_steps: Vec::new(),
                steps: Vec::new(),
            })
            .await?;
        let query = HistoryQuery {
            failures_only: true,
            ..HistoryQuery::default()
        };
        assert!(
            history
                .search(query.clone(), "original".to_owned())
                .await?
                .jobs
                .is_empty()
        );
        drop(history);

        let history = JobHistory::open(&path, crate::runtime::HistorySources::none())?;
        let results = history.search(query, "replacement".to_owned()).await?;
        let [job] = results.jobs.as_slice() else {
            panic!("expected the interrupted job in failure search");
        };
        let run = history
            .inspect_run(id, "replacement".to_owned())
            .await?
            .expect("saved run");
        assert!(matches!(
            run.phase,
            JobRunPhase::Stopped {
                failure: ExecutionFailure::AdmissionUnknown { step: 1, .. }
            }
        ));
        assert_eq!(job.phase.as_ref(), Some(&run.phase));
        Ok(())
    }

    #[tokio::test]
    async fn history_reports_a_restart_before_the_first_checkpoint() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history.sqlite3");
        let history = JobHistory::open(&path, crate::runtime::HistorySources::none())?;
        let interrupted_id = reserve_job(&history, "original").await?;
        let failures = HistoryQuery {
            failures_only: true,
            ..HistoryQuery::default()
        };
        let trace = history
            .execution_trace(interrupted_id.clone(), "original".to_owned())
            .await?
            .expect("saved submission");
        assert!(trace.rejection.is_none());
        assert!(
            history
                .search(failures.clone(), "original".to_owned())
                .await?
                .jobs
                .is_empty()
        );
        let rejected_id = reserve_job(&history, "original").await?;
        history
            .append(
                rejected_id.clone(),
                JobEvent::Rejected("Saved rejection".into()),
            )
            .await?;
        drop(history);

        let history = JobHistory::open(&path, crate::runtime::HistorySources::none())?;
        reserve_job(&history, "replacement").await?;
        let jobs = history
            .search(failures, "replacement".to_owned())
            .await?
            .jobs;
        assert_eq!(jobs.len(), 2);
        let interrupted = jobs
            .iter()
            .find(|job| job.run_id == interrupted_id)
            .expect("interrupted submission in failure search");
        let rejected = jobs
            .iter()
            .find(|job| job.run_id == rejected_id)
            .expect("explicit rejection in failure search");
        assert_eq!(rejected.rejection.as_deref(), Some("Saved rejection"));
        let trace = history
            .execution_trace(interrupted_id, "replacement".to_owned())
            .await?
            .expect("saved submission");
        assert!(trace.run.is_none());
        assert_eq!(interrupted.rejection, trace.rejection);
        assert_eq!(
            trace.rejection.as_deref(),
            Some("The server restarted before the first job step was dispatched")
        );
        Ok(())
    }
}
