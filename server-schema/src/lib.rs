use hebbian_contracts::{
    ArmDescriptor, CameraListing, CameraPublishRequest, ClientMessage, CommandAnswer,
    CommandCancellationRequest, CommandRecord, CommandSubmissionRequest, CompilationOutcome,
    CompiledJob, ControllerDescriptor, ControllerPairingCode, ControllerStatus,
    GroupCommandSubmissionRequest, Job, JobCameraHistory, JobRun, LeaseAcquireRequest,
    LeaseCameraReport, LeaseGrant, LeaseRefusal, LeaseRevokeRequest, LeaseToken, LiveRun,
    MediaStatusReport, ObservationAnswer, ObservationRequest, OperationCompletion, OperationStatus,
    PhoneInvite, PhoneInviteRequest, PosePreviewBatchRequest, PosePreviewBatchResponse,
    ReconnectRequest, RecordingStatus, Recordings, RobotState, RoomAccess, RunCompiledJobRequest,
    RunEvent, RunSpansRequest, ServerInstance, ServerMessage, SimPlantContract, StartJobRequest,
    StreamGoalUpdateRequest, TraceFile,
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
#[expect(
    clippy::expect_used,
    reason = "Schemars schemas contain only JSON-compatible data and cannot fail JSON serialization."
)]
pub fn sim_plant_json() -> String {
    let schema = schemars::schema_for!(SimPlantContract);
    let mut text = serde_json::to_string_pretty(&schema).expect("a schema serializes");
    text.push('\n');
    text
}

enum Reply {
    Json(SchemaOf),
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
    lease_refusals: bool,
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
        lease_refusals: false,
        sdk,
    }
}

const fn with_lease_refusals(mut route: Route) -> Route {
    route.lease_refusals = true;
    route
}

