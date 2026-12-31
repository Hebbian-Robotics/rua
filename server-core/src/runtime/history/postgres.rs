use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sqlx_core::connection::Connection;
use sqlx_core::query::query;
use sqlx_core::query_as::query_as;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::raw_sql::raw_sql;
use sqlx_postgres::{PgConnection, PgPool, PgPoolOptions};
use uuid::Uuid;

use super::{
    AgentEventReceipt, AgentHistoryEvent, AgentHistoryPage, ExecutionTrace, HistoryMatches,
    HistoryQuery, JobEvent, JobRecordingReference, JobRun, JobSubmissionRecord, OperatorRole,
    RobotId, SEARCH_FETCH_LIMIT, SEARCH_LIMIT, SearchRows, SessionId, TaskSearchRow, UnixNanos,
    event_payload, resolve_interrupted_run, resolve_interrupted_submission, search_matches,
};

mod sessions;

#[derive(Clone)]
pub(super) struct PostgresHistory {
    pool: PgPool,
    group_slots: Arc<tokio::sync::Semaphore>,
    group: Arc<str>,
}

type PgJobSearchRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    Uuid,
    Option<String>,
    Option<Uuid>,
);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReservationState {
    Pending,
    Unconfirmed,
}

// INVARIANT: One connection budget for all robot histories served by a server.
#[derive(Clone)]
pub struct PostgresHistoryPool(PgPool);

const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(3);

// INVARIANT: Keep the group slot until the connection goes back to the shared pool.
struct HistoryConnection<'a> {
    connection: sqlx_core::pool::PoolConnection<sqlx_postgres::Postgres>,
    _slot: tokio::sync::SemaphorePermit<'a>,
}

impl std::ops::Deref for HistoryConnection<'_> {
    type Target = PgConnection;

    fn deref(&self) -> &Self::Target {
        &self.connection
    }
}

impl std::ops::DerefMut for HistoryConnection<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.connection
    }
}

impl PostgresHistoryPool {
    pub async fn connect(database_url: &str) -> Result<Self> {
        // INVARIANT: The Postgres driver gets its TLS backend from sqlx-core.
        // Detect a build without it before creating the lazy pool.
        sqlx_core::net::tls::error_if_unavailable()
            .context("Postgres history requires a TLS-enabled driver")?;
        let options = crate::postgres::connection_options(database_url)?;
        let pool = PgPoolOptions::new()
            .max_connections(24)
            .acquire_slow_threshold(Duration::from_millis(250))
            .acquire_timeout(CHECKOUT_TIMEOUT)
            .connect_with(options)
            .await?;
        tokio::time::timeout(Duration::from_secs(12), initialize_schema(&pool))
            .await
            .context("PostgreSQL history initialization timed out")??;
        Ok(Self(pool))
    }
}

async fn initialize_schema(pool: &PgPool) -> Result<()> {
    let mut transaction = pool.begin().await?;
    query("SELECT pg_advisory_xact_lock(1953853696, 2)")
        .execute(&mut *transaction)
        .await?;
    // WHY: A provisioned database can grant the server access to history
    // without granting it permission to create tables or indexes.
    let provisioned = query_scalar::<_, bool>(
        "SELECT to_regclass('rua_history.job_submissions') IS NOT NULL
            AND to_regclass('rua_history.job_events') IS NOT NULL
            AND to_regclass('rua_history.agent_events') IS NOT NULL
            AND to_regclass('rua_history.sessions') IS NOT NULL
            AND to_regclass('rua_history.session_clients') IS NOT NULL",
    )
    .fetch_one(&mut *transaction)
    .await?;
    if !provisioned {
        raw_sql(include_str!("schema.sql"))
            .execute(&mut *transaction)
            .await
            .context("Cannot create the PostgreSQL history schema")?;
    }
    transaction.commit().await?;
    Ok(())
}

impl PostgresHistory {
    pub(super) fn new(pool: &PostgresHistoryPool, group: Arc<str>) -> Self {
        Self {
            pool: pool.0.clone(),
            group_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            group,
        }
    }

