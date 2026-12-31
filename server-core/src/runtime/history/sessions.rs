use anyhow::{Context, Result};
use hebbian_contracts::{
    RobotSession, SessionEndReason, SessionMatches, SessionPhase, SessionQuery, UnixNanos,
};
use rusqlite::{Connection, params};

use super::{HistoryStorage, JobHistory, postgres};
use crate::runtime::SessionRecord;

pub(super) const SESSION_LIMIT: usize = 100;

pub(super) fn create_tables(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS sessions (
             session_id TEXT PRIMARY KEY NOT NULL,
             started_unix_nano INTEGER NOT NULL,
             confirmed_unix_nano INTEGER NOT NULL,
             ended_unix_nano INTEGER,
             session TEXT NOT NULL CHECK (json_valid(session)),
             -- The account behind each of the session's clients, in the same order.
             accounts TEXT NOT NULL CHECK (json_valid(accounts))
         ) STRICT;
         CREATE INDEX IF NOT EXISTS sessions_by_start ON sessions(started_unix_nano);",
    )?;
    Ok(())
}

pub(super) fn ended_at(phase: &SessionPhase) -> Option<(UnixNanos, SessionEndReason)> {
    match phase {
        SessionPhase::Active | SessionPhase::Ending { .. } => None,
        SessionPhase::Ended {
            reason,
            ended_unix_nano,
        } => Some((*ended_unix_nano, *reason)),
    }
}

// INVARIANT: The session counts only up to the last time the server confirmed it.
pub(super) fn interrupt(session: &mut RobotSession, confirmed: UnixNanos) {
    for client in &mut session.clients {
        client
            .disconnected_unix_nano
            .get_or_insert(UnixNanos(confirmed.0.max(client.connected_unix_nano.0)));
    }
    session.phase = SessionPhase::Ended {
        reason: SessionEndReason::ServerInterrupted,
        ended_unix_nano: confirmed,
    };
}

impl JobHistory {
    pub async fn save_session(&self, record: SessionRecord) -> Result<()> {
        let confirmed = UnixNanos::now();
        if let HistoryStorage::Postgres(history) = &self.storage {
            postgres::with_deadline(history.save_session(&record, confirmed)).await?;
        } else {
            self.access(move |connection| {
                let session = RobotSession::from(&record);
                let accounts: Vec<_> = record
                    .connections
                    .iter()
                    .map(|connection| connection.identity.account.as_ref())
                    .collect();
                connection.execute(
                    "INSERT INTO sessions
                     (session_id, started_unix_nano, confirmed_unix_nano, ended_unix_nano, session, accounts)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(session_id) DO UPDATE SET
                         confirmed_unix_nano = excluded.confirmed_unix_nano,
                         ended_unix_nano = excluded.ended_unix_nano,
                         session = excluded.session,
                         accounts = excluded.accounts",
                    params![
                        session.id.as_str(),
                        i64::try_from(session.started_unix_nano.0)?,
                        i64::try_from(confirmed.0)?,
                        ended_at(&session.phase)
                            .map(|(at, _)| i64::try_from(at.0))
                            .transpose()?,
                        serde_json::to_string(&session)?,
                        serde_json::to_string(&accounts)?,
                    ],
                )?;
                Ok(())
            })
            .await?;
        }
        self.changes.send_replace(());
        Ok(())
    }

