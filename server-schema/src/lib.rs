use hebbian_contracts::{
    AssignWorkspaceControlGroupRequest, AssignWorkspaceControlGroupResponse, CameraInvite,
    CameraInviteRequest, CameraListing, CameraPublishRequest, CommandAnswer, CommandRecord,
    CommandSubmissionRequest, CompilationOutcome, CompiledJob, ControllerPairingCode,
    ControllerStatus, CreateWorkspaceRequest, CreateWorkspaceResponse, Job, JobCameraHistory,
    JobRun, LiveRun, MediaStatusReport, ObservationAnswer, ObservationRequest, OperationCompletion,
    OperationStatus, PosePreviewBatchRequest, PosePreviewBatchResponse, RecordingStatus,
    Recordings, RobotState, RoomAccess, RunEvent, RunSpansRequest, ServerCapabilities,
    ServerInstance, ServerMessage, ServerVersion, SimPlantContract, SubmitJobRunRequest, TraceFile,
    WorkspaceMemberships,
};
use schemars::generate::SchemaSettings;
use schemars::transform::RemoveRefSiblings;
use schemars::{JsonSchema, SchemaGenerator};
use serde_json::{Map, Value, json};

type SchemaOf = fn(&mut SchemaGenerator) -> Value;

fn schema_of<T: JsonSchema>(generator: &mut SchemaGenerator) -> Value {
    generator.subschema_for::<T>().to_value()
}

#[must_use]
pub fn observation_json() -> String {
    schema_json::<hebbian_contracts::ObservationContract>()
}

#[must_use]
pub fn sim_plant_json() -> String {
    schema_json::<SimPlantContract>()
}

#[must_use]
pub fn group_configuration_json() -> String {
    schema_json::<hebbian_contracts::GroupConfiguration>()
}

#[expect(
    clippy::expect_used,
    reason = "Schemars schemas contain only JSON-compatible data and cannot fail JSON serialization."
)]
fn schema_json<T: JsonSchema>() -> String {
    let schema = schemars::schema_for!(T);
    let mut text = serde_json::to_string_pretty(&schema).expect("a schema serializes");
    text.push('\n');
    text
}

enum Reply {
    Json(SchemaOf),
    Created(SchemaOf),
    File(&'static [&'static str]),
    NoContent,
}

// WHY: Metering charges robot operations.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    Root,
    Account,
    Robot,
    Operator,
}

impl Scope {
    const fn label(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Account => "account",
            Self::Robot => "robot",
            Self::Operator => "operator",
        }
    }
}

pub const ROBOT_PREFIX: &str = "/v1/robots/{robot_id}";

#[derive(Clone, Copy, Debug)]
pub struct RobotOperation {
    pub method: HttpMethod,
    pub path: &'static str,
}