    #[tracing::instrument(
        target = "rua::jobs",
        name = "history.pool.acquire",
        skip_all,
        fields(connections = self.pool.size(), idle = self.pool.num_idle()),
        err
    )]
    async fn acquire(&self) -> Result<HistoryConnection<'_>> {
        // WHY: Wait outside the pool so one group's blocked writes cannot occupy every connection.
        tokio::time::timeout(CHECKOUT_TIMEOUT, async {
            let slot = self.group_slots.acquire().await?;
            Ok(HistoryConnection {
                connection: self.pool.acquire().await?,
                _slot: slot,
            })
        })
        .await
        .context("Timed out waiting for a history connection")?
    }

    pub(super) async fn persist_reservation(
        &self,
        id: &str,
        instance: &str,
        (robot, session): (Option<&RobotId>, Option<&SessionId>),
        submission: JobSubmissionRecord,
        attempt_id: Uuid,
        state: ReservationState,
    ) -> Result<bool> {
        let instance = Uuid::parse_str(instance)?;
        let mut connection = self.acquire().await?;
        let mut transaction = connection.begin().await?;
        let inserted = query(
            "INSERT INTO rua_history.job_submissions
             (api_group, run_id, server_instance_id, submitted_unix_nano, robot_id, session_id)
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (api_group, run_id) DO NOTHING",
        )
        .bind(self.group.as_ref())
        .bind(id)
        .bind(instance)
        .bind(now()?)
        .bind(robot.map(RobotId::as_str))
        .bind(session_uuid(session)?)
        .execute(&mut *transaction)
        .await?
        .rows_affected()
            == 1;
        if inserted {
            query(
                "INSERT INTO rua_history.job_events (api_group, run_id, received_unix_nano, kind, payload)
                 VALUES ($1, $2, $3, 'submitted', $4 || jsonb_build_object('_reservationAttempt', $5::uuid))",
            )
            .bind(self.group.as_ref())
            .bind(id)
            .bind(now()?)
            .bind(serde_json::to_value(submission)?)
            .bind(attempt_id)
            .execute(&mut *transaction)
            .await?;
        }
        if state == ReservationState::Unconfirmed {
            // INVARIANT: The conflicting insert waits out an earlier in-flight commit.
            // INVARIANT: Only the attempt that inserted the submission can reject it.
            query(
                "INSERT INTO rua_history.job_events (api_group, run_id, received_unix_nano, kind, payload)
                 SELECT api_group, run_id, $4, 'rejected', to_jsonb($5::text)
                 FROM rua_history.job_submissions AS submission
                 WHERE api_group = $1 AND run_id = $2 AND server_instance_id = $3
                 AND EXISTS (
                     SELECT 1 FROM rua_history.job_events AS event
                     WHERE event.api_group = submission.api_group AND event.run_id = submission.run_id
                       AND event.kind = 'submitted' AND event.payload->>'_reservationAttempt' = $6
                 )
                 AND NOT EXISTS (
                     SELECT 1 FROM rua_history.job_events AS event
                     WHERE event.api_group = submission.api_group AND event.run_id = submission.run_id
                       AND event.kind IN ('run_state', 'rejected')
                 )",
            )
            .bind(self.group.as_ref())
            .bind(id)
            .bind(instance)
            .bind(now()?)
            .bind("Job history did not confirm admission. No job step was dispatched.")
            .bind(attempt_id.to_string())
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(inserted)
    }

    async fn insert_event(
        &self,
        connection: &mut PgConnection,
        id: &str,
        event: JobEvent,
    ) -> Result<()> {
        let (kind, payload) = event_payload(event)?;
        query(
            "INSERT INTO rua_history.job_events (api_group, run_id, received_unix_nano, kind, payload)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(self.group.as_ref())
        .bind(id)
        .bind(now()?)
        .bind(kind)
        .bind(payload)
        .execute(connection)
        .await?;
        Ok(())
    }

    pub(super) async fn append(&self, id: &str, event: JobEvent) -> Result<()> {
        self.insert_event(&mut *self.acquire().await?, id, event)
            .await
    }

    pub(super) async fn append_run(
        &self,
        run: JobRun,
        recording: Option<JobRecordingReference>,
    ) -> Result<()> {
        let mut connection = self.acquire().await?;
        let mut transaction = connection.begin().await?;
        let id = run.id.clone();
        if let Some(recording) = recording {
            self.insert_event(&mut transaction, &id, JobEvent::Recording(recording))
                .await?;
        }
        self.insert_event(&mut transaction, &id, JobEvent::RunState(Box::new(run)))
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub(super) async fn append_agent_event(
        &self,
        event: AgentHistoryEvent,
        robot: Option<&RobotId>,
        session: Option<&SessionId>,
    ) -> Result<AgentEventReceipt> {
        let mut connection = self.acquire().await?;
        let mut transaction = connection.begin().await?;
        // INVARIANT: Serialize same-task inserts so a later cursor cannot skip an earlier uncommitted row.
        query("SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))")
            .bind(self.group.as_ref())
            .bind(&event.task_id)
            .execute(&mut *transaction)
            .await?;
        let payload = serde_json::to_value(&event)?;
        let inserted = query(
            "INSERT INTO rua_history.agent_events (api_group, event_id, task_id, received_unix_nano, payload, robot_id, session_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (api_group, event_id) DO NOTHING",
        )
        .bind(self.group.as_ref())
        .bind(&event.event_id)
        .bind(&event.task_id)
        .bind(now()?)
        .bind(&payload)
        .bind(robot.map(RobotId::as_str))
        .bind(session_uuid(session)?)
        .execute(&mut *transaction)
        .await?
        .rows_affected() == 1;
        let receipt = if inserted {
            AgentEventReceipt::Recorded
        } else {
            let matches: bool = query_scalar(
                "SELECT payload = $3 FROM rua_history.agent_events WHERE api_group = $1 AND event_id = $2",
            )
            .bind(self.group.as_ref())
            .bind(&event.event_id)
            .bind(&payload)
            .fetch_one(&mut *transaction)
            .await?;
            if matches {
                AgentEventReceipt::AlreadyRecorded
            } else {
                AgentEventReceipt::ConflictingId
            }
        };
        transaction.commit().await?;
        Ok(receipt)
    }

    pub(super) async fn task_events(&self, task_id: &str, after: i64) -> Result<AgentHistoryPage> {
        const LIMIT: usize = 100;
        let mut rows: Vec<(i64, Value)> = query_as(
            "SELECT sequence, payload FROM rua_history.agent_events
             WHERE api_group = $1 AND task_id = $2 AND sequence > $3 ORDER BY sequence LIMIT 101",
        )
        .bind(self.group.as_ref())
        .bind(task_id)
        .bind(after)
        .fetch_all(&mut *self.acquire().await?)
        .await?;
        let next_after = if rows.len() > LIMIT {
            rows.truncate(LIMIT);
            rows.last().map(|(sequence, _)| sequence.to_string())
        } else {
            None
        };
        let events = rows
            .into_iter()
            .map(|(_, payload)| serde_json::from_value(payload))
            .collect::<serde_json::Result<_>>()?;
        Ok(AgentHistoryPage { events, next_after })
    }

    async fn latest_event<ValueType: DeserializeOwned>(
        &self,
        connection: &mut PgConnection,
        id: &str,
        kind: &str,
    ) -> Result<Option<ValueType>> {
        let payload: Option<Value> = query_scalar(
            "SELECT payload FROM rua_history.job_events WHERE api_group = $1 AND run_id = $2
             AND kind = $3 ORDER BY sequence DESC LIMIT 1",
        )
        .bind(self.group.as_ref())
        .bind(id)
        .bind(kind)
        .fetch_optional(connection)
        .await?;
        payload
            .map(serde_json::from_value)
            .transpose()
            .with_context(|| format!("Invalid saved {kind} event"))
    }

    pub(super) async fn inspect_run(
        &self,
        id: &str,
        current_instance: &str,
    ) -> Result<Option<JobRun>> {
        self.inspect_run_with_connection(&mut *self.acquire().await?, id, current_instance)
            .await
    }

    async fn inspect_run_with_connection(
        &self,
        connection: &mut PgConnection,
        id: &str,
        current_instance: &str,
    ) -> Result<Option<JobRun>> {
        let saved: Option<(Value, Uuid, i64)> = query_as(
            "SELECT events.payload, submissions.server_instance_id, events.received_unix_nano
             FROM rua_history.job_events events
             JOIN rua_history.job_submissions submissions USING (api_group, run_id)
             WHERE api_group = $1 AND run_id = $2 AND events.kind = 'run_state'
             ORDER BY events.sequence DESC LIMIT 1",
        )
        .bind(self.group.as_ref())
        .bind(id)
        .fetch_optional(connection)
        .await?;
        saved
            .map(|(payload, recorded_instance, checkpoint_at)| {
                let run = serde_json::from_value(payload).context("Invalid saved job run")?;
                Ok(resolve_interrupted_run(
                    run,
                    &recorded_instance.to_string(),
                    current_instance,
                    UnixNanos(checkpoint_at.try_into()?),
                ))
            })
            .transpose()
    }

    pub(super) async fn execution_trace(
        &self,
        id: String,
        current_instance: &str,
    ) -> Result<Option<ExecutionTrace>> {
        let mut connection = self.acquire().await?;
        let mut transaction = connection.begin().await?;
        query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *transaction)
            .await?;
        let metadata: Option<(Uuid, i64)> = query_as(
            "SELECT server_instance_id, submitted_unix_nano FROM rua_history.job_submissions
             WHERE api_group = $1 AND run_id = $2",
        )
        .bind(self.group.as_ref())
        .bind(&id)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some((instance, submitted_at)) = metadata else {
            return Ok(None);
        };
        let server_instance_id = instance.to_string();
        let payloads: Vec<Value> = query_scalar(
            "SELECT payload FROM rua_history.job_events WHERE api_group = $1 AND run_id = $2
             AND kind = 'recording' ORDER BY sequence",
        )
        .bind(self.group.as_ref())
        .bind(&id)
        .fetch_all(&mut *transaction)
        .await?;
        let recordings = payloads
            .into_iter()
            .map(serde_json::from_value)
            .collect::<serde_json::Result<_>>()?;
        let run = self
            .inspect_run_with_connection(&mut transaction, &id, current_instance)
            .await?;
        let rejection = resolve_interrupted_submission(
            self.latest_event(&mut transaction, &id, "rejected").await?,
            run.is_some(),
            &server_instance_id,
            current_instance,
        );
        let trace = ExecutionTrace {
            submitted_unix_nano: UnixNanos(submitted_at.try_into()?),
            submission: self
                .latest_event(&mut transaction, &id, "submitted")
                .await?
                .context("Missing saved job submission")?,
            compilation: self.latest_event(&mut transaction, &id, "compiled").await?,
            rejection,
            recordings,
            run,
            run_id: id,
            server_instance_id,
        };
        transaction.commit().await?;
        Ok(Some(trace))
    }

    pub(super) async fn forget_before(
        &self,
        cutoff: UnixNanos,
        current_instance: &str,
    ) -> Result<u64> {
        let cutoff = i64::try_from(cutoff.0)?;
        let current_instance = Uuid::parse_str(current_instance)?;
        let mut connection = self.acquire().await?;
        let mut transaction = connection.begin().await?;
        // INVARIANT: A submission is always written with its first event, so a
        // submission left without events is one whose finished run was deleted.
        query(
            "DELETE FROM rua_history.job_events WHERE api_group = $1 AND run_id IN (
                 SELECT run_id FROM rua_history.job_submissions jobs
                 WHERE api_group = $1
                   AND (SELECT max(received_unix_nano) FROM rua_history.job_events
                        WHERE api_group = $1 AND run_id = jobs.run_id) < $2
                   AND (jobs.server_instance_id <> $3
                        OR EXISTS (SELECT 1 FROM rua_history.job_events
                                WHERE api_group = $1 AND run_id = jobs.run_id AND kind = 'rejected')
                        OR (SELECT payload #>> '{phase,state}' FROM rua_history.job_events
                            WHERE api_group = $1 AND run_id = jobs.run_id AND kind = 'run_state'
                            ORDER BY sequence DESC LIMIT 1) IN ('completed', 'canceled', 'stopped')))",
        )
        .bind(self.group.as_ref())
        .bind(cutoff)
        .bind(current_instance)
        .execute(&mut *transaction)
        .await?;
        let forgotten_runs = query(
            "DELETE FROM rua_history.job_submissions jobs
             WHERE api_group = $1 AND submitted_unix_nano < $2
               AND NOT EXISTS (SELECT 1 FROM rua_history.job_events
                               WHERE api_group = $1 AND run_id = jobs.run_id)",
        )
        .bind(self.group.as_ref())
        .bind(cutoff)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        let forgotten_events = query(
            "DELETE FROM rua_history.agent_events WHERE api_group = $1 AND received_unix_nano < $2",
        )
        .bind(self.group.as_ref())
        .bind(cutoff)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        transaction.commit().await?;
        Ok(forgotten_runs + forgotten_events)
    }

    pub(super) async fn search(
        &self,
        filters: HistoryQuery,
        current_instance: &str,
    ) -> Result<HistoryMatches> {
        let text = filters
            .text
            .as_deref()
            .filter(|text| !text.trim().is_empty());
        let session_ids = filters
            .session_ids
            .as_ref()
            .map(|ids| {
                ids.iter()
                    .map(|id| Uuid::parse_str(id.as_str()))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        let from = super::sessions::signed(filters.from_unix_nano)?;
        let until = super::sessions::signed(filters.until_unix_nano)?;
        let role = filters.operator.map(|holder| match holder {
            OperatorRole::Agent => "agent",
            OperatorRole::Manual => "manual",
        });
        let mut connection = self.acquire().await?;
        let mut transaction = connection.begin().await?;
        query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *transaction)
            .await?;
        let tasks: Vec<(String, Option<String>, Option<String>, String)> =
            query_as(include_str!("../postgres_history_tasks.sql"))
                .bind(self.group.as_ref())
                .bind(text)
                .bind(&filters.task_id)
                .bind(&filters.model)
                .bind(filters.failures_only)
                .bind(role)
                .bind(SEARCH_FETCH_LIMIT)
                .bind(filters.robot_id.as_ref().map(RobotId::as_str))
                .bind(&session_ids)
                .bind(from)
                .bind(until)
                .fetch_all(&mut *transaction)
                .await?;
        let jobs: Vec<PgJobSearchRow> = query_as(include_str!("../postgres_history_jobs.sql"))
            .bind(self.group.as_ref())
            .bind(text)
            .bind(&filters.task_id)
            .bind(&filters.model)
            .bind(filters.failures_only)
            .bind(role)
            .bind(SEARCH_FETCH_LIMIT)
            .bind(Uuid::parse_str(current_instance)?)
            .bind(filters.robot_id.as_ref().map(RobotId::as_str))
            .bind(&session_ids)
            .bind(from)
            .bind(until)
            .fetch_all(&mut *transaction)
            .await?;
        transaction.commit().await?;
        let tasks_truncated = tasks.len() > usize::from(SEARCH_LIMIT);
        let jobs_truncated = jobs.len() > usize::from(SEARCH_LIMIT);
        let tasks = tasks
            .into_iter()
            .take(usize::from(SEARCH_LIMIT))
            .map(|(task_id, description, model, time)| {
                Ok(TaskSearchRow {
                    task_id,
                    description,
                    model,
                    last_event_unix_nano: UnixNanos(time.parse()?),
                })
            })
            .collect::<Result<_>>()?;
        let jobs = jobs
            .into_iter()
            .take(usize::from(SEARCH_LIMIT))
            .map(decode_job_search_row)
            .collect::<Result<_>>()?;
        Ok(search_matches(
            SearchRows {
                rows: tasks,
                truncated: tasks_truncated,
            },
            SearchRows {
                rows: jobs,
                truncated: jobs_truncated,
            },
            current_instance,
        ))
    }
}

pub(super) async fn with_deadline<T>(
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    // WHY: Pool checkout timeouts do not bound queries or transaction commits.
    tokio::time::timeout(Duration::from_secs(6), operation)
        .await
        .context("Postgres history operation timed out")?
}

fn decode_job_search_row(row: PgJobSearchRow) -> Result<super::JobSearchRow> {
    let (
        run_id,
        task_id,
        operator,
        demonstration_label,
        phase,
        rejection,
        time,
        instance,
        robot_id,
        session_id,
    ) = row;
    let instance = instance.to_string();
    let phase = phase.as_deref().map(serde_json::from_str).transpose()?;
    Ok(super::JobSearchRow {
        run_id,
        task_id,
        operator: operator.as_deref().map(serde_json::from_str).transpose()?,
        demonstration_label,
        rejection,
        phase,
        recorded_instance: instance,
        submitted_unix_nano: UnixNanos(time.try_into()?),
        robot_id: robot_id
            .map(RobotId::try_from)
            .transpose()
            .map_err(anyhow::Error::msg)?,
        session_id: session_id
            .map(|id| SessionId::try_from(id.to_string()))
            .transpose()
            .map_err(anyhow::Error::msg)?,
    })
}

fn session_uuid(session: Option<&SessionId>) -> Result<Option<Uuid>> {
    Ok(session.map(|id| Uuid::parse_str(id.as_str())).transpose()?)
}

fn now() -> Result<i64> {
    Ok(UnixNanos::now().0.try_into()?)
}

#[tokio::test]
#[ignore = "set RUA_HISTORY_TEST_DATABASE_URL to a disposable PostgreSQL database"]
async fn saturated_group_leaves_connections_for_other_groups() -> Result<()> {
    let pool =
        PostgresHistoryPool::connect(&std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?).await?;
    let busy = PostgresHistory::new(&pool, "busy".into());
    let another_handle = busy.clone();
    let other = PostgresHistory::new(&pool, "other".into());

    let first = busy.acquire().await?;
    let _second = busy.acquire().await?;
    let waiting = another_handle.acquire();
    tokio::pin!(waiting);
    tokio::select! {
        biased;
        _ = &mut waiting => anyhow::bail!("A busy group took a third connection"),
        result = other.acquire() => { result?; }
    }
    drop(first);
    waiting.await?;
    Ok(())
}
