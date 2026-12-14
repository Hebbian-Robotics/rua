use hebbian_contracts::{
    ArmDescriptor, AssignWorkspaceArmRequest, AssignWorkspaceArmResponse, CameraListing,
    CameraPublishRequest, CommandAnswer, CommandRecord, CommandSubmissionRequest,
    CompilationOutcome, CompiledJob, ControllerDescriptor, ControllerPairingCode, ControllerStatus,
    CreateWorkspaceRequest, CreateWorkspaceResponse, Job, JobCameraHistory, JobRun, LiveRun,
    MediaStatusReport, ObservationAnswer, ObservationRequest, OperationCompletion, OperationStatus,
    PhoneInvite, PhoneInviteRequest, PosePreviewBatchRequest, PosePreviewBatchResponse,
    ReconnectRequest, RecordingStatus, Recordings, RobotState, RoomAccess, RunEvent,
    RunSpansRequest, ServerCapabilities, ServerInstance, ServerMessage, ServerVersion,
    SimPlantContract, SubmitJobRunRequest, TraceFile, WorkspaceArmAssignments,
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

struct Route {
    operation: &'static str,
    method: &'static str,
    path: &'static str,
    summary: &'static str,
    request: Option<SchemaOf>,
    reply: Reply,
    sdk: bool,
}

const fn route(
    operation: &'static str,
    method: &'static str,
    path: &'static str,
    summary: &'static str,
    request: Option<SchemaOf>,
    reply: Reply,
    sdk: bool,
) -> Route {
    Route {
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
            "preview_poses",
            "post",
            "/pose_previews",
            "Preview independent pose candidates for one arm in input order.",
            Some(schema_of::<PosePreviewBatchRequest>),
            Reply::Json(schema_of::<PosePreviewBatchResponse>),
            true,
        ),
        route(
            "stream_events",
            "get",
            "/events",
            "Stream server events with resumable event IDs.",
            None,
            Reply::File(&["text/event-stream"]),
            false,
        ),
        route(
            "get_server_instance",
            "get",
            "/instance",
            "Identify the current server process.",
            None,
            Reply::Json(schema_of::<ServerInstance>),
            true,
        ),
        route(
            "get_health",
            "get",
            "/health",
            "Answers while the process runs.",
            None,
            Reply::Json(schema_of::<std::collections::BTreeMap<String, String>>),
            false,
        ),
        route(
            "get_server_version",
            "get",
            "/version",
            "Return the running server's package version and source revision.",
            None,
            Reply::Json(schema_of::<ServerVersion>),
            true,
        ),
        route(
            "get_server_capabilities",
            "get",
            "/capabilities",
            "Report configured optional features for this server or controller.",
            None,
            Reply::Json(schema_of::<ServerCapabilities>),
            true,
        ),
        route(
            "list_traces",
            "get",
            "/traces",
            "The controller's trace files, newest first.",
            None,
            Reply::Json(schema_of::<Vec<TraceFile>>),
            true,
        ),
        route(
            "get_trace_file",
            "get",
            "/traces/{id}",
            "Download a trace by its listed ID as gzip-compressed bytes.",
            None,
            Reply::File(&["application/gzip"]),
            true,
        ),
        route(
            "get_robot_model_asset",
            "get",
            "/model/{arm}/{asset}",
            "The configured arm's URDF as robot.urdf, or a referenced mesh (asset may contain slashes).",
            None,
            Reply::File(&["application/xml", "application/octet-stream"]),
            false,
        ),
        route(
            "list_account_tokens",
            "get",
            "/v1/account/api-tokens",
            "List active API tokens owned by the signed-in account. Requires an account session.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::AccountTokens>),
            true,
        ),
        route(
            "create_account_token",
            "post",
            "/v1/account/api-tokens",
            "Issue an account API token. Requires an account session. Save the secret when it is returned.",
            Some(schema_of::<hebbian_contracts::CreateAccountTokenRequest>),
            Reply::Created(schema_of::<hebbian_contracts::CreatedAccountToken>),
            true,
        ),
        route(
            "revoke_account_token",
            "delete",
            "/v1/account/api-tokens/{token_id}",
            "Revoke an account API token. Requires an account session.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::RevokeAccountTokenResponse>),
            true,
        ),
        route(
            "list_workspaces",
            "get",
            "/v1/workspaces",
            "List the workspaces accessible to the current operator.",
            None,
            Reply::Json(schema_of::<WorkspaceMemberships>),
            true,
        ),
        route(
            "create_workspace",
            "post",
            "/v1/workspaces",
            "Create a workspace.",
            Some(schema_of::<CreateWorkspaceRequest>),
            Reply::Created(schema_of::<CreateWorkspaceResponse>),
            false,
        ),
        route(
            "update_workspace_member",
            "post",
            "/v1/workspaces/{workspace_id}/members",
            "Grant, change or remove an account's workspace membership.",
            Some(schema_of::<hebbian_contracts::UpdateWorkspaceMemberRequest>),
            Reply::NoContent,
            false,
        ),
        route(
            "list_arm_assignments",
            "get",
            "/v1/arm-assignments",
            "List arms and their workspace assignments.",
            None,
            Reply::Json(schema_of::<WorkspaceArmAssignments>),
            true,
        ),
        route(
            "list_workspace_robots",
            "get",
            "/v1/workspaces/{workspace_id}/robots",
            "List the workspace's coordinated robots, capabilities, feedback and reservations.",
            None,
            Reply::Json(schema_of::<Vec<hebbian_contracts::WorkspaceRobot>>),
            true,
        ),
        route(
            "set_robot_alias",
            "post",
            "/v1/workspaces/{workspace_id}/robots/{robot_id}/alias",
            "Set a personal alias within the workspace.",
            Some(schema_of::<hebbian_contracts::SetRobotAliasRequest>),
            Reply::Json(schema_of::<hebbian_contracts::RobotAlias>),
            true,
        ),
        route(
            "assign_workspace_arm",
            "post",
            "/v1/workspaces/{workspace_id}/arms",
            "Move an arm to a workspace.",
            Some(schema_of::<AssignWorkspaceArmRequest>),
            Reply::Json(schema_of::<AssignWorkspaceArmResponse>),
            false,
        ),
        route(
            "list_arms",
            "get",
            "/v1/arms",
            "List configured arms and their owning controllers.",
            None,
            Reply::Json(schema_of::<Vec<ArmDescriptor>>),
            true,
        ),
        route(
            "get_arm_state",
            "get",
            "/v1/arms/{arm_id}/state",
            "Read live state for a single arm.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::ArmState>),
            true,
        ),
        route(
            "list_controllers",
            "get",
            "/v1/controllers",
            "List configured controllers and their arm membership.",
            None,
            Reply::Json(schema_of::<Vec<ControllerDescriptor>>),
            true,
        ),
        route(
            "get_state",
            "get",
            "/state",
            "The whole server.",
            None,
            Reply::Json(schema_of::<RobotState>),
            true,
        ),
        route(
            "describe_robot",
            "get",
            "/robot",
            "Describe configured arms, supported motions, grippers, and cameras.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::RobotDescription>),
            true,
        ),
        route(
            "compile_job",
            "post",
            "/jobs/compile",
            "Compile a job without acquiring control or moving hardware.",
            Some(schema_of::<Job>),
            Reply::Json(schema_of::<CompilationOutcome>),
            true,
        ),
        route(
            "import_compiled_job",
            "post",
            "/jobs/compiled/import",
            "Load an exported compilation by recompiling its source against this server.",
            Some(schema_of::<CompiledJob>),
            Reply::Json(schema_of::<CompilationOutcome>),
            true,
        ),
        route(
            "inspect_compiled_job",
            "get",
            "/jobs/compiled/{id}",
            "Inspect a retained server-owned compilation.",
            None,
            Reply::Json(schema_of::<CompiledJob>),
            true,
        ),
        route(
            "submit_job_run_http",
            "post",
            "/job-runs",
            "Submit a source, compiled, or continuation program.",
            Some(schema_of::<SubmitJobRunRequest>),
            Reply::Json(schema_of::<String>),
            true,
        ),
        route(
            "cancel_job_run_http",
            "post",
            "/job-runs/{id}/cancel",
            "Cancel a job.",
            None,
            Reply::NoContent,
            true,
        ),
        route(
            "get_latest_job_run",
            "get",
            "/job-runs/latest",
            "The newest job, if any.",
            None,
            Reply::Json(schema_of::<Option<JobRun>>),
            false,
        ),
        route(
            "inspect_run",
            "get",
            "/job-runs/{id}",
            "A running or recently finished job by identifier.",
            None,
            Reply::Json(schema_of::<JobRun>),
            true,
        ),
        route(
            "record_agent_history_event_http",
            "post",
            "/history/events",
            "Record an agent history event idempotently.",
            Some(schema_of::<hebbian_contracts::AgentHistoryEvent>),
            Reply::Json(schema_of::<hebbian_contracts::AgentHistoryEventReceipt>),
            true,
        ),
        route(
            "search_history",
            "post",
            "/history/search",
            "Search saved tasks and job runs by text, task, model, operator, or failure.",
            Some(schema_of::<hebbian_contracts::HistoryQuery>),
            Reply::Json(schema_of::<hebbian_contracts::HistoryMatches>),
            true,
        ),
        route(
            "stream_history_changes",
            "get",
            "/history/changes",
            "Stream a history refresh notice on connection and after durable changes.",
            None,
            Reply::File(&["text/event-stream"]),
            false,
        ),
        route(
            "read_task_history_events",
            "get",
            "/history/tasks/{id}/events/{after}",
            "Read a page of durable agent events for a task. Start at cursor 0.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::AgentHistoryPage>),
            true,
        ),
        route(
            "inspect_execution_trace",
            "get",
            "/job-runs/{id}/trace",
            "Inspect a saved job submission, compilation, outcome, and recording references.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::ExecutionTrace>),
            true,
        ),
        route(
            "wait_job_run_completion",
            "get",
            "/job-runs/{id}/completion",
            "Wait for one retained execution to finish. Returns null if still running after twenty seconds.",
            None,
            Reply::Json(schema_of::<Option<JobRun>>),
            true,
        ),
        route(
            "get_job_camera_history",
            "get",
            "/job-runs/{id}/images",
            "Read the server's retained camera images for one execution.",
            None,
            Reply::Json(schema_of::<Option<JobCameraHistory>>),
            true,
        ),
        route(
            "submit_command_http",
            "post",
            "/commands",
            "Submit an individual arm command.",
            Some(schema_of::<CommandSubmissionRequest>),
            Reply::Json(schema_of::<CommandAnswer>),
            true,
        ),
        route(
            "capture_observation_http",
            "post",
            "/observations",
            "Capture selected arm state and camera frames under the same observation revisions.",
            Some(schema_of::<ObservationRequest>),
            Reply::Json(schema_of::<ObservationAnswer>),
            true,
        ),
        route(
            "get_operation",
            "get",
            "/operations/{id}",
            "The retained status and outcomes of an operation.",
            None,
            Reply::Json(schema_of::<OperationStatus>),
            true,
        ),
        route(
            "wait_operation_http",
            "post",
            "/operations/{id}/completion",
            "Wait for a terminal operation and the event sequence of its reflected arm state. Returns null if still waiting.",
            Some(schema_of::<ServerInstance>),
            Reply::Json(schema_of::<Option<OperationCompletion>>),
            true,
        ),
        route(
            "record_run_event_http",
            "post",
            "/run/events",
            "Record a model-loop event.",
            Some(schema_of::<RunEvent>),
            Reply::NoContent,
            true,
        ),
        route(
            "record_run_spans_http",
            "post",
            "/run/spans",
            "Record model-loop span updates.",
            Some(schema_of::<RunSpansRequest>),
            Reply::NoContent,
            true,
        ),
        route(
            "get_live_run",
            "get",
            "/run",
            "The model loop's live telemetry.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::LiveRun>),
            false,
        ),
        route(
            "get_recording_enabled",
            "get",
            "/recording/enabled",
            "Whether the server can record.",
            None,
            Reply::Json(schema_of::<bool>),
            true,
        ),
        route(
            "get_room_access",
            "get",
            "/media/access-token",
            "Watch-only LiveKit access to every camera in the room.",
            None,
            Reply::Json(schema_of::<RoomAccess>),
            false,
        ),
        route(
            "list_shared_cameras",
            "get",
            "/media/shared-cameras",
            "List the current shared camera assignments without issuing LiveKit credentials.",
            None,
            Reply::Json(schema_of::<Vec<hebbian_contracts::CameraName>>),
            false,
        ),
        route(
            "list_local_preview_cameras",
            "get",
            "/media/local-cameras",
            "List USB cameras available for local preview in local-only mode. Fetch frames from `/cameras/{name}`.",
            None,
            Reply::Json(schema_of::<Vec<CameraListing>>),
            false,
        ),
        route(
            "camera_publish_token",
            "post",
            "/media/camera-publish-token",
            "Issue short-lived camera-only access to the arm’s room through local access or an authenticated gateway.",
            Some(schema_of::<CameraPublishRequest>),
            Reply::Json(schema_of::<RoomAccess>),
            true,
        ),
        route(
            "phone_invite",
            "post",
            "/media/phone-invites",
            "Create an invite from a loopback connection to stream a phone as camera `phone_<label>`. Returns 409 when `LIVEKIT_URL` is not a `wss://` address a phone can reach.",
            Some(schema_of::<PhoneInviteRequest>),
            Reply::Json(schema_of::<PhoneInvite>),
            true,
        ),
        route(
            "list_controller_groups",
            "get",
            "/controllers",
            "List controller groups and their current availability and guard reports.",
            None,
            Reply::Json(schema_of::<std::collections::BTreeMap<String, ControllerStatus>>),
            false,
        ),
        route(
            "list_archived_traces",
            "get",
            "/v1/trace-archives/{controller}",
            "List retained motor traces by archive scope, including retired controllers.",
            None,
            Reply::Json(schema_of::<Vec<TraceFile>>),
            false,
        ),
        route(
            "download_archived_trace",
            "get",
            "/v1/trace-archives/{controller}/{trace}",
            "Download a retained motor trace as gzip-compressed bytes.",
            None,
            Reply::File(&["application/gzip"]),
            false,
        ),
        route(
            "get_group_configuration",
            "get",
            "/v1/controllers/{controller_id}/configuration",
            "Read the immutable desired configuration and its strong entity tag.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::DesiredConfiguration>),
            false,
        ),
        route(
            "apply_group_configuration",
            "put",
            "/v1/controllers/{controller_id}/configuration",
            "Commit an approved configuration to an idle group. Read status before retrying.",
            Some(schema_of::<hebbian_contracts::GroupConfiguration>),
            Reply::Json(schema_of::<hebbian_contracts::DesiredConfiguration>),
            false,
        ),
        route(
            "get_group_configuration_status",
            "get",
            "/v1/controllers/{controller_id}/configuration/status",
            "Collect authorized bindings, applied revision, feedback ages and camera availability.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::ConfigurationStatus>),
            false,
        ),
        route(
            "verify_group_configuration",
            "post",
            "/v1/controllers/{controller_id}/configuration/verify",
            "Advance the baseline if the approved revision has fresh independent evidence.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::ConfigurationRevision>),
            false,
        ),
        route(
            "reserve_group_maintenance",
            "post",
            "/v1/controllers/{controller_id}/configuration/maintenance",
            "Reserve an idle group for a bounded operator change.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::MaintenanceReservation>),
            false,
        ),
        route(
            "reserve_controller_update",
            "post",
            "/v1/controllers/{controller_id}/configuration/maintenance/controller-update",
            "Reserve a settled group to replace its controller while the motor runtime stays active. Configuration writes are forbidden.",
            None,
            Reply::Json(schema_of::<hebbian_contracts::MaintenanceReservation>),
            false,
        ),
        route(
            "release_group_maintenance",
            "delete",
            "/v1/controllers/{controller_id}/configuration/maintenance",
            "Release a maintenance reservation. Admission still requires a live assignment.",
            None,
            Reply::NoContent,
            false,
        ),
        route(
            "get_controller_group",
            "get",
            "/controllers/{group}",
            "The availability and guard reports for one controller group.",
            None,
            Reply::Json(schema_of::<ControllerStatus>),
            false,
        ),
        route(
            "issue_controller_pairing_code",
            "post",
            "/controllers/{group}/pairing-code",
            "Issue a one-time pairing code with the configured group's bearer credential. A new code replaces the pending code and expires after 15 minutes.",
            None,
            Reply::Json(schema_of::<ControllerPairingCode>),
            false,
        ),
        route(
            "reconnect_controller_group",
            "post",
            "/controllers/{group}/reconnect",
            "Reconnect one locally supervised controller after the operator supports its arms.",
            Some(schema_of::<ReconnectRequest>),
            Reply::Json(schema_of::<ControllerStatus>),
            false,
        ),
        route(
            "get_media_status",
            "get",
            "/media/status",
            "The media service and the current state of each configured camera.",
            None,
            Reply::Json(schema_of::<MediaStatusReport>),
            false,
        ),
        route(
            "start_recording",
            "post",
            "/recording/start",
            "Start recording and return the recording's name.",
            None,
            Reply::Json(schema_of::<String>),
            true,
        ),
        route(
            "ensure_recording",
            "post",
            "/recording/ensure",
            "Start or join a recording and return its name. Refuse while a recording is stopping.",
            None,
            Reply::Json(schema_of::<String>),
            true,
        ),
        route(
            "recording_status",
            "get",
            "/recording/status",
            "Whether the server is recording.",
            None,
            Reply::Json(schema_of::<RecordingStatus>),
            true,
        ),
        route(
            "stop_recording",
            "post",
            "/recording/stop",
            "Stop the active recording and wait for local finalization. A mismatched name has no effect.",
            None,
            Reply::Json(schema_of::<()>),
            true,
        ),
        route(
            "list_recordings",
            "get",
            "/recordings",
            "The recordings on disk.",
            None,
            Reply::Json(schema_of::<Recordings>),
            false,
        ),
        route(
            "get_recording_file",
            "get",
            "/recordings/{path}",
            "A file of a recording.",
            None,
            Reply::File(&["application/octet-stream"]),
            false,
        ),
        route(
            "delete_recording",
            "delete",
            "/recordings/{path}",
            "Delete a recording.",
            None,
            Reply::NoContent,
            false,
        ),
        route(
            "list_cameras",
            "get",
            "/cameras",
            "The cameras the media service knows.",
            None,
            Reply::Json(schema_of::<Vec<CameraListing>>),
            true,
        ),
        route(
            "get_camera",
            "get",
            "/cameras/{name}",
            "The newest JPEG frame from a camera, with `X-Captured-At-Unix-Ns` when known.",
            None,
            Reply::File(&["image/jpeg"]),
            true,
        ),
    ]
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
            for (name, description) in [
                (
                    "X-RUA-Confirm-Layout",
                    "Required when changing arms, mounts or host, and when returning from parking.",
                ),
                (
                    "X-RUA-Confirm-Cameras",
                    "Required when changing the camera mapping.",
                ),
            ] {
                parameters.push(json!({
                    "name": name, "in": "header", "required": false, "description": description,
                    "schema": {"type": "boolean"}
                }));
            }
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
            let schema = if path == "/cameras/{name}" {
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
    let _ = generator.subschema_for::<hebbian_contracts::MoveArmsCommand>();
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

fn operation_paths(routes: Vec<Route>, generator: &mut SchemaGenerator) -> Map<String, Value> {
    let mut paths: Map<String, Value> = Map::new();
    for route in routes {
        let mut operation = json!({
            "operationId": route.operation,
            "summary": route.summary,
            "x-sdk": route.sdk,
            "x-server": "server",
        });
        let mut parameters = path_parameters(route.path);
        if route.operation == "stop_recording" {
            parameters.push(json!({
                "name": "name", "in": "query", "required": false, "schema": {"type": "string"},
                "description": "Stop only this recording. A different active recording continues."
            }));
        }
        if !parameters.is_empty() {
            operation["parameters"] = Value::Array(parameters.clone());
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
        if route
            .path
            .starts_with("/v1/controllers/{controller_id}/configuration")
        {
            management_contract(&mut operation, &mut responses, route.method);
        }
        if route.path.starts_with("/v1/trace-archives/") {
            operation["security"] = json!([{"management": []}]);
        }
        if route.path.starts_with("/v1/trace-archives/") {
            operation["security"] = json!([{"management": []}]);
        }
        operation["responses"] = responses;
        if !route.path.starts_with("/v1/") && route.path != "/controllers/{group}/pairing-code" {
            let mut scoped_operation = operation.clone();
            scoped_operation["operationId"] = json!(format!("controller_{}", route.operation));
            // WHY: A controller-scoped SDK client uses the same methods with a scoped base URL.
            scoped_operation["x-sdk"] = json!(false);
            let mut scoped_parameters = path_parameters("/{controller_id}");
            scoped_parameters.extend(parameters);
            scoped_operation["parameters"] = Value::Array(scoped_parameters);
            paths
                .entry(format!("/v1/controllers/{{controller_id}}{}", route.path))
                .or_insert_with(|| json!({}))[route.method] = scoped_operation;
        }
        paths
            .entry(route.path.to_owned())
            .or_insert_with(|| json!({}))[route.method] = operation;
    }
    paths
}
