use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use hebbian_contracts::{
    ClientName, ConnectionId, RobotId, RobotSession, SessionClient, SessionConnection,
    SessionDevice, SessionEndReason, SessionId, SessionPhase, UnixNanos,
};
use tokio::sync::watch;

pub const CONNECTION_REQUIRED: &str = "Connect to the robot first: rua connect";
const IDLE_SESSION_ENDED: &str =
    "The session ended after 30 minutes without use. Connect again: rua connect";
const SESSION_ENDING: &str = "The session is ending. Connect again once it has ended";

// CONSTRAINT: Every change sends and stores the whole client list, so bound it.
const CONNECTED_CLIENT_LIMIT: usize = 100;
const SESSION_CLIENT_LIMIT: usize = 2_000;

pub const CONNECTION_GRACE: Duration = Duration::from_secs(30);
pub const IDLE_LIMIT: Duration = Duration::from_mins(30);

#[derive(Clone, Debug, Default)]
pub struct SessionOrigin {
    pub robot_id: Option<RobotId>,
    pub workspace_id: Option<String>,
    pub devices: Vec<SessionDevice>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ClientAccount {
    pub issuer: String,
    pub subject: String,
}

#[derive(Clone, Debug)]
pub struct ClientIdentity {
    pub client: ClientName,
    pub account: Option<ClientAccount>,
}

#[derive(Clone, Debug)]
pub struct ClientConnection {
    pub id: ConnectionId,
    pub identity: ClientIdentity,
    pub connected_at: UnixNanos,
    pub disconnected_at: Option<UnixNanos>,
}

#[derive(Clone, Debug)]
pub struct SessionRecord {
    pub id: SessionId,
    pub origin: SessionOrigin,
    pub started_at: UnixNanos,
    pub recording: Option<String>,
    pub connections: Vec<ClientConnection>,
    pub phase: SessionPhase,
}

impl SessionRecord {
    fn admit_client(&self) -> Result<(), &'static str> {
        let connected = self
            .connections
            .iter()
            .filter(|connection| connection.disconnected_at.is_none())
            .count();
        if connected >= CONNECTED_CLIENT_LIMIT {
            return Err("Too many clients are connected to this robot. Disconnect one first");
        }
        if self.connections.len() >= SESSION_CLIENT_LIMIT {
            return Err("This session has had too many connections. \
                        End it for everyone, then connect again");
        }
        Ok(())
    }

    fn is_connected(&self, id: &ConnectionId) -> bool {
        self.connections
            .iter()
            .any(|connection| connection.id == *id && connection.disconnected_at.is_none())
    }

    fn begin_end(&mut self, reason: SessionEndReason) {
        self.phase = SessionPhase::Ending { reason };
        let now = UnixNanos::now();
        for connection in &mut self.connections {
            connection.disconnected_at.get_or_insert(now);
        }
    }
}

impl From<&SessionRecord> for RobotSession {
    fn from(record: &SessionRecord) -> Self {
        Self {
            id: record.id.clone(),
            robot_id: record.origin.robot_id.clone(),
            workspace_id: record.origin.workspace_id.clone(),
            devices: record.origin.devices.clone(),
            started_unix_nano: record.started_at,
            recording: record.recording.clone(),
            clients: record
                .connections
                .iter()
                .map(|connection| SessionClient {
                    client: connection.identity.client.clone(),
                    connected_unix_nano: connection.connected_at,
                    disconnected_unix_nano: connection.disconnected_at,
                })
                .collect(),
            phase: record.phase.clone(),
        }
    }
}

#[derive(Default)]
struct LiveStreams {
    open: usize,
    // INVARIANT: Changes whenever a stream opens, so an older expiry cannot
    // remove a client that has since returned.
    generation: u64,
}

#[derive(Default)]
struct SessionState {
    closed_to_new_sessions: bool,
    latest: Option<SessionRecord>,
    // INVARIANT: Why the latest session was ended for its workspace. A new session clears it.
    access_refusal: Option<String>,
    streams: BTreeMap<ConnectionId, LiveStreams>,
    last_used: Option<tokio::time::Instant>,
}