// WHY: Shared with the server router so the documented and the served operations
// cannot drift apart.
#[must_use]
pub fn robot_operations() -> Vec<RobotOperation> {
    routes()
        .into_iter()
        .filter(|route| route.scope == Scope::Robot)
        .map(|route| RobotOperation {
            method: route.method,
            path: route.path,
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Delete,
}

impl HttpMethod {
    #[must_use]
    pub const fn openapi_key(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Post => "post",
            Self::Put => "put",
            Self::Delete => "delete",
        }
    }
}

struct Route {
    scope: Scope,
    operation: &'static str,
    method: HttpMethod,
    path: &'static str,
    summary: &'static str,
    request: Option<SchemaOf>,
    reply: Reply,
    sdk: bool,
}

#[expect(clippy::too_many_arguments, reason = "One row of the route table.")]
const fn route(
    scope: Scope,
    operation: &'static str,
    method: HttpMethod,
    path: &'static str,
    summary: &'static str,
    request: Option<SchemaOf>,
    reply: Reply,
    sdk: bool,
) -> Route {
    Route {
        scope,
        operation,
        method,
        path,
        summary,
        request,
        reply,
        sdk,
    }
}

#[must_use]
#[allow(clippy::too_many_lines)]
fn routes() -> Vec<Route> {
    vec![
        route(
            Scope::Robot,
            "preview_poses",
            HttpMethod::Post,
            "/pose_previews",
            "Preview independent pose candidates for one control group in input order.",
            Some(schema_of::<PosePreviewBatchRequest>),
            Reply::Json(schema_of::<PosePreviewBatchResponse>),
            true,
        ),
        route(
            Scope::Robot,
            "stream_events",
            HttpMethod::Get,
            "/events",
            "Stream server events with resumable event IDs.",
            None,
            Reply::File(&["text/event-stream"]),
            false,
        ),
        route(
            Scope::Robot,
            "get_server_instance",
            HttpMethod::Get,
            "/instance",
            "Identify the current server process.",
            None,
            Reply::Json(schema_of::<ServerInstance>),
            true,
        ),
        route(
            Scope::Root,
            "get_health",
            HttpMethod::Get,
            "/health",
            "Answers while the process runs.",
            None,
            Reply::Json(schema_of::<std::collections::BTreeMap<String, String>>),
            false,
        ),
        route(
            Scope::Root,
            "get_server_version",
            HttpMethod::Get,
            "/version",
            "Return the running server's package version and source revision.",
            None,
            Reply::Json(schema_of::<ServerVersion>),
            true,
        ),
        route(
            Scope::Robot,
            "get_server_capabilities",
            HttpMethod::Get,
            "/capabilities",
            "Report configured optional features for this server or controller.",
            None,
            Reply::Json(schema_of::<ServerCapabilities>),
            true,
        ),
        route(
            Scope::Robot,
            "list_traces",
            HttpMethod::Get,
            "/traces",
            "The controller's trace files, newest first.",
            None,
            Reply::Json(schema_of::<Vec<TraceFile>>),
            true,
        ),
        route(
            Scope::Robot,
            "get_trace_file",
            HttpMethod::Get,
            "/traces/{id}",
            "Download a trace by its listed ID as MCAP or legacy gzip-compressed JSONL.",
            None,
            Reply::File(&["application/mcap", "application/gzip"]),
            true,
        ),
        route(
            Scope::Robot,
            "get_robot_model_asset",
            HttpMethod::Get,
            "/model/{control_group}/{*asset}",
            "The configured control group's URDF as robot.urdf, or a referenced mesh (asset may contain slashes).",
            None,
            Reply::File(&["application/xml", "application/octet-stream"]),
            false,
        ),
        route(
            Scope::Account,
            "account_status",
            HttpMethod::Get,
            "/v1/account",
            "Identify the authenticated account and credential type.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::AccountStatus>),
            true,
        ),
        route(
            Scope::Account,
            "list_account_tokens",
            HttpMethod::Get,
            "/v1/account/api-tokens",
            "List active API tokens owned by the signed-in account. Requires an account session.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::AccountTokens>),
            true,
        ),
        route(
            Scope::Account,
            "create_account_token",
            HttpMethod::Post,
            "/v1/account/api-tokens",
            "Issue an account API token. Requires an account session. Save the secret when it is returned.",
            Some(schema_of::<hebbian_contracts::CreateAccountTokenRequest>),
            Reply::Created(schema_of::<hebbian_contracts::CreatedAccountToken>),
            true,
        ),
        route(
            Scope::Account,
            "revoke_account_token",
            HttpMethod::Delete,
            "/v1/account/api-tokens/{token_id}",
            "Revoke an account API token. Requires an account session.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::RevokeAccountTokenResponse>),
            true,
        ),
        route(
            Scope::Account,
            "report_client_timing",
            HttpMethod::Post,
            "/v1/client-timings",
            "Report elapsed time for a sampled request using the returned trace parent.",
            Some(schema_of::<hebbian_contracts::ClientTiming>),
            Reply::NoContent,
            false,
        ),
        route(
            Scope::Account,
            "list_workspace_assignments",
            HttpMethod::Get,
            "/v1/workspaces/assignments",
            "List all visible workspace memberships and assigned control groups together, including workspaces without control groups.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::WorkspaceAssignments>),
            true,
        ),
        route(
            Scope::Account,
            "list_workspaces",
            HttpMethod::Get,
            "/v1/workspaces",
            "List the workspaces accessible to the current operator.",
            None,
            Reply::Json(schema_of::<WorkspaceMemberships>),
            true,
        ),
        route(
            Scope::Account,
            "list_robots",
            HttpMethod::Get,
            "/v1/robots",
            "List the robots the caller can use, with capabilities, feedback and reservations.",
            None,
            Reply::Json(schema_of::<Vec<hebbian_contracts::Robot>>),
            true,
        ),
        route(
            Scope::Account,
            "get_robot",
            HttpMethod::Get,
            "/v1/robots/{robot_id}",
            "Read one robot's capabilities, feedback and reservation.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::Robot>),
            true,
        ),
        route(
            Scope::Account,
            "set_robot_alias",
            HttpMethod::Put,
            "/v1/robots/{robot_id}/alias",
            "Set your personal alias for a robot within its workspace.",
            Some(schema_of::<hebbian_contracts::SetRobotAliasRequest>),
            Reply::Json(schema_of::<hebbian_contracts::RobotAlias>),
            true,
        ),
        route(
            Scope::Account,
            "list_session_recordings",
            HttpMethod::Get,
            "/v1/robots/{robot_id}/session-recordings",
            "List finished recordings from the robot's current workspace, newest first.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::SessionRecordings>),
            false,
        ),
        route(
            Scope::Account,
            "create_recording_download_link",
            HttpMethod::Get,
            "/v1/robots/{robot_id}/session-recordings/{session_id}/download-link",
            "Create a temporary link that downloads a session's recording in a browser.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::RecordingDownloadLink>),
            false,
        ),
        route(
            Scope::Root,
            "download_linked_recording",
            HttpMethod::Get,
            "/v1/recording-downloads/{code}",
            "Download the recording that a temporary link names.",
            None,
            Reply::File(&["application/octet-stream"]),
            false,
        ),
        route(
            Scope::Account,
            "list_workspace_control_groups",
            HttpMethod::Get,
            "/v1/workspaces/{workspace_id}/control-groups",
            "List the workspace's control groups and the robots that serve them.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::WorkspaceControlGroups>),
            true,
        ),
        route(
            Scope::Account,
            "enroll_robot",
            HttpMethod::Post,
            "/v1/robot-enrollments",
            "Allocate a controller in an administered workspace and return a single-use pairing code. Requires server opt-in.",
            Some(schema_of::<hebbian_contracts::RobotEnrollmentRequest>),
            Reply::Json(schema_of::<hebbian_contracts::RobotEnrollment>),
            false,
        ),
        route(
            Scope::Account,
            "create_workspace",
            HttpMethod::Post,
            "/v1/workspaces",
            "Create a workspace.",
            Some(schema_of::<CreateWorkspaceRequest>),
            Reply::Created(schema_of::<CreateWorkspaceResponse>),
            false,
        ),
        route(
            Scope::Account,
            "update_workspace_member",
            HttpMethod::Post,
            "/v1/workspaces/{workspace_id}/members",
            "Grant, change or remove an account's workspace membership.",
            Some(schema_of::<hebbian_contracts::UpdateWorkspaceMemberRequest>),
            Reply::NoContent,
            false,
        ),
        route(
            Scope::Account,
            "assign_workspace_control_group",
            HttpMethod::Post,
            "/v1/workspaces/{workspace_id}/control-groups",
            "Move a control group to a workspace.",
            Some(schema_of::<AssignWorkspaceControlGroupRequest>),
            Reply::Json(schema_of::<AssignWorkspaceControlGroupResponse>),
            false,
        ),
        route(
            Scope::Robot,
            "get_state",
            HttpMethod::Get,
            "/state",
            "The whole server.",
            None,
            Reply::Json(schema_of::<RobotState>),
            true,
        ),
        route(
            Scope::Robot,
            "describe_robot",
            HttpMethod::Get,
            "/robot",
            "Describe configured control groups, supported motions, grippers, and cameras.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::RobotDescription>),
            true,
        ),
        route(
            Scope::Robot,
            "compile_job",
            HttpMethod::Post,
            "/jobs/compile",
            "Compile a job without acquiring control or moving hardware.",
            Some(schema_of::<Job>),
            Reply::Json(schema_of::<CompilationOutcome>),
            true,
        ),
        route(
            Scope::Robot,
            "import_compiled_job",
            HttpMethod::Post,
            "/jobs/compiled/import",
            "Load an exported compilation by recompiling its source against this server.",
            Some(schema_of::<CompiledJob>),
            Reply::Json(schema_of::<CompilationOutcome>),
            true,
        ),
        route(
            Scope::Robot,
            "inspect_compiled_job",
            HttpMethod::Get,
            "/jobs/compiled/{id}",
            "Inspect a retained server-owned compilation.",
            None,
            Reply::Json(schema_of::<CompiledJob>),
            true,
        ),
        route(
            Scope::Robot,
            "submit_job_run_http",
            HttpMethod::Post,
            "/job-runs",
            "Submit a source, compiled, or continuation program.",
            Some(schema_of::<SubmitJobRunRequest>),
            Reply::Json(schema_of::<String>),
            true,
        ),
        route(
            Scope::Robot,
            "cancel_job_run_http",
            HttpMethod::Post,
            "/job-runs/{id}/cancel",
            "Cancel a job.",
            None,
            Reply::NoContent,
            true,
        ),
        route(
            Scope::Robot,
            "get_latest_job_run",
            HttpMethod::Get,
            "/job-runs/latest",
            "The newest job, if any.",
            None,
            Reply::Json(schema_of::<Option<JobRun>>),
            false,
        ),
        route(
            Scope::Robot,
            "inspect_run",
            HttpMethod::Get,
            "/job-runs/{id}",
            "A running or recently finished job by identifier.",
            None,
            Reply::Json(schema_of::<JobRun>),
            true,
        ),
        route(
            Scope::Robot,
            "record_agent_history_event_http",
            HttpMethod::Post,
            "/history/events",
            "Record an agent history event idempotently.",
            Some(schema_of::<hebbian_contracts::AgentHistoryEvent>),
            Reply::Json(schema_of::<()>),
            true,
        ),
        route(
            Scope::Robot,
            "search_history",
            HttpMethod::Post,
            "/history/search",
            "Search saved tasks and job runs by text, task, model, operator, session, time, or failure.",
            Some(schema_of::<hebbian_contracts::HistoryQuery>),
            Reply::Json(schema_of::<hebbian_contracts::HistoryMatches>),
            true,
        ),
        route(
            Scope::Robot,
            "stream_history_changes",
            HttpMethod::Get,
            "/history/changes",
            "Stream a history refresh notice on connection and after durable changes.",
            None,
            Reply::File(&["text/event-stream"]),
            false,
        ),
        route(
            Scope::Robot,
            "read_task_history_events",
            HttpMethod::Get,
            "/history/tasks/{id}/events/{after}",
            "Read a page of durable agent events for a task. Start at cursor 0.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::AgentHistoryPage>),
            true,
        ),
        route(
            Scope::Robot,
            "inspect_execution_trace",
            HttpMethod::Get,
            "/job-runs/{id}/trace",
            "Inspect a saved job submission, compilation, outcome, and recording references.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::ExecutionTrace>),
            true,
        ),
        route(
            Scope::Robot,
            "wait_job_run_completion",
            HttpMethod::Get,
            "/job-runs/{id}/completion",
            "Wait for one retained execution to finish. Returns null if still running after twenty seconds.",
            None,
            Reply::Json(schema_of::<Option<JobRun>>),
            true,
        ),
        route(
            Scope::Robot,
            "get_job_camera_history",
            HttpMethod::Get,
            "/job-runs/{id}/images",
            "Read the server's retained camera images for one execution.",
            None,
            Reply::Json(schema_of::<Option<JobCameraHistory>>),
            true,
        ),
        route(
            Scope::Robot,
            "send_job_input_http",
            HttpMethod::Post,
            "/job-runs/{id}/input",
            "Update, hold or finish an interactive job. Returns its run ID.",
            Some(schema_of::<hebbian_contracts::JobInput>),
            Reply::Json(schema_of::<String>),
            true,
        ),
        route(
            Scope::Robot,
            "submit_command_http",
            HttpMethod::Post,
            "/commands",
            "Submit an individual control group command.",
            Some(schema_of::<CommandSubmissionRequest>),
            Reply::Json(schema_of::<CommandAnswer>),
            true,
        ),
        route(
            Scope::Robot,
            "capture_observation_http",
            HttpMethod::Post,
            "/observations",
            "Capture selected control group state and camera frames under the same observation revisions.",
            Some(schema_of::<ObservationRequest>),
            Reply::Json(schema_of::<ObservationAnswer>),
            true,
        ),
        route(
            Scope::Robot,
            "get_operation",
            HttpMethod::Get,
            "/operations/{id}",
            "The retained status and outcomes of an operation.",
            None,
            Reply::Json(schema_of::<OperationStatus>),
            true,
        ),
        route(
            Scope::Robot,
            "wait_operation_http",
            HttpMethod::Post,
            "/operations/{id}/completion",
            "Wait for a terminal operation and the event sequence of its reflected control group state. Returns null if still waiting.",
            Some(schema_of::<ServerInstance>),
            Reply::Json(schema_of::<Option<OperationCompletion>>),
            true,
        ),
        route(
            Scope::Robot,
            "record_run_event_http",
            HttpMethod::Post,
            "/run/events",
            "Record a model-loop event.",
            Some(schema_of::<RunEvent>),
            Reply::NoContent,
            true,
        ),
        route(
            Scope::Robot,
            "record_run_spans_http",
            HttpMethod::Post,
            "/run/spans",
            "Record model-loop span updates.",
            Some(schema_of::<RunSpansRequest>),
            Reply::NoContent,
            true,
        ),
        route(
            Scope::Robot,
            "get_live_run",
            HttpMethod::Get,
            "/run",
            "The model loop's live telemetry.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::LiveRun>),
            false,
        ),
        route(
            Scope::Robot,
            "get_recording_enabled",
            HttpMethod::Get,
            "/recording/enabled",
            "Whether the server can record.",
            None,
            Reply::Json(schema_of::<bool>),
            true,
        ),
        route(
            Scope::Robot,
            "get_room_access",
            HttpMethod::Get,
            "/media/access-token",
            "Watch-only LiveKit access to every camera in the room.",
            None,
            Reply::Json(schema_of::<RoomAccess>),
            false,
        ),
        route(
            Scope::Robot,
            "list_shared_cameras",
            HttpMethod::Get,
            "/media/shared-cameras",
            "List the current shared camera assignments without issuing LiveKit credentials.",
            None,
            Reply::Json(schema_of::<Vec<hebbian_contracts::CameraName>>),
            false,
        ),
        route(
            Scope::Robot,
            "list_local_preview_cameras",
            HttpMethod::Get,
            "/media/local-cameras",
            "List USB cameras available for local preview in local-only mode. Fetch frames from `/cameras/{name}`.",
            None,
            Reply::Json(schema_of::<Vec<CameraListing>>),
            false,
        ),
        route(
            Scope::Robot,
            "camera_publish_token",
            HttpMethod::Post,
            "/media/camera-publish-token",
            "Issue short-lived camera-only access to the control group’s room through local access or an authenticated gateway.",
            Some(schema_of::<CameraPublishRequest>),
            Reply::Json(schema_of::<RoomAccess>),
            true,
        ),
        route(
            Scope::Robot,
            "camera_invite",
            HttpMethod::Post,
            "/media/camera-invites",
            "Create an invite from a loopback connection to stream a browser camera as `<label>`. Returns 409 when `LIVEKIT_URL` is not a `wss://` address the browser can reach.",
            Some(schema_of::<CameraInviteRequest>),
            Reply::Json(schema_of::<CameraInvite>),
            true,
        ),
        route(
            Scope::Operator,
            "list_archived_traces",
            HttpMethod::Get,
            "/v1/trace-archives/{controller}",
            "List retained motor traces by archive scope, including retired controllers.",
            None,
            Reply::Json(schema_of::<Vec<TraceFile>>),
            false,
        ),
        route(
            Scope::Operator,
            "download_archived_trace",
            HttpMethod::Get,
            "/v1/trace-archives/{controller}/{trace}",
            "Download a retained motor trace as MCAP or legacy gzip-compressed JSONL.",
            None,
            Reply::File(&["application/mcap", "application/gzip"]),
            false,
        ),
        route(
            Scope::Operator,
            "list_controllers",
            HttpMethod::Get,
            "/v1/fleet/controllers",
            "List controllers and their runtime status.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::ControllerFleetStatus>),
            true,
        ),
        route(
            Scope::Operator,
            "get_controller",
            HttpMethod::Get,
            "/v1/fleet/controllers/{controller_id}",
            "Read a controller provisioning revision.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::ControllerProvisioningRevision>),
            true,
        ),
        route(
            Scope::Operator,
            "apply_controller",
            HttpMethod::Put,
            "/v1/fleet/controllers/{controller_id}",
            "Create with If-None-Match: * or replace with If-Match.",
            Some(schema_of::<hebbian_contracts::ControllerProvisioning>),
            Reply::Json(schema_of::<hebbian_contracts::ControllerProvisioningRevision>),
            false,
        ),
        route(
            Scope::Operator,
            "retire_controller",
            HttpMethod::Delete,
            "/v1/fleet/controllers/{controller_id}",
            "Retire the revision named by If-Match.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::ControllerProvisioningRevision>),
            false,
        ),
        route(
            Scope::Operator,
            "list_registered_cameras",
            HttpMethod::Get,
            "/v1/cameras",
            "The current revision of every registered camera.",
            None,
            Reply::Json(schema_of::<Vec<hebbian_contracts::CameraRevision>>),
            true,
        ),
        route(
            Scope::Operator,
            "create_registered_camera",
            HttpMethod::Post,
            "/v1/cameras",
            "Register a camera. The server assigns its ID.",
            Some(schema_of::<hebbian_contracts::CameraRecord>),
            Reply::Created(schema_of::<hebbian_contracts::CameraRevision>),
            true,
        ),
        route(
            Scope::Operator,
            "get_registered_camera",
            HttpMethod::Get,
            "/v1/cameras/{camera_id}",
            "A registered camera's current revision, with its revision as the `ETag`.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::CameraRevision>),
            true,
        ),
        route(
            Scope::Operator,
            "registered_camera_publish_token",
            HttpMethod::Post,
            "/v1/cameras/{camera_id}/publish-token",
            "Issue a publish-only grant for a standalone registered camera.",
            Some(schema_of::<CameraPublishRequest>),
            Reply::Json(schema_of::<RoomAccess>),
            true,
        ),
        route(
            Scope::Operator,
            "replace_registered_camera",
            HttpMethod::Put,
            "/v1/cameras/{camera_id}",
            "Replace a registered camera. Send its current ETag in If-Match.",
            Some(schema_of::<hebbian_contracts::CameraRecord>),
            Reply::Json(schema_of::<hebbian_contracts::CameraRevision>),
            false,
        ),
        route(
            Scope::Operator,
            "get_registered_camera_revision",
            HttpMethod::Get,
            "/v1/cameras/{camera_id}/revisions/{revision}",
            "One saved revision of a registered camera.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::CameraRevision>),
            true,
        ),
        route(
            Scope::Operator,
            "list_related_robots",
            HttpMethod::Get,
            "/v1/robot-records/{robot_id}/related",
            "Robots that share a board, a control group's USB controller or a registered camera with this robot, after corrections.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::RelatedRobots>),
            true,
        ),
        route(
            Scope::Operator,
            "list_robot_corrections",
            HttpMethod::Get,
            "/v1/robot-corrections",
            "Every correction, in the order recorded.",
            None,
            Reply::Json(schema_of::<Vec<hebbian_contracts::RecordedRobotCorrection>>),
            true,
        ),
        route(
            Scope::Operator,
            "record_robot_correction",
            HttpMethod::Post,
            "/v1/robot-corrections",
            "Append a statement that two robots are, or are not, the same setup.",
            Some(schema_of::<hebbian_contracts::RobotCorrectionRequest>),
            Reply::Created(schema_of::<hebbian_contracts::RecordedRobotCorrection>),
            true,
        ),
        route(
            Scope::Operator,
            "get_group_configuration",
            HttpMethod::Get,
            "/v1/controllers/{controller_id}/configuration",
            "Read the immutable desired configuration and its strong entity tag.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::DesiredConfiguration>),
            false,
        ),
        route(
            Scope::Operator,
            "apply_group_configuration",
            HttpMethod::Put,
            "/v1/controllers/{controller_id}/configuration",
            "Commit an approved configuration to an idle group. Read status before retrying.",
            Some(schema_of::<hebbian_contracts::GroupConfiguration>),
            Reply::Json(schema_of::<hebbian_contracts::DesiredConfiguration>),
            false,
        ),
        route(
            Scope::Operator,
            "get_group_configuration_status",
            HttpMethod::Get,
            "/v1/controllers/{controller_id}/configuration/status",
            "Collect authorized bindings, applied revision, feedback ages and camera availability.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::ConfigurationStatus>),
            false,
        ),
        route(
            Scope::Operator,
            "verify_group_configuration",
            HttpMethod::Post,
            "/v1/controllers/{controller_id}/configuration/verify",
            "Advance the baseline if the approved revision has fresh independent evidence.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::ConfigurationRevision>),
            false,
        ),
        route(
            Scope::Operator,
            "reserve_group_maintenance",
            HttpMethod::Post,
            "/v1/controllers/{controller_id}/configuration/maintenance",
            "Reserve an idle group for a bounded operator change.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::MaintenanceReservation>),
            false,
        ),
        route(
            Scope::Operator,
            "reserve_controller_update",
            HttpMethod::Post,
            "/v1/controllers/{controller_id}/configuration/maintenance/controller-update",
            "Reserve a settled group to replace its controller while the motor runtime stays active. Configuration writes are forbidden.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::MaintenanceReservation>),
            false,
        ),
        route(
            Scope::Operator,
            "release_group_maintenance",
            HttpMethod::Delete,
            "/v1/controllers/{controller_id}/configuration/maintenance",
            "Release a maintenance reservation. Admission still requires a live assignment.",
            None,
            Reply::NoContent,
            false,
        ),
        route(
            Scope::Robot,
            "get_controller_group",
            HttpMethod::Get,
            "/controller",
            "The availability and guard reports for one controller group.",
            None,
            Reply::Json(schema_of::<ControllerStatus>),
            false,
        ),
        route(
            Scope::Operator,
            "issue_controller_pairing_code",
            HttpMethod::Post,
            "/v1/controllers/{controller_id}/pairing-code",
            "Issue a one-time pairing code with the configured group's bearer credential. A new code replaces the pending code and expires after 15 minutes.",
            None,
            Reply::Json(schema_of::<ControllerPairingCode>),
            false,
        ),
        route(
            Scope::Robot,
            "get_media_status",
            HttpMethod::Get,
            "/media/status",
            "The media service and the current state of each configured camera.",
            None,
            Reply::Json(schema_of::<MediaStatusReport>),
            false,
        ),
        route(
            Scope::Robot,
            "get_session",
            HttpMethod::Get,
            "/session",
            "The robot's active or most recent session since the server started.",
            None,
            Reply::Json(schema_of::<Option<hebbian_contracts::RobotSession>>),
            true,
        ),
        route(
            Scope::Robot,
            "connect_to_robot_http",
            HttpMethod::Post,
            "/session/connect",
            "Connect a client, starting a session and its recording if none is active. Open the connection's live stream within 30 seconds to stay connected.",
            Some(schema_of::<hebbian_contracts::ConnectRequest>),
            Reply::Json(schema_of::<hebbian_contracts::SessionConnection>),
            true,
        ),
        route(
            Scope::Robot,
            "stream_connection",
            HttpMethod::Get,
            "/session/connections/{connection_id}/live",
            "Stay connected while this stream is open. It sends the session on connection and after each change. It ends after a minute: open it again within 30 seconds to stay connected. Status 410 means the client was disconnected.",
            None,
            Reply::File(&["text/event-stream"]),
            false,
        ),
        route(
            Scope::Robot,
            "disconnect_from_robot_http",
            HttpMethod::Post,
            "/session/disconnect",
            "Disconnect one client. The session ends when the last client disconnects.",
            Some(schema_of::<hebbian_contracts::DisconnectRequest>),
            Reply::Json(schema_of::<Option<hebbian_contracts::RobotSession>>),
            true,
        ),
        route(
            Scope::Robot,
            "end_session",
            HttpMethod::Post,
            "/session/end",
            "Disconnect every client and end the session once accepted work finishes.",
            Some(schema_of::<hebbian_contracts::EndSessionRequest>),
            Reply::Json(schema_of::<Option<hebbian_contracts::RobotSession>>),
            true,
        ),
        route(
            Scope::Robot,
            "search_sessions",
            HttpMethod::Post,
            "/session/search",
            "List saved sessions in a time range, newest first.",
            Some(schema_of::<hebbian_contracts::SessionQuery>),
            Reply::Json(schema_of::<hebbian_contracts::SessionMatches>),
            true,
        ),
        route(
            Scope::Robot,
            "recording_status",
            HttpMethod::Get,
            "/recording/status",
            "Whether the server is recording.",
            None,
            Reply::Json(schema_of::<RecordingStatus>),
            true,
        ),
        route(
            Scope::Robot,
            "list_recordings",
            HttpMethod::Get,
            "/recordings",
            "The recordings on disk.",
            None,
            Reply::Json(schema_of::<Recordings>),
            false,
        ),
        route(
            Scope::Robot,
            "get_recording_file",
            HttpMethod::Get,
            "/recordings/{*path}",
            "A file of a recording.",
            None,
            Reply::File(&["application/octet-stream"]),
            false,
        ),
        route(
            Scope::Robot,
            "delete_recording",
            HttpMethod::Delete,
            "/recordings/{*path}",
            "Delete a recording.",
            None,
            Reply::NoContent,
            false,
        ),
        route(
            Scope::Robot,
            "list_cameras",
            HttpMethod::Get,
            "/cameras",
            "The cameras the media service knows.",
            None,
            Reply::Json(schema_of::<Vec<CameraListing>>),
            true,
        ),
        route(
            Scope::Robot,
            "get_camera",
            HttpMethod::Get,
            "/cameras/{name}",
            "The newest JPEG frame from a camera, with `X-Captured-At-Unix-Ns` when known.",
            None,
            Reply::File(&["image/jpeg"]),
            true,
        ),
    ]
}

// WHY: A camera edit names the revision it replaces, so readers learn the
// revision from `ETag` and writers send it back in `If-Match`.
fn record_revision_headers(operation: &mut Value, responses: &mut Value) {
    let operation_id = operation["operationId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if !matches!(
        operation_id.as_str(),
        "get_controller"
            | "apply_controller"
            | "retire_controller"
            | "get_registered_camera"
            | "create_registered_camera"
            | "replace_registered_camera"
    ) {
        return;
    }
    let etag = json!({"ETag": {
        "description": "The quoted revision to use in `If-Match`.",
        "schema": {"type": "string"},
    }});
    for status in ["200", "201"] {
        if let Some(success) = responses.get_mut(status) {
            success["headers"] = etag.clone();
        }
    }
    if operation_id == "apply_controller" {
        responses["201"] = responses["200"].clone();
        if let Some(parameters) = operation["parameters"].as_array_mut() {
            parameters.push(json!({
                "name": "If-None-Match", "in": "header", "required": false,
                "schema": {"type": "string", "enum": ["*"]},
                "description": "Create a controller only if the ID is unused."
            }));
        }
    }
    if matches!(
        operation_id.as_str(),
        "replace_registered_camera" | "apply_controller" | "retire_controller"
    ) {
        let if_match = json!({
            "name": "If-Match", "in": "header", "required": operation_id != "apply_controller", "schema": {"type": "string"},
            "description": "The quoted revision required to change an existing record."
        });
        match operation["parameters"].as_array_mut() {
            Some(parameters) => parameters.push(if_match),
            None => operation["parameters"] = json!([if_match]),
        }
    }
}

fn management_contract(operation: &mut Value, responses: &mut Value, method: &str) {
    operation["security"] = if matches!(
        operation["operationId"].as_str(),
        Some("apply_group_configuration" | "verify_group_configuration")
    ) {
        json!([{"management": []}, {"management": [], "operatorProof": []}])
    } else {
        json!([{"management": []}])
    };
    let reserve = matches!(
        operation["operationId"].as_str(),
        Some("reserve_group_maintenance" | "reserve_controller_update")
    );
    let status = operation["operationId"] == "get_group_configuration_status";
    let controller_update = operation["operationId"] == "reserve_controller_update";
    if let Some(parameters) = operation["parameters"].as_array_mut() {
        if method != "get" {
            parameters.push(json!({
                "name": "If-Match", "in": "header", "required": true,
                "schema": {"type": "string", "example": "\"7\""},
                "description": "Strong entity tag for the reviewed configuration revision."
            }));
        }
        if status || (method != "get" && !reserve) {
            parameters.push(json!({
                "name": "X-Rua-Maintenance", "in": "header", "required": method == "delete",
                "schema": {"type": "string", "format": "uuid"},
                "description": "Owner token, required for writes during maintenance. On status reads, reject an expired or replaced reservation."
            }));
        }
        if status || controller_update {
            parameters.push(json!({
                "name": "X-Rua-Motor-Attachment", "in": "header", "required": controller_update,
                "schema": {"type": "string", "format": "uuid"},
                "description": "Server attachment receipt read independently from the motor host's locked motor.lock file. On status reads, reject a stale or unrelated attachment."
            }));
        }
        if method == "put" {
            parameters.push(json!({
                "name": "X-RUA-Confirm-Cameras", "in": "header", "required": false,
                "description": "Required when changing the camera mapping.",
                "schema": {"type": "boolean"}
            }));
        }
    }
    if matches!(
        operation["operationId"].as_str(),
        Some("get_group_configuration" | "apply_group_configuration")
    ) {
        responses["200"]["headers"] = json!({
            "ETag": {"description": "Strong tag for the desired revision.", "schema": {"type": "string"}}
        });
    }
    responses["default"] = json!({
        "description": "Request refused. Refresh observations before retrying a stale change.",
        "content": {"application/problem+json": {"schema": {
            "type": "object",
            "properties": {"type": {"type": "string"}, "title": {"type": "string"},
                "status": {"type": "integer"}, "detail": {"type": "string"}},
            "required": ["status", "detail"]
        }}}
    });
}

fn path_parameters(path: &str) -> Vec<Value> {
    path.split('/')
        .filter_map(|segment| segment.strip_circumfix('{', '}'))
        .map(|name| {
            let schema = if path.ends_with("/cameras/{name}") {
                json!({"type": "string", "pattern": hebbian_contracts::SnapshotName::PATTERN})
            } else {
                json!({"type":"string"})
            };
            json!({"name": name, "in": "path", "required": true, "schema": schema})
        })
        .collect()
}

fn response(reply: &Reply, generator: &mut SchemaGenerator) -> Value {
    match reply {
        Reply::Json(schema) => {
            json!({"200": {"description": "OK", "content": {"application/json": {"schema": schema(generator)}}}})
        }
        Reply::Created(schema) => {
            json!({"201": {"description": "Created", "content": {"application/json": {"schema": schema(generator)}}}})
        }
        Reply::File(media_types) => {
            let content: Map<String, Value> = media_types
                .iter()
                .map(|media_type| {
                    (
                        (*media_type).to_owned(),
                        json!({"schema": {"type": "string", "format": "binary"}}),
                    )
                })
                .collect();
            json!({"200": {"description": "OK", "content": content}})
        }
        Reply::NoContent => json!({"204": {"description": "No content"}}),
    }
}

#[must_use]
pub fn openapi_json(server_version: &str) -> String {
    let settings = SchemaSettings::draft2020_12()
        .with(|settings| settings.definitions_path = "/components/schemas".into())
        // CONSTRAINT: Kubb reads tagged reference fields through allOf.
        .with_transform(RemoveRefSiblings::default());
    let mut generator = settings.clone().into_generator();
    let routes = routes();
    // WHY: SDK motion helpers turn these inputs into HTTP job submissions.
    let _ = generator.subschema_for::<hebbian_contracts::RobotCommand>();
    let _ = generator.subschema_for::<hebbian_contracts::MoveControlGroupsCommand>();
    let _ = generator.subschema_for::<hebbian_contracts::Job>();
    for request in routes.iter().filter_map(|route| route.request) {
        request(&mut generator);
    }
    let request_schemas: std::collections::BTreeSet<_> =
        generator.definitions().keys().cloned().collect();

    // WHY: These shared message types also drive SDK convenience APIs and SSE parsing.
    let _ = generator.subschema_for::<ServerMessage>();
    let _ = generator.subschema_for::<hebbian_contracts::CommandOutcome>();
    let paths = operation_paths(routes, &mut generator);
    let mut serialized = settings.for_serialize().into_generator();
    let _ = serialized.subschema_for::<ServerMessage>();
    let _ = serialized.subschema_for::<JobRun>();
    let _ = serialized.subschema_for::<RobotState>();
    let _ = serialized.subschema_for::<CommandRecord>();
    let _ = serialized.subschema_for::<LiveRun>();
    let mut schemas = generator.take_definitions(true);
    // CONSTRAINT: Serialization describes fields that are always emitted, including explicit nulls.
    let serialized_schemas = serialized
        .take_definitions(true)
        .into_iter()
        .filter(|(name, _)| schemas.contains_key(name) && !request_schemas.contains(name))
        .collect::<Vec<_>>();
    schemas.extend(serialized_schemas);
    let document = json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Hebbian robot-use server",
            "version": server_version,
            "description": "Generated by `hebbian-rua-server schema --openapi`.",
        },
        "paths": paths,
        "components": {
            "schemas": Value::Object(schemas),
            "securitySchemes": {
                "management": {"type": "http", "scheme": "bearer", "description": "Operator bearer credential. Sufficient for local storage or an authenticated gateway."},
                "operatorProof": {
                    "type": "apiKey", "in": "header", "name": "X-Rua-Operator-Proof",
                    "description": "Required alongside the bearer at a PostgreSQL origin for apply and verify. The authority validates this single-use proof for the operator, group, operation and revision."
                }
            },
        },
    });
    #[expect(
        clippy::expect_used,
        reason = "The document is a serde_json Value, which cannot fail JSON serialization."
    )]
    let mut text = serde_json::to_string_pretty(&document).expect("a document serializes");
    text.push('\n');
    text
}

