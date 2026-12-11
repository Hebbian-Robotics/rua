use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use hebbian_contracts::{
    AgentHistoryEvent, AgentHistoryPage, CompiledJob, ExecutionFailure, ExecutionTrace,
    HistoryJobMatch, HistoryMatches, HistoryQuery, HistoryTaskMatch, JobRecordingReference, JobRun,
    JobRunPhase, JobSubmissionRecord, OperatorRole, UnixNanos,
};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::watch;

use super::submissions::OperationId;

mod postgres;

#[derive(Clone)]
enum HistoryStorage {
    Sqlite(Arc<Mutex<Connection>>),
    Postgres(postgres::PostgresHistory),
}

#[derive(Clone)]
pub(super) struct JobHistory {
    storage: HistoryStorage,
    active_recording: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    changes: watch::Sender<()>,
}

pub(super) enum JobEvent {
    Submitted(Box<JobSubmissionRecord>),
    Recording(JobRecordingReference),
    Compiled(Box<CompiledJob>),
    Rejected(String),
    RunState(Box<JobRun>),
}

pub(super) enum AgentEventReceipt {
    Recorded,
    AlreadyRecorded,
    ConflictingId,
}

impl JobHistory {
    pub(super) fn open(
        path: &Path,
        active_recording: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Result<Self> {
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
                 submitted_unix_nano TEXT NOT NULL
             ) STRICT;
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
                 payload TEXT NOT NULL CHECK (json_valid(payload))
             ) STRICT;
             CREATE INDEX IF NOT EXISTS agent_events_by_task ON agent_events(task_id, sequence);",
        )?;
        let migration = connection.unchecked_transaction()?;
        migration.execute_batch(include_str!("../../../hebbian_rua/history_search.sql"))?;
        migration.commit()?;
        Ok(Self {
            storage: HistoryStorage::Sqlite(Arc::new(Mutex::new(connection))),
            active_recording: Arc::new(active_recording),
            changes: watch::channel(()).0,
        })
    }

    pub(super) fn open_postgres(
        database_url: &str,
        group: Arc<str>,
        active_recording: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Result<Self> {
        Ok(Self {
            storage: HistoryStorage::Postgres(postgres::PostgresHistory::open(
                database_url,
                group,
            )?),
            active_recording: Arc::new(active_recording),
            changes: watch::channel(()).0,
        })
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<()> {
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
        if let HistoryStorage::Postgres(history) = &self.storage {
            let run_id = id.canonical_string();
            let attempt_id = uuid::Uuid::new_v4();
            let reservation = postgres::with_deadline(history.persist_reservation(
                &run_id,
                &server_instance_id,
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
                "INSERT INTO job_submissions VALUES (?1, ?2, ?3)
                 ON CONFLICT(run_id) DO NOTHING",
                params![
                    id.canonical_string(),
                    server_instance_id,
                    UnixNanos::now().0.to_string()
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

    pub(super) async fn append_agent_event(
        &self,
        event: AgentHistoryEvent,
    ) -> Result<AgentEventReceipt> {
        if let HistoryStorage::Postgres(history) = &self.storage {
            let receipt = postgres::with_deadline(history.append_agent_event(event)).await?;
            if matches!(receipt, AgentEventReceipt::Recorded) {
                self.changes.send_replace(());
            }
            return Ok(receipt);
        }
        let changes = self.changes.clone();
        self.access(move |connection| {
            let payload = serde_json::to_string(&event)?;
            let inserted = connection.execute(
                "INSERT INTO agent_events (event_id, task_id, received_unix_nano, payload)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT(event_id) DO NOTHING",
                params![
                    event.event_id,
                    event.task_id,
                    UnixNanos::now().0.to_string(),
                    payload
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

    pub(super) async fn task_events(
        &self,
        task_id: String,
        after: i64,
    ) -> Result<AgentHistoryPage> {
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

    pub(super) async fn search(
        &self,
        query: HistoryQuery,
        current_instance: String,
    ) -> Result<HistoryMatches> {
        const LIMIT: u16 = 100;
        if let HistoryStorage::Postgres(history) = &self.storage {
            return postgres::with_deadline(history.search(query, &current_instance)).await;
        }
        self.access(move |connection| {
            let text = query.text.as_deref().and_then(search_terms);
            let role = query.operator.map(|holder| match holder {
                OperatorRole::Agent => "agent",
                OperatorRole::Manual => "manual",
            });
            let filters = params![
                text,
                query.task_id,
                query.model,
                query.failures_only,
                role,
                LIMIT + 1,
                current_instance
            ];
            let mut tasks = search_tasks(connection, &filters[..6])?;
            let mut jobs = search_jobs(connection, filters, &current_instance)?;
            let truncated = tasks.len() > usize::from(LIMIT) || jobs.len() > usize::from(LIMIT);
            tasks.truncate(usize::from(LIMIT));
            jobs.truncate(usize::from(LIMIT));
            Ok(HistoryMatches {
                tasks,
                jobs,
                truncated,
            })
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
                submission: latest_event(connection, &id, "submitted")?,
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
            let run = decode_saved_run(serde_json::from_str(&payload)?)?;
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

fn normalize_archived_steps(steps: &mut serde_json::Value) {
    hebbian_contracts::tag_job_actions(steps);
    let Some(steps) = steps.as_array_mut() else {
        return;
    };
    for step in steps {
        let Some(arms) = step
            .get_mut("arms")
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        for action in arms.values_mut() {
            let Some(fields) = action.as_object_mut() else {
                continue;
            };
            if let Some(legacy_speed) = fields
                .get_mut("goal")
                .and_then(serde_json::Value::as_object_mut)
                .and_then(|goal| goal.remove("max_joint_speed"))
                && fields
                    .get("max_joint_speed")
                    .is_none_or(serde_json::Value::is_null)
            {
                fields.insert("max_joint_speed".into(), legacy_speed);
            }
        }
    }
}

fn decode_saved_run(mut payload: serde_json::Value) -> Result<JobRun> {
    if let Some(steps) = payload.get_mut("requested_steps") {
        normalize_archived_steps(steps);
    }
    serde_json::from_value(payload).context("Invalid saved job run")
}

fn decode_saved_event<Event: serde::de::DeserializeOwned>(
    kind: &str,
    mut payload: serde_json::Value,
) -> serde_json::Result<Option<Event>> {
    // WHY: Archived requests and inspection views predate the split between program
    // data and execution inputs. Normalize them only at the storage boundary.
    match kind {
        "submitted" => {
            if let Some(request) = payload
                .get_mut("request")
                .and_then(serde_json::Value::as_object_mut)
            {
                if request.get("kind").and_then(serde_json::Value::as_str) == Some("continuation") {
                    request.insert("kind".into(), "continue".into());
                }
                if request.get("kind").and_then(serde_json::Value::as_str) == Some("compiled")
                    && let Some(prior_job_run_id) = request
                        .remove("prior_job_run_id")
                        .filter(|id| !id.is_null())
                {
                    request.insert(
                        "continuation".into(),
                        serde_json::json!({
                            "prior_job_run_id": prior_job_run_id, "parent_attempted_steps": 0
                        }),
                    );
                }
                for program_field in ["job", "remaining"] {
                    if let Some(steps) = request
                        .get_mut(program_field)
                        .and_then(|program| program.get_mut("steps"))
                    {
                        normalize_archived_steps(steps);
                    }
                    if let Some(revisions) = request
                        .get_mut(program_field)
                        .and_then(serde_json::Value::as_object_mut)
                        .and_then(|program| program.remove("expected_revisions"))
                    {
                        request.entry("expected_revisions").or_insert(revisions);
                    }
                }
            }
        }
        "compiled" => {
            // WHY: Older artifacts lack the target limits. Keep their original event in storage
            // and allow the run, submission and recordings to be read independently.
            if !super::compiled_jobs::supports_compilation_schema(
                payload
                    .get("schema_version")
                    .and_then(serde_json::Value::as_u64),
            ) {
                return Ok(None);
            }
        }
        _ => {}
    }
    serde_json::from_value(payload).map(Some)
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
    let Some(payload) = payload else {
        return Ok(None);
    };
    Ok(decode_saved_event(kind, serde_json::from_str(&payload)?)?)
}

fn resolve_interrupted_run(
    mut run: JobRun,
    recorded_instance: &str,
    current_instance: &str,
    checkpoint_at: UnixNanos,
) -> JobRun {
    if recorded_instance != current_instance && run.phase.is_active() {
        for arm in run
            .steps
            .iter_mut()
            .flatten()
            .filter(|arm| arm.record.is_pending())
        {
            arm.record.phase = hebbian_contracts::CommandPhase::OutcomeUnknown {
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

fn search_tasks(
    connection: &Connection,
    filters: &[&dyn rusqlite::ToSql],
) -> Result<Vec<HistoryTaskMatch>> {
    let mut statement = connection.prepare(include_str!("history_tasks.sql"))?;
    let mut rows = statement.query(filters)?;
    let mut matches = Vec::new();
    while let Some(row) = rows.next()? {
        let time: String = row.get(3)?;
        matches.push(HistoryTaskMatch {
            task_id: row.get(0)?,
            description: row.get(1)?,
            model: row.get(2)?,
            last_event_unix_nano: UnixNanos(time.parse()?),
        });
    }
    Ok(matches)
}

fn search_jobs(
    connection: &Connection,
    filters: &[&dyn rusqlite::ToSql],
    current_instance: &str,
) -> Result<Vec<HistoryJobMatch>> {
    let mut statement = connection.prepare(include_str!("history_jobs.sql"))?;
    let mut rows = statement.query(filters)?;
    let mut matches = Vec::new();
    while let Some(row) = rows.next()? {
        let operator: Option<String> = row.get(2)?;
        let phase: Option<String> = row.get(4)?;
        let time: String = row.get(6)?;
        let recorded_instance: String = row.get(7)?;
        let phase = phase.as_deref().map(serde_json::from_str).transpose()?;
        let rejection = resolve_interrupted_submission(
            row.get(5)?,
            phase.is_some(),
            &recorded_instance,
            current_instance,
        );
        matches.push(HistoryJobMatch {
            run_id: row.get(0)?,
            task_id: row.get(1)?,
            operator: operator.as_deref().map(serde_json::from_str).transpose()?,
            demonstration_label: row.get(3)?,
            phase: phase.map(|phase| {
                resolve_interrupted_phase(phase, &recorded_instance, current_instance)
            }),
            rejection,
            submitted_unix_nano: UnixNanos(time.parse()?),
        });
    }
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use super::{JobEvent, JobHistory, OperationId};
    use hebbian_contracts::{
        ExecutionFailure, HistoryQuery, JobRun, JobRunPhase, JobSubmissionRecord,
        RecordedJobRequest,
    };

    #[test]
    fn archived_source_jobs_keep_their_execution_revisions() -> anyhow::Result<()> {
        let archived = serde_json::json!({
            "request": {
                "kind": "source",
                "job": {
                    "steps": [{"arms": {"arm": {"gripper_opening": 0.5}}}],
                    "expected_revisions": {"arm": 12}
                }
            }
        });
        let saved: JobSubmissionRecord = super::decode_saved_event("submitted", archived)?.unwrap();
        let hebbian_contracts::JobProgram::Source { job } = saved.request.program else {
            anyhow::bail!("archive did not contain a source job");
        };
        assert_eq!(saved.request.expected_revisions.get("arm"), Some(&12));
        assert_eq!(job.steps.len(), 1);
        Ok(())
    }

    fn sample_submission() -> JobSubmissionRecord {
        JobSubmissionRecord {
            request_fingerprint: None,
            purpose: None,
            request: RecordedJobRequest {
                program: hebbian_contracts::JobProgram::Compiled {
                    compilation_id: "compiled".into(),
                    continuation: None,
                },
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
                let mut history = JobHistory::open(&path, || None).unwrap();
                let mut server_instance = 0;
                let mut accepted_ids = std::collections::BTreeSet::new();
                let request_ids: [_; 4] = std::array::from_fn(|_| uuid::Uuid::new_v4());
                for (job_number, restart) in attempts {
                    if restart {
                        history = JobHistory::open(&path, || None).unwrap();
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
    #[ignore = "requires a TLS Postgres test database with the hosted history migrations"]
    async fn postgres_history_survives_reconnect_and_isolates_groups() -> anyhow::Result<()> {
        use hebbian_contracts::{AgentHistoryEvent, AgentHistoryPayload, UnixNanos};
        use std::sync::Arc;

        let url = std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?;
        let group: Arc<str> = Arc::from(uuid::Uuid::new_v4().to_string());
        let separate_group = Arc::from(uuid::Uuid::new_v4().to_string());
        let original = uuid::Uuid::new_v4().to_string();
        let replacement = uuid::Uuid::new_v4().to_string();
        let history = JobHistory::open_postgres(&url, group.clone(), || None)?;
        let isolated_history = JobHistory::open_postgres(&url, separate_group, || None)?;
        let id = reserve_job(&history, &original).await?;
        let task = AgentHistoryEvent {
            event_id: "event".into(),
            task_id: "task".into(),
            occurred_unix_nano: UnixNanos::now(),
            event: AgentHistoryPayload::TaskStarted {
                description: "red cube".into(),
                record: false,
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

        let history = JobHistory::open_postgres(&url, group, || None)?;
        assert_eq!(
            history.task_events("task".into(), 0).await?.events,
            vec![task]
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
    #[ignore = "requires a TLS Postgres test database with the hosted history migrations"]
    async fn postgres_recognizes_retried_numeric_agent_events() -> anyhow::Result<()> {
        use hebbian_contracts::{AgentHistoryEvent, AgentHistoryPayload, UnixNanos};

        let url = std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?;
        let group = std::sync::Arc::from(uuid::Uuid::new_v4().to_string());
        let history = JobHistory::open_postgres(&url, group, || None)?;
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
    #[ignore = "requires a TLS Postgres test database with the hosted history migrations"]
    async fn an_unconfirmed_reservation_is_recorded_as_not_dispatched() -> anyhow::Result<()> {
        use super::{HistoryStorage, postgres::ReservationState};

        let url = std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?;
        let instance = uuid::Uuid::new_v4().to_string();
        let group = std::sync::Arc::from(uuid::Uuid::new_v4().to_string());
        let history = JobHistory::open_postgres(&url, group, || None)?;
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
                sample_submission(),
                attempt_id,
                ReservationState::Pending,
            )
            .await?;
        backend
            .persist_reservation(
                &committed_id,
                &instance,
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
    #[ignore = "requires a TLS Postgres test database with the hosted history migrations"]
    async fn a_blocked_postgres_checkpoint_returns_an_error_without_advancing() -> anyhow::Result<()>
    {
        let url = std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?;
        let instance = uuid::Uuid::new_v4().to_string();
        let group: std::sync::Arc<str> = std::sync::Arc::from(uuid::Uuid::new_v4().to_string());
        let history = JobHistory::open_postgres(&url, group.clone(), || None)?;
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
                compilation_id: "compiled".into(),
                arms: vec!["arm".into()],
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
    async fn search_and_trace_agree_when_a_server_restarts_mid_run() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history.sqlite3");
        let history = JobHistory::open(&path, || None)?;
        let id = reserve_job(&history, "original").await?;
        history
            .append_run(JobRun {
                id: id.clone(),
                compilation_id: "compiled".into(),
                arms: vec!["arm".into()],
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

        let history = JobHistory::open(&path, || None)?;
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
        let history = JobHistory::open(&path, || None)?;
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

        let history = JobHistory::open(&path, || None)?;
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