impl SessionState {
    fn phase(&self) -> Option<&SessionPhase> {
        self.latest.as_ref().map(|record| &record.phase)
    }

    fn active(&mut self) -> Option<&mut SessionRecord> {
        self.latest
            .as_mut()
            .filter(|record| record.phase == SessionPhase::Active)
    }

    fn admit_work(&self, id: Option<&ConnectionId>) -> Result<(), String> {
        if let Some(refusal) = &self.access_refusal {
            return Err(refusal.clone());
        }
        let Some(record) = &self.latest else {
            return Err(CONNECTION_REQUIRED.into());
        };
        match &record.phase {
            SessionPhase::Ending { .. } => Err(SESSION_ENDING.into()),
            SessionPhase::Active if id.is_some_and(|id| record.is_connected(id)) => Ok(()),
            SessionPhase::Ended {
                reason: SessionEndReason::Idle,
                ..
            } if id.is_some() => Err(IDLE_SESSION_ENDED.into()),
            SessionPhase::Active | SessionPhase::Ended { .. } => Err(CONNECTION_REQUIRED.into()),
        }
    }

    fn disconnect(&mut self, id: &ConnectionId) -> bool {
        self.streams.remove(id);
        let Some(record) = self.active() else {
            return false;
        };
        let Some(connection) = record
            .connections
            .iter_mut()
            .find(|connection| connection.id == *id && connection.disconnected_at.is_none())
        else {
            return false;
        };
        connection.disconnected_at = Some(UnixNanos::now());
        if record
            .connections
            .iter()
            .all(|connection| connection.disconnected_at.is_some())
        {
            record.begin_end(SessionEndReason::LastClientLeft);
        }
        true
    }
}

fn active_record_if_expected<'a>(
    state: &'a mut SessionState,
    expected: Option<&SessionId>,
) -> Option<&'a mut SessionRecord> {
    state
        .active()
        .filter(|record| expected.is_none_or(|expected| *expected == record.id))
}

fn new_uuid<Identifier: TryFrom<String, Error = String>>() -> Result<Identifier, String> {
    Identifier::try_from(uuid::Uuid::new_v4().to_string())
}

// INVARIANT: It outlives controller installations.
#[derive(Clone)]
pub struct RobotSessions {
    state: watch::Sender<SessionState>,
    connecting: Arc<tokio::sync::Mutex<()>>,
}

impl Default for RobotSessions {
    fn default() -> Self {
        Self {
            state: watch::Sender::new(SessionState::default()),
            connecting: Arc::default(),
        }
    }
}

impl RobotSessions {
    #[must_use]
    pub fn latest(&self) -> Option<RobotSession> {
        self.state.borrow().latest.as_ref().map(RobotSession::from)
    }

    #[must_use]
    pub fn latest_record(&self) -> Option<SessionRecord> {
        self.state.borrow().latest.clone()
    }

    #[must_use]
    pub fn open_session_id(&self) -> Option<SessionId> {
        self.state
            .borrow()
            .latest
            .as_ref()
            .filter(|record| !matches!(record.phase, SessionPhase::Ended { .. }))
            .map(|record| record.id.clone())
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.open_session_id().is_none()
    }

    pub fn require_connection(&self, id: Option<&ConnectionId>) -> Result<(), String> {
        let mut admission = Err(CONNECTION_REQUIRED.to_owned());
        // INVARIANT: Admitting work and counting it as use are one step, so the
        // idle limit cannot end the session in between.
        self.state.send_if_modified(|state| {
            admission = state.admit_work(id);
            if admission.is_ok() {
                state.last_used = Some(tokio::time::Instant::now());
            }
            false
        });
        admission
    }

    pub fn record_use(&self) {
        self.state.send_if_modified(|state| {
            state.last_used = Some(tokio::time::Instant::now());
            false
        });
    }

    pub fn end_if_idle(&self) {
        self.state.send_if_modified(|state| {
            let idle = state
                .last_used
                .is_some_and(|last_used| last_used.elapsed() >= IDLE_LIMIT);
            let Some(record) = state.active().filter(|_| idle) else {
                return false;
            };
            record.begin_end(SessionEndReason::Idle);
            state.streams.clear();
            true
        });
    }

