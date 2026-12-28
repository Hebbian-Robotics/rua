use std::collections::HashMap;

use anyhow::{Context, Result};
use futures_util::TryStreamExt;
use hebbian_contracts::{
    RobotId, RobotSession, SessionClient, SessionEndReason, SessionPhase, SessionQuery, UnixNanos,
};
use serde_json::Value;
use sqlx_core::connection::Connection;
use sqlx_core::query::query;
use sqlx_core::query_as::query_as;
use uuid::Uuid;

use super::PostgresHistory;
use crate::runtime::SessionRecord;
use crate::runtime::history::sessions::{SESSION_LIMIT, ended_at, signed};

type SessionRow = (
    Uuid,
    Option<String>,
    Option<String>,
    Value,
    Option<String>,
    i64,
    Option<i64>,
    Option<String>,
);

type ClientRow = (String, i64, Option<i64>);

fn signed_time(time: UnixNanos) -> Result<i64> {
    Ok(time.0.try_into()?)
}

fn unsigned_time(time: i64) -> Result<UnixNanos> {
    Ok(UnixNanos(time.try_into()?))
}

fn reason_name(reason: SessionEndReason) -> Result<String> {
    serde_json::to_value(reason)?
        .as_str()
        .map(str::to_owned)
        .context("A session end reason serializes to its name")
}