fn public_path(route: &Route) -> String {
    let path = route.path.replace("{*", "{");
    if route.scope == Scope::Robot {
        format!("{ROBOT_PREFIX}{path}")
    } else {
        path
    }
}

fn operation_paths(routes: Vec<Route>, generator: &mut SchemaGenerator) -> Map<String, Value> {
    let mut paths: Map<String, Value> = Map::new();
    for route in routes {
        let path = public_path(&route);
        let mut operation = json!({
            "operationId": route.operation,
            "summary": route.summary,
            "x-sdk": route.sdk,
            "x-rua-scope": route.scope.label(),
        });
        let mut parameters = path_parameters(&path);
        if route.operation == "list_related_robots" {
            parameters.push(json!({
                "name": "raw", "in": "query", "required": false, "schema": {"type": "string"},
                "description": "Send `true` to ignore corrections and relate robots by shared parts only."
            }));
        }
        if route.operation == "list_session_recordings" {
            parameters.push(json!({
                "name": "before_unix_nano", "in": "query", "required": false,
                "schema": generator.subschema_for::<hebbian_contracts::UnixNanos>(),
                "description": "List recordings of sessions that started before this time."
            }));
        }
        if route.operation == "download_linked_recording" {
            parameters.push(json!({
                "name": "filename", "in": "query", "required": false, "schema": {"type": "string"},
                "description": "Name for the downloaded file, ending in `.mcap`."
            }));
        }
        if matches!(
            route.operation,
            "submit_command_http" | "submit_job_run_http" | "send_job_input_http"
        ) {
            parameters.push(json!({
                "name": "x-rua-connection", "in": "header", "required": false, "schema": {"type": "string", "format": "uuid"},
                "description": "The connection ID from `POST /session/connect`. Enabling, motion and jobs require it."
            }));
        }
        if !parameters.is_empty() {
            operation["parameters"] = Value::Array(parameters);
        }
        if let Some(request) = route.request {
            operation["requestBody"] = json!({
                "required": true,
                "content": {"application/json": {"schema": request(generator)}},
            });
        }
        let mut responses = response(&route.reply, generator);
        responses["default"] = json!({
            "description": "An error: {\"detail\": ...}",
            "content": {"application/json": {"schema": {
                "type": "object",
                "properties": {"detail": {"type": "string"}},
                "required": ["detail"],
            }}},
        });
        if path.starts_with("/v1/controllers/{controller_id}/configuration") {
            management_contract(&mut operation, &mut responses, route.method.openapi_key());
        } else if route.scope == Scope::Operator
            // WHY: A pairing code is issued with the group's own controller
            // credential, not the management token.
            && route.operation != "issue_controller_pairing_code"
        {
            operation["security"] = json!([{"management": []}]);
        }
        record_revision_headers(&mut operation, &mut responses);
        operation["responses"] = responses;
        paths.entry(path).or_insert_with(|| json!({}))[route.method.openapi_key()] = operation;
    }
    paths
}