    // INVARIANT: `start_recording` runs only when this starts a session, and its
    // failure leaves no session behind.
    pub async fn connect<Recording>(
        &self,
        identity: ClientIdentity,
        origin: SessionOrigin,
        start_recording: impl FnOnce() -> Recording,
    ) -> Result<SessionConnection, String>
    where
        Recording: Future<Output = Result<Option<String>, String>>,
    {
        // INVARIANT: Concurrent first clients share one session and recording.
        let _connecting = self.connecting.lock().await;
        let connection_id: ConnectionId = new_uuid()?;
        let connection = || ClientConnection {
            id: connection_id.clone(),
            identity: identity.clone(),
            connected_at: UnixNanos::now(),
            disconnected_at: None,
        };
        // WHY: The last client can leave at any time, so join in one step.
        let mut joined = None;
        self.state.send_if_modified(|state| {
            let Some(record) = state.active() else {
                return false;
            };
            if let Err(full) = record.admit_client() {
                joined = Some(Err(full));
                return false;
            }
            record.connections.push(connection());
            joined = Some(Ok(RobotSession::from(&*record)));
            state
                .streams
                .insert(connection_id.clone(), LiveStreams::default());
            state.last_used = Some(tokio::time::Instant::now());
            true
        });
        let (session, started) = if let Some(joined) = joined {
            (joined?, false)
        } else {
            if !self.is_closed() {
                return Err(SESSION_ENDING.into());
            }
            let record = SessionRecord {
                id: new_uuid()?,
                origin,
                recording: start_recording().await?,
                started_at: UnixNanos::now(),
                connections: vec![connection()],
                phase: SessionPhase::Active,
            };
            let session = RobotSession::from(&record);
            let published = self.state.send_if_modified(|state| {
                if state.closed_to_new_sessions {
                    return false;
                }
                state.latest = Some(record);
                state.access_refusal = None;
                state.streams = BTreeMap::from([(connection_id.clone(), LiveStreams::default())]);
                state.last_used = Some(tokio::time::Instant::now());
                true
            });
            if !published {
                return Err("The server is shutting down".into());
            }
            (session, true)
        };
        Ok(SessionConnection {
            connection_id,
            session,
            started,
        })
    }

    #[must_use]
    pub fn hold(&self, id: &ConnectionId) -> Option<LiveConnection> {
        let mut held = false;
        self.state.send_if_modified(|state| {
            if let Some(streams) = state.streams.get_mut(id) {
                streams.open += 1;
                streams.generation += 1;
                held = true;
            }
            false
        });
        let mut updates = self.state.subscribe();
        updates.mark_changed();
        held.then(|| LiveConnection {
            sessions: self.clone(),
            id: id.clone(),
            updates,
        })
    }

