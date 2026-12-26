//! Sessions: the periods during which connected clients operate a robot.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::robot_registry::{canonical_uuid, refined_text};
use crate::{AdapterSerial, CameraId, CameraName, RobotId, UnixNanos};

refined_text!(
    /// Identifies one session. Stored runs and agent events refer to it.
    SessionId,
    r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
    canonical_uuid,
    "Session ID {:?} must be a lowercase UUID"
);

refined_text!(
    /// Identifies one client's connection. Sent with each command and job.
    ConnectionId,
    r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
    canonical_uuid,
    "Connection ID {:?} must be a lowercase UUID"
);

refined_text!(
    /// How a client appears to everyone else connected to the robot.
    ClientName,
    r"^\S(.{0,98}\S)?$",
    |name| {
        (1..=100).contains(&name.chars().count())
            && name.trim() == name
            && !name.chars().any(char::is_control)
    },
    "Client name {:?} must contain 1 to 100 characters without surrounding spaces"
);

const fn record_by_default() -> bool {
    true
}

/// Connects one client to a robot, starting a session if none is active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectRequest {
    pub client: ClientName,
    /// Record a session that this client starts. An active session keeps its choice.
    #[serde(default = "record_by_default")]
    pub record: bool,
}

/// Removes one client. The session ends when the last client disconnects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DisconnectRequest {
    pub connection_id: ConnectionId,
}

/// Ends a session for every client. It names the session so a delayed request
/// cannot end a later one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EndSessionRequest {
    pub session_id: SessionId,
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionEndReason {
    /// The last client disconnected.
    LastClientLeft,
    /// Nobody used the robot for 30 minutes.
    Idle,
    /// Someone ended the session for everyone.
    Requested,
    ControllerOffline,
    /// The robot's controller was assigned elsewhere.
    ControllerReassigned,
    ServerShutdown,
    /// The server stopped without closing the session.
    ServerInterrupted,
}

/// Where a session is in its lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SessionPhase {
    Active,
    /// Accepted work is finishing. New work is refused.
    Ending {
        reason: SessionEndReason,
    },
    Ended {
        reason: SessionEndReason,
        ended_unix_nano: UnixNanos,
    },
}

/// A control group or camera in use for a whole session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionDevice {
    ControlGroup {
        name: String,
        /// None for control groups without hardware.
        adapter_serial: Option<AdapterSerial>,
    },
    Camera {
        name: CameraName,
        /// None for a camera that is not registered.
        camera_id: Option<CameraId>,
    },
}

/// One client's time in a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionClient {
    pub client: ClientName,
    pub connected_unix_nano: UnixNanos,
    /// None while the client is connected.
    pub disconnected_unix_nano: Option<UnixNanos>,
}

/// A period during which a robot accepts work from its connected clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RobotSession {
    pub id: SessionId,
    pub robot_id: Option<RobotId>,
    pub workspace_id: Option<String>,
    pub devices: Vec<SessionDevice>,
    pub started_unix_nano: UnixNanos,
    /// The session's recording. None when it started without one.
    pub recording: Option<String>,
    /// Everyone who has connected, in order.
    pub clients: Vec<SessionClient>,
    pub phase: SessionPhase,
}

/// A new connection and the session it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionConnection {
    /// Send this with each command. Keep its live stream open to stay connected.
    pub connection_id: ConnectionId,
    pub session: RobotSession,
    /// False when the session was already active.
    pub started: bool,
}

/// Select stored sessions. Every filter is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionQuery {
    /// Only sessions that were open at or after this time.
    pub from_unix_nano: Option<UnixNanos>,
    /// Only sessions that started before this time.
    pub until_unix_nano: Option<UnixNanos>,
    /// Only this session.
    pub session_id: Option<SessionId>,
}

/// Stored sessions, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionMatches {
    pub sessions: Vec<RobotSession>,
    /// Further matches exist. Narrow the time range to retrieve them.
    pub truncated: bool,
}

/// The finished recording of one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionRecording {
    pub session_id: SessionId,
    pub started_unix_nano: UnixNanos,
    pub ended_unix_nano: UnixNanos,
    pub size_bytes: u64,
}

/// Finished recordings from the robot's current workspace, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionRecordings {
    pub recordings: Vec<SessionRecording>,
    /// Pass this as `before_unix_nano` to list older recordings. None at the end of the
    /// list. A page can be empty before the end, when its sessions have no recording.
    pub older_before_unix_nano: Option<UnixNanos>,
    /// The archive cannot be reached, so recordings stored only there are missing.
    pub archive_unavailable: bool,
}

/// A temporary link that downloads one recording without other credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecordingDownloadLink {
    /// Path on this server. Add `?filename=name.mcap` to choose the file's name.
    pub path: String,
    /// A download that starts before this time can finish after it.
    pub expires_unix_nano: UnixNanos,
}