impl PostgresHistory {
    pub(in crate::runtime::history) async fn save_session(
        &self,
        record: &SessionRecord,
        confirmed: UnixNanos,
    ) -> Result<()> {
        let session_id = Uuid::parse_str(record.id.as_str())?;
        let ended = ended_at(&record.phase);
        let mut connection = self.acquire().await?;
        let mut transaction = connection.begin().await?;
        query(
            "INSERT INTO rua_history.sessions
             (api_group, session_id, robot_id, workspace_id, devices, recording,
              started_unix_nano, confirmed_unix_nano, ended_unix_nano, end_reason)
             VALUES ($1, $2, $3, $4, $5, $6, $7, greatest($7, $8), $9, $10)
             ON CONFLICT (api_group, session_id) DO UPDATE SET
                 confirmed_unix_nano = excluded.confirmed_unix_nano,
                 ended_unix_nano = excluded.ended_unix_nano,
                 end_reason = excluded.end_reason",
        )
        .bind(self.group.as_ref())
        .bind(session_id)
        .bind(record.origin.robot_id.as_ref().map(RobotId::as_str))
        .bind(record.origin.workspace_id.as_deref())
        .bind(serde_json::to_value(&record.origin.devices)?)
        .bind(record.recording.as_deref())
        .bind(signed_time(record.started_at)?)
        .bind(signed_time(confirmed)?)
        .bind(signed(ended.map(|(at, _)| at))?)
        .bind(ended.map(|(_, reason)| reason_name(reason)).transpose()?)
        .execute(&mut *transaction)
        .await?;
        for connection in &record.connections {
            let account = connection.identity.account.as_ref();
            query(
                "INSERT INTO rua_history.session_clients
                 (api_group, session_id, connection_id, client, account_issuer, account_subject,
                  connected_unix_nano, disconnected_unix_nano)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT (api_group, connection_id) DO UPDATE SET
                     disconnected_unix_nano = excluded.disconnected_unix_nano",
            )
            .bind(self.group.as_ref())
            .bind(session_id)
            .bind(Uuid::parse_str(connection.id.as_str())?)
            .bind(connection.identity.client.as_str())
            .bind(account.map(|account| account.issuer.as_str()))
            .bind(account.map(|account| account.subject.as_str()))
            .bind(signed_time(connection.connected_at)?)
            .bind(signed(connection.disconnected_at)?)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    pub(in crate::runtime::history) async fn close_interrupted_sessions(&self) -> Result<()> {
        let mut connection = self.acquire().await?;
        let mut transaction = connection.begin().await?;
        query(
            "UPDATE rua_history.session_clients client
             SET disconnected_unix_nano =
                 greatest(client.connected_unix_nano, session.confirmed_unix_nano)
             FROM rua_history.sessions session
             WHERE session.api_group = $1 AND session.ended_unix_nano IS NULL
               AND client.api_group = session.api_group
               AND client.session_id = session.session_id
               AND client.disconnected_unix_nano IS NULL",
        )
        .bind(self.group.as_ref())
        .execute(&mut *transaction)
        .await?;
        query(
            "UPDATE rua_history.sessions
             SET ended_unix_nano = confirmed_unix_nano, end_reason = $2
             WHERE api_group = $1 AND ended_unix_nano IS NULL",
        )
        .bind(self.group.as_ref())
        .bind(reason_name(SessionEndReason::ServerInterrupted)?)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    // INVARIANT: Returns one more than the limit when further sessions match.
    pub(in crate::runtime::history) async fn search_sessions(
        &self,
        filters: &SessionQuery,
        workspace_id: Option<&str>,
    ) -> Result<Vec<RobotSession>> {
        let mut connection = self.acquire().await?;
        let mut transaction = connection.begin().await?;
        query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *transaction)
            .await?;
        let rows: Vec<SessionRow> = query_as(
            "SELECT session_id, robot_id, workspace_id, devices, recording, started_unix_nano,
                    ended_unix_nano, end_reason
             FROM rua_history.sessions
             WHERE api_group = $1
               AND ($2::bigint IS NULL OR ended_unix_nano IS NULL OR ended_unix_nano >= $2)
               AND ($3::bigint IS NULL OR started_unix_nano < $3)
               AND ($5::text IS NULL OR workspace_id = $5)
               AND ($6::text IS NULL OR session_id = $6::uuid)
             ORDER BY started_unix_nano DESC LIMIT $4",
        )
        .bind(self.group.as_ref())
        .bind(signed(filters.from_unix_nano)?)
        .bind(signed(filters.until_unix_nano)?)
        .bind(i64::try_from(SESSION_LIMIT + 1)?)
        .bind(workspace_id)
        .bind(
            filters
                .session_id
                .as_ref()
                .map(hebbian_contracts::SessionId::as_str),
        )
        .fetch_all(&mut *transaction)
        .await?;
        let session_ids: Vec<Uuid> = rows.iter().map(|row| row.0).collect();
        let mut client_rows = query_as::<_, (Uuid, String, i64, Option<i64>)>(
            "SELECT session_id, client, connected_unix_nano, disconnected_unix_nano
             FROM rua_history.session_clients
             WHERE api_group = $1 AND session_id = ANY($2)
             ORDER BY connected_unix_nano, connection_id",
        )
        .bind(self.group.as_ref())
        .bind(session_ids)
        .fetch(&mut *transaction);
        let mut clients: HashMap<Uuid, Vec<ClientRow>> = HashMap::new();
        while let Some((session_id, client, connected, disconnected)) =
            client_rows.try_next().await?
        {
            clients
                .entry(session_id)
                .or_default()
                .push((client, connected, disconnected));
        }
        drop(client_rows);
        transaction.commit().await?;
        rows.into_iter()
            .map(|row| {
                let clients = clients.remove(&row.0).unwrap_or_default();
                stored_session(row, clients)
            })
            .collect()
    }
}

fn stored_session(row: SessionRow, clients: Vec<ClientRow>) -> Result<RobotSession> {
    let (id, robot_id, workspace_id, devices, recording, started, ended, reason) = row;
    Ok(RobotSession {
        id: id.to_string().try_into().map_err(anyhow::Error::msg)?,
        robot_id: robot_id
            .map(TryInto::try_into)
            .transpose()
            .map_err(anyhow::Error::msg)?,
        workspace_id,
        devices: serde_json::from_value(devices).context("Invalid saved session devices")?,
        started_unix_nano: unsigned_time(started)?,
        recording,
        clients: clients
            .into_iter()
            .map(|(client, connected, disconnected)| {
                Ok(SessionClient {
                    client: client.try_into().map_err(anyhow::Error::msg)?,
                    connected_unix_nano: unsigned_time(connected)?,
                    disconnected_unix_nano: disconnected.map(unsigned_time).transpose()?,
                })
            })
            .collect::<Result<_>>()?,
        phase: match (ended, reason) {
            (Some(ended), Some(reason)) => SessionPhase::Ended {
                reason: serde_json::from_value(Value::String(reason))
                    .context("Unknown saved session end reason")?,
                ended_unix_nano: unsigned_time(ended)?,
            },
            _ => SessionPhase::Active,
        },
    })
}