    fn expire_unless_live(&self, id: ConnectionId, generation: u64) {
        let sessions = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(CONNECTION_GRACE).await;
            sessions.state.send_if_modified(|state| {
                let expired = state
                    .streams
                    .get(&id)
                    .is_some_and(|streams| streams.open == 0 && streams.generation == generation);
                expired && state.disconnect(&id)
            });
        });
    }

    pub fn disconnect(&self, id: &ConnectionId) {
        self.state.send_if_modified(|state| state.disconnect(id));
    }

    pub fn request_end(&self, expected: &SessionId) {
        self.end_for_everyone(Some(expected), SessionEndReason::Requested);
    }

    pub fn end_reassigned(&self) {
        self.end_for_everyone(None, SessionEndReason::ControllerReassigned);
    }

    // INVARIANT: Controller availability governs work admission, never session ownership.
    fn end_for_everyone(&self, expected: Option<&SessionId>, reason: SessionEndReason) {
        self.state.send_if_modified(|state| {
            let Some(record) = active_record_if_expected(state, expected) else {
                return false;
            };
            record.begin_end(reason);
            state.streams.clear();
            true
        });
    }

    pub fn end_without_access(&self, expected: &SessionId, refusal: String) {
        self.state.send_if_modified(|state| {
            let Some(record) = active_record_if_expected(state, Some(expected)) else {
                return false;
            };
            record.begin_end(SessionEndReason::Requested);
            state.streams.clear();
            state.access_refusal = Some(refusal);
            true
        });
    }

    pub fn retire(&self) {
        self.end_for_everyone(None, SessionEndReason::ServerShutdown);
        self.state
            .send_modify(|state| state.closed_to_new_sessions = true);
    }

    pub async fn wait_for_ending(&self) -> Option<SessionRecord> {
        self.state
            .subscribe()
            .wait_for(|state| matches!(state.phase(), Some(SessionPhase::Ending { .. })))
            .await
            .ok()
            .and_then(|state| state.latest.clone())
    }

    #[must_use]
    pub fn changes(&self) -> SessionChanges {
        SessionChanges(self.state.subscribe())
    }

    pub fn finish_end(&self, id: &SessionId) {
        self.state.send_if_modified(|state| {
            let Some(record) = state.latest.as_mut().filter(|record| record.id == *id) else {
                return false;
            };
            let SessionPhase::Ending { reason } = record.phase else {
                return false;
            };
            record.phase = SessionPhase::Ended {
                reason,
                ended_unix_nano: UnixNanos::now(),
            };
            true
        });
    }
}

pub struct SessionChanges(watch::Receiver<SessionState>);

impl SessionChanges {
    pub async fn changed(&mut self) -> bool {
        self.0.changed().await.is_ok()
    }
}

pub struct LiveConnection {
    sessions: RobotSessions,
    id: ConnectionId,
    updates: watch::Receiver<SessionState>,
}

impl LiveConnection {
    pub async fn next_session(&mut self) -> Option<RobotSession> {
        self.updates.changed().await.ok()?;
        self.updates
            .borrow_and_update()
            .latest
            .as_ref()
            .filter(|record| record.is_connected(&self.id))
            .map(RobotSession::from)
    }
}