#[must_use]
#[allow(clippy::too_many_lines)]
fn routes() -> Vec<Route> {
    vec![
        route(
            "stop_leased_arm_http",
            "post",
            "/arms/{arm}/stop",
            "Stop one arm while holding the lease.",
            Some(schema_of::<LeaseToken>),
            Reply::NoContent,
            true,
        ),
        route(
            "report_lease_camera_http",
            "post",
            "/leases/camera",
            "Report a required camera's availability.",
            Some(schema_of::<LeaseCameraReport>),
            Reply::NoContent,
            true,
        ),
        route(
            "release_lease_http",
            "post",
            "/leases/release",
            "Release a current server lease.",
            Some(schema_of::<LeaseToken>),
            Reply::NoContent,
            true,
        ),
        route(
            "renew_lease_http",
            "post",
            "/leases/renew",
            "Renew a current server lease.",
            Some(schema_of::<LeaseToken>),
            Reply::NoContent,
            true,
        ),
        with_lease_refusals(route(
            "acquire_lease_http",
            "post",
            "/leases",
            "Acquire or take the server lease.",
            Some(schema_of::<LeaseAcquireRequest>),
            Reply::Json(schema_of::<LeaseGrant>),
            true,
        )),
        with_lease_refusals(route(
            "revoke_lease_http",
            "post",
            "/leases/revoke",
            "Stop the current lease holder and revoke the server lease.",
            Some(schema_of::<LeaseRevokeRequest>),
            Reply::NoContent,
            true,
        )),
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
            "run_compiled_job_http",
            "post",
            "/jobs/compiled/run",
            "Run a retained compilation under a current lease.",
            Some(schema_of::<RunCompiledJobRequest>),
            Reply::Json(schema_of::<String>),
            true,
        ),
        route(
            "start_job_http",
            "post",
            "/jobs",
            "Start a job under a lease.",
            Some(schema_of::<StartJobRequest>),
            Reply::Json(schema_of::<String>),
            true,
        ),
        route(
            "continue_job_http",
            "post",
            "/jobs/continue",
            "Continue a retained execution with replacement steps for its unattempted suffix.",
            Some(schema_of::<hebbian_contracts::ContinueJobRequest>),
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
            Reply::NoContent,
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
            "inspect_instance_run",
            "get",
            "/job-runs/{server_instance_id}/{id}",
            "Access a job on its original server instance. An instance mismatch returns HTTP 409.",
            None,
            Reply::Json(schema_of::<JobRun>),
            true,
        ),
        route(
            "cancel_instance_job_run",
            "post",
            "/job-runs/{server_instance_id}/{id}/cancel",
            "Access a job on its original server instance. An instance mismatch returns HTTP 409.",
            None,
            Reply::NoContent,
            true,
        ),
        route(
            "wait_instance_job_run_completion",
            "get",
            "/job-runs/{server_instance_id}/{id}/completion",
            "Access a job on its original server instance. An instance mismatch returns HTTP 409.",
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
            "submit_group_command_http",
            "post",
            "/group_commands",
            "Submit a coordinated arm command.",
            Some(schema_of::<GroupCommandSubmissionRequest>),
            Reply::Json(schema_of::<CommandAnswer>),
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
            "cancel_operation_http",
            "post",
            "/operations/{id}/cancel",
            "Cancel an operation while holding its lease.",
            Some(schema_of::<CommandCancellationRequest>),
            Reply::NoContent,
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
            "update_stream_goal_http",
            "post",
            "/operations/{id}/goal",
            "Update a live stream using its operation identifier and a newer goal sequence.",
            Some(schema_of::<StreamGoalUpdateRequest>),
            Reply::Json(schema_of::<CommandAnswer>),
            true,
        ),
        route(
            "finish_stream_http",
            "post",
            "/operations/{id}/finish-stream",
            "Release a live job stream and hold at the braked position.",
            Some(schema_of::<hebbian_contracts::FinishStreamRequest>),
            Reply::Json(schema_of::<CommandAnswer>),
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
            false,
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
            "Stop recording.",
            None,
            Reply::Json(schema_of::<()>),
            true,
        ),
        route(
            "stop_recording_for_lease",
            "post",
            "/recording/stop-for-lease",
            "Stop recording only while the token still holds the lease.",
            Some(schema_of::<LeaseToken>),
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

fn path_parameters(path: &str) -> Vec<Value> {
    path.split('/')
        .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'))
        .map(|name| {
            let schema = if path == "/cameras/{name}" {
                json!({"type": "string", "pattern": hebbian_contracts::SnapshotName::PATTERN})
            } else if path.starts_with("/job-runs/{server_instance_id}/") {
                json!({"type": "string", "format": "uuid"})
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
    // WHY: Shared request and response components must still describe accepted inputs.
    let _ = generator.subschema_for::<ClientMessage>();
    for request in routes.iter().filter_map(|route| route.request) {
        request(&mut generator);
    }
    let request_schemas: std::collections::BTreeSet<_> =
        generator.definitions().keys().cloned().collect();

    // WHY: These shared message types also drive SDK convenience APIs and SSE parsing.
    let _ = generator.subschema_for::<ServerMessage>();
    let _ = generator.subschema_for::<hebbian_contracts::CommandOutcome>();
    let mut paths: Map<String, Value> = Map::new();
    for route in routes {
        let mut operation = json!({
            "operationId": route.operation,
            "summary": route.summary,
            "x-sdk": route.sdk,
            "x-server": "server",
        });
        let parameters = path_parameters(route.path);
        if !parameters.is_empty() {
            operation["parameters"] = Value::Array(parameters);
        }
        if let Some(request) = route.request {
            operation["requestBody"] = json!({
                "required": true,
                "content": {"application/json": {"schema": request(&mut generator)}},
            });
        }
        let mut responses = response(&route.reply, &mut generator);
        responses["default"] = json!({
            "description": "An error: {\"detail\": ...}",
            "content": {"application/json": {"schema": {
                "type": "object",
                "properties": {"detail": {"type": "string"}},
                "required": ["detail"],
            }}},
        });
        if route.lease_refusals {
            let schema = schema_of::<LeaseRefusal>(&mut generator);
            for (status, description) in [
                ("409", "Lease refused"),
                ("503", "Lease service unavailable"),
            ] {
                responses[status] = json!({
                    "description": description,
                    "content": { "application/json": { "schema": schema } },
                });
            }
        }
        operation["responses"] = responses;
        if !route.path.starts_with("/v1/") && !route.path.starts_with("/controllers") {
            let mut scoped_operation = operation.clone();
            scoped_operation["operationId"] = json!(format!("controller_{}", route.operation));
            // WHY: A controller-scoped SDK client uses the same methods with a scoped base URL.
            scoped_operation["x-sdk"] = json!(false);
            let mut scoped_parameters = path_parameters("/{controller_id}");
            scoped_parameters.extend(path_parameters(route.path));
            scoped_operation["parameters"] = Value::Array(scoped_parameters);
            paths
                .entry(format!("/v1/controllers/{{controller_id}}{}", route.path))
                .or_insert_with(|| json!({}))[route.method] = scoped_operation;
        }
        paths
            .entry(route.path.to_owned())
            .or_insert_with(|| json!({}))[route.method] = operation;
    }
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
        "components": {"schemas": Value::Object(schemas)},
    });
    #[expect(
        clippy::expect_used,
        reason = "The document is a serde_json Value, which cannot fail JSON serialization."
    )]
    let mut text = serde_json::to_string_pretty(&document).expect("a document serializes");
    text.push('\n');
    text
}