    // INVARIANT: Call before this process starts a session.
    pub async fn close_interrupted_sessions(&self) -> Result<()> {
        if let HistoryStorage::Postgres(history) = &self.storage {
            return postgres::with_deadline(history.close_interrupted_sessions()).await;
        }
        self.access(|connection| {
            let transaction = connection.unchecked_transaction()?;
            let open = transaction
                .prepare(
                    "SELECT session, confirmed_unix_nano FROM sessions
                     WHERE ended_unix_nano IS NULL",
                )?
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (session, confirmed) in open {
                let mut session: RobotSession =
                    serde_json::from_str(&session).context("Invalid saved session")?;
                interrupt(&mut session, UnixNanos(confirmed.try_into()?));
                transaction.execute(
                    "UPDATE sessions SET ended_unix_nano = ?2, session = ?3 WHERE session_id = ?1",
                    params![
                        session.id.as_str(),
                        confirmed,
                        serde_json::to_string(&session)?
                    ],
                )?;
            }
            transaction.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn search_sessions(
        &self,
        query: SessionQuery,
        workspace_id: Option<String>,
    ) -> Result<SessionMatches> {
        let mut sessions = if let HistoryStorage::Postgres(history) = &self.storage {
            postgres::with_deadline(history.search_sessions(&query, workspace_id.as_deref()))
                .await?
        } else {
            self.access(move |connection| {
                connection
                    .prepare(
                        "SELECT session FROM sessions
                         WHERE (?1 IS NULL OR ended_unix_nano IS NULL OR ended_unix_nano >= ?1)
                           AND (?2 IS NULL OR started_unix_nano < ?2)
                           AND (?4 IS NULL OR session ->> '$.workspace_id' = ?4)
                           AND (?5 IS NULL OR session_id = ?5)
                         ORDER BY started_unix_nano DESC LIMIT ?3",
                    )?
                    .query_map(
                        params![
                            signed(query.from_unix_nano)?,
                            signed(query.until_unix_nano)?,
                            i64::try_from(SESSION_LIMIT + 1)?,
                            workspace_id,
                            query
                                .session_id
                                .as_ref()
                                .map(hebbian_contracts::SessionId::as_str)
                        ],
                        |row| row.get::<_, String>(0),
                    )?
                    .map(|session| serde_json::from_str(&session?).context("Invalid saved session"))
                    .collect::<Result<Vec<RobotSession>>>()
            })
            .await?
        };
        let truncated = sessions.len() > SESSION_LIMIT;
        sessions.truncate(SESSION_LIMIT);
        Ok(SessionMatches {
            sessions,
            truncated,
        })
    }
}

pub(super) fn signed(time: Option<UnixNanos>) -> Result<Option<i64>> {
    Ok(time.map(|time| i64::try_from(time.0)).transpose()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::history::{HistorySources, test_submission};
    use crate::runtime::submissions::OperationId;
    use crate::runtime::{ClientAccount, ClientConnection, ClientIdentity, SessionOrigin};
    use hebbian_contracts::{HistoryQuery, JobProgram, SessionId};
    use std::sync::{Arc, Mutex};

    fn ended(at: u64) -> SessionPhase {
        SessionPhase::Ended {
            reason: SessionEndReason::Requested,
            ended_unix_nano: UnixNanos(at),
        }
    }

    fn session(id: u8, started: u64, phase: SessionPhase) -> SessionRecord {
        SessionRecord {
            id: format!("00000000-0000-4000-8000-{id:012}")
                .try_into()
                .unwrap(),
            origin: SessionOrigin::default(),
            started_at: UnixNanos(started),
            recording: None,
            connections: vec![client(
                id,
                "viewer",
                started,
                ended_at(&phase).map(|(at, _)| at.0),
            )],
            phase,
        }
    }

    fn client(id: u8, name: &str, connected: u64, disconnected: Option<u64>) -> ClientConnection {
        ClientConnection {
            id: format!("10000000-0000-4000-8000-{id:012}")
                .try_into()
                .unwrap(),
            identity: ClientIdentity {
                client: name.to_owned().try_into().unwrap(),
                account: None,
            },
            connected_at: UnixNanos(connected),
            disconnected_at: disconnected.map(UnixNanos),
        }
    }

    fn listed_clients(session: &RobotSession) -> Vec<(&str, u64, Option<u64>)> {
        session
            .clients
            .iter()
            .map(|client| {
                (
                    client.client.as_str(),
                    client.connected_unix_nano.0,
                    client.disconnected_unix_nano.map(|time| time.0),
                )
            })
            .collect()
    }

    type OpenHistory<'a> = &'a dyn Fn(HistorySources) -> Result<JobHistory>;

    // WHY: Driver events detect N+1 regressions without relying on application counters.
    async fn search_with_query_count(history: &JobHistory) -> Result<SessionMatches> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tracing::instrument::WithSubscriber;
        use tracing_subscriber::prelude::*;

        struct HistorySelects(Arc<AtomicUsize>);

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for HistorySelects {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _context: tracing_subscriber::layer::Context<'_, S>,
            ) {
                struct Statement(bool);
                impl tracing::field::Visit for Statement {
                    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                        if field.name() == "db.statement" {
                            let sql = value.trim_start();
                            self.0 = sql.starts_with("SELECT") && sql.contains("FROM rua_history.");
                        }
                    }

                    fn record_debug(
                        &mut self,
                        _field: &tracing::field::Field,
                        _value: &dyn std::fmt::Debug,
                    ) {
                    }
                }
                if event.metadata().target() == "sqlx::query" {
                    let mut statement = Statement(false);
                    event.record(&mut statement);
                    if statement.0 {
                        self.0.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }

        let count = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(HistorySelects(Arc::clone(&count)));
        let matches = history
            .search_sessions(SessionQuery::default(), None)
            .with_subscriber(subscriber)
            .await?;
        if matches!(&history.storage, HistoryStorage::Postgres(_)) {
            assert_eq!(count.load(Ordering::Relaxed), 2, "history SELECT count");
        }
        Ok(matches)
    }

    async fn check_interrupted_sessions(open: OpenHistory<'_>) -> Result<()> {
        let before = UnixNanos::now();
        open(HistorySources::none())?
            .save_session(session(1, before.0, SessionPhase::Active))
            .await?;
        let after = UnixNanos::now();
        let restarted = open(HistorySources::none())?;
        restarted.close_interrupted_sessions().await?;
        let matches = restarted
            .search_sessions(SessionQuery::default(), None)
            .await?;
        let (ended, reason) = ended_at(&matches.sessions[0].phase).context("Still open")?;
        assert_eq!(reason, SessionEndReason::ServerInterrupted);
        assert!((before.0..=after.0).contains(&ended.0));
        assert_eq!(
            matches.sessions[0].clients[0].disconnected_unix_nano,
            Some(ended)
        );
        Ok(())
    }

    async fn check_time_range(open: OpenHistory<'_>) -> Result<()> {
        let history = open(HistorySources::none())?;
        for record in [
            session(1, 10, ended(20)),
            session(2, 30, ended(60)),
            session(3, 70, ended(80)),
        ] {
            history.save_session(record).await?;
        }
        let matches = history
            .search_sessions(
                SessionQuery {
                    from_unix_nano: Some(UnixNanos(40)),
                    until_unix_nano: Some(UnixNanos(50)),
                    session_id: None,
                },
                None,
            )
            .await?;
        let started: Vec<_> = matches
            .sessions
            .iter()
            .map(|session| session.started_unix_nano.0)
            .collect();
        assert_eq!(started, [30]);
        let chosen = SessionQuery {
            session_id: Some(session(3, 70, ended(80)).id),
            ..SessionQuery::default()
        };
        let matches = history.search_sessions(chosen, None).await?;
        assert_eq!(matches.sessions.len(), 1);
        assert_eq!(matches.sessions[0].started_unix_nano.0, 70);
        Ok(())
    }

    async fn check_session_clients(open: OpenHistory<'_>) -> Result<()> {
        let history = open(HistorySources::none())?;
        for record in [
            SessionRecord {
                connections: vec![client(31, "only", 1, Some(5))],
                ..session(1, 1, ended(5))
            },
            SessionRecord {
                connections: vec![],
                ..session(2, 6, ended(9))
            },
            SessionRecord {
                connections: vec![
                    client(13, "first", 10, Some(20)),
                    client(11, "second", 40, None),
                    client(12, "third", 40, Some(50)),
                ],
                ..session(3, 10, SessionPhase::Active)
            },
        ] {
            history.save_session(record).await?;
        }
        let matches = history
            .search_sessions(SessionQuery::default(), None)
            .await?;
        let clients: Vec<_> = matches
            .sessions
            .iter()
            .map(|session| (session.started_unix_nano.0, listed_clients(session)))
            .collect();
        assert_eq!(
            clients,
            [
                (
                    10,
                    vec![
                        ("first", 10, Some(20)),
                        ("second", 40, None),
                        ("third", 40, Some(50)),
                    ]
                ),
                (6, vec![]),
                (1, vec![("only", 1, Some(5))]),
            ]
        );
        Ok(())
    }

    async fn check_session_limit(open: OpenHistory<'_>) -> Result<()> {
        let history = open(HistorySources::none())?;
        let search = || search_with_query_count(&history);
        let empty = search().await?;
        assert_eq!(empty.sessions, []);
        assert!(!empty.truncated);

        for id in 1..=100 {
            let started = u64::from(id);
            let mut record = session(id, started, ended(started + 1));
            if id == 100 {
                record.connections = (102..=251)
                    .map(|connection| client(connection, "viewer", 100, Some(101)))
                    .collect();
            }
            history.save_session(record).await?;
        }
        let full = search().await?;
        assert_eq!(full.sessions.len(), 100);
        assert_eq!(full.sessions[0].clients.len(), 150);
        assert!(!full.truncated);

        history
            .save_session(session(101, 101, SessionPhase::Active))
            .await?;
        let overflowing = search().await?;
        let started: Vec<_> = overflowing
            .sessions
            .iter()
            .map(|session| session.started_unix_nano.0)
            .collect();
        assert_eq!(started, (2..=101).rev().collect::<Vec<_>>());
        assert!(overflowing.truncated);
        Ok(())
    }

    async fn check_session_filters(open: OpenHistory<'_>) -> Result<()> {
        let server = uuid::Uuid::new_v4().to_string();
        let open_session: Arc<Mutex<Option<SessionId>>> = Arc::default();
        let current = Arc::clone(&open_session);
        let history = open(HistorySources {
            current_session: Arc::new(move || current.lock().unwrap().clone()),
            ..HistorySources::none()
        })?;
        let first = session(1, 1, SessionPhase::Active).id;
        let second = session(2, 2, SessionPhase::Active).id;
        for tag in [None, Some(first.clone()), Some(second.clone())] {
            *open_session.lock().unwrap() = tag;
            let submission = test_submission(JobProgram::Compiled {
                compilation_id: "compiled".into(),
                continuation: None,
            });
            let id = OperationId::try_from(uuid::Uuid::new_v4().to_string().as_str())
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            assert!(history.reserve(id, server.clone(), submission).await?);
        }
        for (session_ids, expected) in [
            (None, 3),
            (Some(vec![first.clone()]), 1),
            (Some(vec![first, second]), 2),
            (Some(vec![]), 0),
        ] {
            let matches = history
                .search(
                    HistoryQuery {
                        session_ids: session_ids.clone(),
                        ..HistoryQuery::default()
                    },
                    server.clone(),
                )
                .await?;
            assert_eq!(matches.jobs.len(), expected, "{session_ids:?}");
        }
        let future = history
            .search(
                HistoryQuery {
                    from_unix_nano: Some(UnixNanos(UnixNanos::now().0 + 1)),
                    ..HistoryQuery::default()
                },
                server.clone(),
            )
            .await?;
        assert!(future.jobs.is_empty());
        Ok(())
    }

    async fn check_workspaces_are_separate(open: OpenHistory<'_>) -> Result<()> {
        let history = open(HistorySources::none())?;
        for (id, workspace) in [(1, "before-the-move"), (2, "after-the-move")] {
            let started = u64::from(id);
            let mut record = session(id, started, ended(started + 1));
            record.origin.workspace_id = Some(workspace.into());
            history.save_session(record).await?;
        }
        let matches = history
            .search_sessions(SessionQuery::default(), Some("after-the-move".into()))
            .await?;
        let workspaces: Vec<_> = matches
            .sessions
            .iter()
            .map(|session| session.workspace_id.as_deref())
            .collect();
        assert_eq!(workspaces, [Some("after-the-move")]);
        for (workspace, expected) in [("before-the-move", 1), ("after-the-move", 0)] {
            let chosen = SessionQuery {
                session_id: Some(session(1, 1, SessionPhase::Active).id),
                ..SessionQuery::default()
            };
            let matches = history
                .search_sessions(chosen, Some(workspace.into()))
                .await?;
            assert_eq!(matches.sessions.len(), expected, "{workspace}");
        }
        Ok(())
    }

    async fn check_with_sqlite(check: impl AsyncFn(OpenHistory<'_>) -> Result<()>) -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history.sqlite3");
        check(&|sources| JobHistory::open(&path, sources)).await
    }

    #[tokio::test]
    async fn a_session_left_open_by_a_crash_ends_when_it_was_last_confirmed() -> Result<()> {
        check_with_sqlite(check_interrupted_sessions).await
    }

    #[tokio::test]
    async fn a_time_range_selects_the_sessions_open_during_it() -> Result<()> {
        check_with_sqlite(check_time_range).await
    }

    #[tokio::test]
    async fn each_session_lists_only_its_own_clients_in_order() -> Result<()> {
        check_with_sqlite(check_session_clients).await
    }

    #[tokio::test]
    async fn a_search_keeps_the_newest_hundred_sessions_however_many_clients_they_have()
    -> Result<()> {
        check_with_sqlite(check_session_limit).await
    }

    #[tokio::test]
    async fn runs_can_be_searched_in_one_session_several_or_all() -> Result<()> {
        check_with_sqlite(check_session_filters).await
    }

    #[tokio::test]
    async fn a_workspace_sees_only_its_own_sessions() -> Result<()> {
        check_with_sqlite(check_workspaces_are_separate).await
    }

    #[tokio::test]
    async fn local_history_keeps_who_connected() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history.sqlite3");
        let mut record = session(1, 1, SessionPhase::Active);
        record.connections[0].identity.account = Some(ClientAccount {
            issuer: "https://accounts.example".into(),
            subject: "operator".into(),
        });
        JobHistory::open(&path, HistorySources::none())?
            .save_session(record)
            .await?;
        let subject: String = Connection::open(&path)?.query_row(
            "SELECT accounts ->> '$[0].subject' FROM sessions",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(subject, "operator");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "set RUA_HISTORY_TEST_DATABASE_URL to a disposable PostgreSQL database"]
    async fn postgres_sessions_behave_like_local_sessions() -> Result<()> {
        async fn check_with_postgres(
            check: impl AsyncFn(OpenHistory<'_>) -> Result<()>,
        ) -> Result<()> {
            let url = std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?;
            let group: Arc<str> = Arc::from(uuid::Uuid::new_v4().to_string());
            let pool = crate::runtime::PostgresHistoryPool::connect(&url).await?;
            check(&|sources| {
                Ok(JobHistory::open_postgres(
                    &pool,
                    Arc::clone(&group),
                    sources,
                ))
            })
            .await
        }
        check_with_postgres(check_interrupted_sessions).await?;
        check_with_postgres(check_time_range).await?;
        check_with_postgres(check_session_clients).await?;
        check_with_postgres(check_session_limit).await?;
        check_with_postgres(check_workspaces_are_separate).await?;
        check_with_postgres(check_session_filters).await
    }

    async fn postgres_history_in_new_group() -> Result<JobHistory> {
        let url = std::env::var("RUA_HISTORY_TEST_DATABASE_URL")?;
        Ok(JobHistory::open_postgres(
            &crate::runtime::PostgresHistoryPool::connect(&url).await?,
            uuid::Uuid::new_v4().to_string().into(),
            HistorySources::none(),
        ))
    }

    #[tokio::test]
    #[ignore = "set RUA_HISTORY_TEST_DATABASE_URL to a disposable PostgreSQL database"]
    async fn postgres_sessions_list_clients_by_time_then_id_whatever_order_they_were_saved()
    -> Result<()> {
        let history = postgres_history_in_new_group().await?;
        let record = SessionRecord {
            connections: vec![
                client(12, "third", 40, None),
                client(11, "second", 40, None),
                client(13, "first", 10, None),
            ],
            ..session(1, 1, SessionPhase::Active)
        };
        history.save_session(record).await?;
        let matches = history
            .search_sessions(SessionQuery::default(), None)
            .await?;
        assert_eq!(
            listed_clients(&matches.sessions[0]),
            [
                ("first", 10, None),
                ("second", 40, None),
                ("third", 40, None)
            ]
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "set RUA_HISTORY_TEST_DATABASE_URL to a disposable PostgreSQL database"]
    async fn postgres_sessions_with_the_same_id_stay_in_their_own_group() -> Result<()> {
        let groups = [
            (postgres_history_in_new_group().await?, "ours"),
            (postgres_history_in_new_group().await?, "theirs"),
        ];
        for (history, name) in &groups {
            let record = SessionRecord {
                connections: vec![client(1, name, 1, None)],
                ..session(1, 1, SessionPhase::Active)
            };
            history.save_session(record).await?;
        }
        for (history, name) in &groups {
            let matches = history
                .search_sessions(SessionQuery::default(), None)
                .await?;
            let clients: Vec<_> = matches.sessions.iter().map(listed_clients).collect();
            assert_eq!(clients, [[(*name, 1, None)]]);
        }
        Ok(())
    }
}