impl Drop for LiveConnection {
    fn drop(&mut self) {
        let mut idle_generation = None;
        self.sessions.state.send_if_modified(|state| {
            if let Some(streams) = state.streams.get_mut(&self.id) {
                streams.open -= 1;
                if streams.open == 0 {
                    idle_generation = Some(streams.generation);
                }
            }
            false
        });
        // WHY: Streams can be dropped while the server runtime shuts down.
        if let Some(generation) = idle_generation
            && tokio::runtime::Handle::try_current().is_ok()
        {
            self.sessions
                .expire_unless_live(self.id.clone(), generation);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(client: &str) -> ClientIdentity {
        ClientIdentity {
            client: ClientName::try_from(client.to_owned()).unwrap(),
            account: None,
        }
    }

    async fn connect(sessions: &RobotSessions, client: &str) -> SessionConnection {
        sessions
            .connect(identity(client), SessionOrigin::default(), || async {
                Ok(None)
            })
            .await
            .unwrap()
    }

    fn end_reason(sessions: &RobotSessions) -> Option<SessionEndReason> {
        match sessions.latest()?.phase {
            SessionPhase::Ending { reason } | SessionPhase::Ended { reason, .. } => Some(reason),
            SessionPhase::Active => None,
        }
    }

    #[tokio::test]
    async fn the_session_ends_when_the_last_client_disconnects() {
        let sessions = RobotSessions::default();
        let first = connect(&sessions, "viewer").await;
        let second = connect(&sessions, "script").await;
        assert!(first.started && !second.started);
        assert_eq!(first.session.id, second.session.id);
        sessions.disconnect(&first.connection_id);
        assert_eq!(end_reason(&sessions), None);
        assert_eq!(
            sessions.require_connection(Some(&first.connection_id)),
            Err(CONNECTION_REQUIRED.to_owned())
        );
        assert_eq!(
            sessions.require_connection(Some(&second.connection_id)),
            Ok(())
        );
        sessions.disconnect(&second.connection_id);
        assert_eq!(
            end_reason(&sessions),
            Some(SessionEndReason::LastClientLeft)
        );
        assert!(!sessions.is_closed());
        sessions.finish_end(&first.session.id);
        assert!(sessions.is_closed());
    }

    #[tokio::test]
    async fn work_needs_a_connection_even_during_a_session() {
        let sessions = RobotSessions::default();
        assert_eq!(
            sessions.require_connection(None),
            Err(CONNECTION_REQUIRED.to_owned())
        );
        connect(&sessions, "viewer").await;
        assert_eq!(
            sessions.require_connection(None),
            Err(CONNECTION_REQUIRED.to_owned())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_client_can_return_within_the_grace_period() {
        let sessions = RobotSessions::default();
        let id = connect(&sessions, "viewer").await.connection_id;
        let live = sessions.hold(&id);
        tokio::time::sleep(CONNECTION_GRACE * 10).await;
        assert_eq!(sessions.require_connection(Some(&id)), Ok(()));
        drop(live);
        tokio::time::sleep(CONNECTION_GRACE / 2).await;
        let returned = sessions.hold(&id);
        tokio::time::sleep(CONNECTION_GRACE * 2).await;
        assert_eq!(sessions.require_connection(Some(&id)), Ok(()));
        drop(returned);
        tokio::time::sleep(CONNECTION_GRACE * 2).await;
        assert_eq!(
            end_reason(&sessions),
            Some(SessionEndReason::LastClientLeft)
        );
        assert!(sessions.hold(&id).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_ends_once_nobody_has_used_it_for_the_idle_limit() {
        let sessions = RobotSessions::default();
        let app = connect(&sessions, "app").await.connection_id;
        let viewer = connect(&sessions, "viewer").await.connection_id;
        let _live = sessions.hold(&viewer);
        tokio::time::sleep(IDLE_LIMIT / 2).await;
        sessions.end_if_idle();
        assert_eq!(sessions.require_connection(Some(&app)), Ok(()));
        tokio::time::sleep(IDLE_LIMIT / 2).await;
        sessions.end_if_idle();
        assert_eq!(end_reason(&sessions), None);

        tokio::time::sleep(IDLE_LIMIT / 2).await;
        sessions.end_if_idle();
        assert_eq!(end_reason(&sessions), Some(SessionEndReason::Idle));
        let ended = sessions.latest().unwrap().id;
        sessions.finish_end(&ended);
        assert_eq!(
            sessions.require_connection(Some(&app)),
            Err(IDLE_SESSION_ENDED.to_owned())
        );
    }

    #[tokio::test]
    async fn losing_access_ends_the_session_and_says_why_until_the_next_one() {
        let sessions = RobotSessions::default();
        let first = connect(&sessions, "viewer").await;
        sessions.end_without_access(&first.session.id, "Closed for today".into());
        assert_eq!(
            sessions.require_connection(Some(&first.connection_id)),
            Err("Closed for today".to_owned())
        );
        sessions.finish_end(&first.session.id);
        assert_eq!(
            sessions.require_connection(None),
            Err("Closed for today".to_owned())
        );

        let second = connect(&sessions, "viewer").await;
        sessions.end_without_access(&first.session.id, "Closed for today".into());
        assert_eq!(
            sessions.require_connection(Some(&second.connection_id)),
            Ok(())
        );
    }

    #[tokio::test]
    async fn a_failed_recording_starts_no_session() {
        let sessions = RobotSessions::default();
        let failed = sessions
            .connect(identity("viewer"), SessionOrigin::default(), || async {
                Err("Recorder unavailable".to_owned())
            })
            .await;
        assert_eq!(failed, Err("Recorder unavailable".to_owned()));
        assert_eq!(sessions.latest(), None);
    }

    #[tokio::test]
    async fn ending_for_everyone_spares_a_later_session() {
        let sessions = RobotSessions::default();
        let first = connect(&sessions, "viewer").await.session;
        connect(&sessions, "script").await;
        sessions.request_end(&first.id);
        assert_eq!(end_reason(&sessions), Some(SessionEndReason::Requested));
        sessions.finish_end(&first.id);
        connect(&sessions, "viewer").await;
        sessions.request_end(&first.id);
        assert_eq!(end_reason(&sessions), None);
    }
}
