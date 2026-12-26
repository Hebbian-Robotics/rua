use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, Method, Request, header, request::Parts};
use axum::response::Response;
use hebbian_contracts::{
    CameraListing, ControlCommand, JobTraceContext, MCP_MAX_OBSERVATION_WAIT_SECONDS,
    McpListRobotsArguments, McpObserveRobotArguments, McpTool, McpToolEffect, ObservationAnswer,
    ObservationRequest, Robot, SnapshotName, concise_response, robot_tool_context,
};
use hebbian_rua_core::server_api::CONNECTION_HEADER;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::access::authorized_robot;
use super::identity::{Provider, request_bearer};
use super::{Actor, Workspaces, live, robots};

mod control;
mod trace;

pub(super) const PATH: &str = "/mcp";

const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024;
const MAX_OBSERVED_CAMERAS: usize = 8;
// WHY: Eight base64-encoded camera images and the robot state fit within this size.
const MAX_ROBOT_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

fn definition(tool: McpTool) -> Tool {
    let schema = match tool.parameters() {
        Value::Object(schema) => schema,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => {
            Map::new()
        }
    };
    let annotations = ToolAnnotations::with_title(tool.title()).open_world(false);
    let annotations = match tool.effect() {
        McpToolEffect::ReadsOnly => annotations.read_only(true),
        McpToolEffect::ChangesConnection => annotations.read_only(false).destructive(false),
        McpToolEffect::MakesSafe => annotations
            .read_only(false)
            .destructive(false)
            .idempotent(true),
        McpToolEffect::MovesOrPowersControlGroup => annotations.read_only(false).destructive(true),
    };
    Tool::new(tool.name(), tool.description(), schema).with_annotations(annotations)
}

#[derive(Clone)]
struct RobotToolServer {
    state: Workspaces,
    provider: Option<Provider>,
    // INVARIANT: Robot requests pass the same access checks as the HTTP API.
    robots: Router,
}

// WHY: The model reads this text when a tool returns no result.
struct ToolRefusal(String);

#[derive(Clone)]
struct Caller {
    actor: Actor,
    peer: SocketAddr,
    headers: HeaderMap,
}

impl Caller {
    fn from_request(parts: &Parts) -> Option<Self> {
        Some(Self {
            actor: parts.extensions.get::<Actor>()?.clone(),
            peer: parts.extensions.get::<ConnectInfo<SocketAddr>>()?.0,
            headers: parts.headers.clone(),
        })
    }
}

fn parse_arguments<T: DeserializeOwned>(
    arguments: Option<Map<String, Value>>,
) -> Result<T, ToolRefusal> {
    serde_json::from_value(Value::Object(arguments.unwrap_or_default()))
        .map_err(|error| ToolRefusal(format!("Invalid arguments: {error}")))
}

fn parse_robot_id(id: &str) -> Result<Uuid, ToolRefusal> {
    Uuid::parse_str(id)
        .map_err(|_| ToolRefusal("robot_id must be an id returned by list_robots".into()))
}

fn parse_answer<T: DeserializeOwned>(answer: Value) -> Result<T, ToolRefusal> {
    serde_json::from_value(answer)
        .map_err(|_| ToolRefusal("The robot's response could not be read".into()))
}

struct RobotCall {
    request: Request<Body>,
}

impl RobotCall {
    fn new(method: Method, robot_id: Uuid, path: &str, body: Body) -> Result<Self, ToolRefusal> {
        Request::builder()
            .method(method)
            .uri(format!("/v1/robots/{robot_id}{path}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .map(|request| Self { request })
            .map_err(|_| ToolRefusal("The robot request could not be prepared".into()))
    }

    fn get(robot_id: Uuid, path: &str) -> Result<Self, ToolRefusal> {
        Self::new(Method::GET, robot_id, path, Body::empty())
    }

    fn post(robot_id: Uuid, path: &str, body: &impl Serialize) -> Result<Self, ToolRefusal> {
        let body = serde_json::to_vec(body)
            .map_err(|_| ToolRefusal("The robot request could not be prepared".into()))?;
        Self::new(Method::POST, robot_id, path, body.into())
    }

    fn through(mut self, connection_id: &str) -> Result<Self, ToolRefusal> {
        let connection = HeaderValue::from_str(connection_id).map_err(|_| {
            ToolRefusal("connection_id must be the one returned by connect_robot".into())
        })?;
        self.request
            .headers_mut()
            .insert(CONNECTION_HEADER, connection);
        Ok(self)
    }
}

async fn response_body(response: Response) -> Result<Value, ToolRefusal> {
    let status = response.status();
    let body = to_bytes(response.into_body(), MAX_ROBOT_RESPONSE_BYTES)
        .await
        .map_err(|_| ToolRefusal("The robot's response could not be read".into()))?;
    if status.is_success() && body.is_empty() {
        return Ok(Value::Null);
    }
    if status.is_success() {
        return serde_json::from_slice(&body)
            .map_err(|_| ToolRefusal("The robot's response could not be read".into()));
    }
    let detail = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|body| body.get("detail")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
    Err(ToolRefusal(format!("{status}: {detail}")))
}

fn available_cameras(cameras: Option<Vec<CameraListing>>) -> Vec<SnapshotName> {
    cameras
        .unwrap_or_default()
        .into_iter()
        .filter(|camera| camera.available)
        .filter_map(|camera| SnapshotName::try_from(camera.name).ok())
        .take(MAX_OBSERVED_CAMERAS)
        .collect()
}

fn observation_content(answer: ObservationAnswer) -> Result<CallToolResult, ToolRefusal> {
    let text = |value: Value| ContentBlock::text(concise_response(value).to_string());
    match answer {
        ObservationAnswer::ObservationCaptured {
            state,
            cameras,
            missing_optional_cameras,
        } => {
            let state = serde_json::to_value(state)
                .map_err(|_| ToolRefusal("The robot's state could not be read".into()))?;
            let mut content = vec![text(state)];
            for (name, frame) in cameras {
                content.push(ContentBlock::text(
                    json!({
                        "camera": name,
                        "captured_at_unix_ns": frame.captured_at_unix_ns,
                        "retrieved_between_unix_seconds": frame.retrieved_between_unix_seconds,
                    })
                    .to_string(),
                ));
                content.push(ContentBlock::image(frame.jpeg_base64, "image/jpeg"));
            }
            if !missing_optional_cameras.is_empty() {
                content.push(text(json!({ "missing_cameras": missing_optional_cameras })));
            }
            Ok(CallToolResult::success(content))
        }
        unavailable @ (ObservationAnswer::ObservationControlGroupDisconnected { .. }
        | ObservationAnswer::ObservationRevisionChanged { .. }
        | ObservationAnswer::ObservationRequiredCameraUnavailable { .. }
        | ObservationAnswer::ObservationRecoveryEnded { .. }
        | ObservationAnswer::ObservationWaitTimedOut) => Err(ToolRefusal(
            serde_json::to_string(&unavailable)
                .unwrap_or_else(|_| "The robot could not be observed".into()),
        )),
    }
}

impl RobotToolServer {
    async fn robot_request(
        &self,
        caller: &Caller,
        RobotCall { mut request }: RobotCall,
    ) -> Result<Value, ToolRefusal> {
        if let Some(authorization) = caller.headers.get(header::AUTHORIZATION) {
            request
                .headers_mut()
                .insert(header::AUTHORIZATION, authorization.clone());
        }
        request.extensions_mut().insert(caller.actor.clone());
        request.extensions_mut().insert(ConnectInfo(caller.peer));
        let Ok(response) = self.robots.clone().oneshot(request).await;
        response_body(response).await
    }

    async fn visible_robots(
        &self,
        caller: &Caller,
        only: Option<Uuid>,
    ) -> Result<Vec<Robot>, ToolRefusal> {
        match robots::observe_robots(&self.state, caller.actor.clone(), only).await {
            Ok(robots) => Ok(robots),
            Err(response) => Err(response_body(response)
                .await
                .err()
                .unwrap_or_else(|| ToolRefusal("Robots are unavailable".into()))),
        }
    }

    async fn list_robots(&self, caller: &Caller) -> Result<CallToolResult, ToolRefusal> {
        let robots = self.visible_robots(caller, None).await?;
        let robots = json!({ "robots": robots });
        Ok(CallToolResult::success(vec![ContentBlock::text(
            robots.to_string(),
        )]))
    }

    // INVARIANT: A credential revoked or expired during a wait reads nothing.
    async fn reauthorized(&self, caller: Caller) -> Result<Caller, ToolRefusal> {
        let Some(provider) = &self.provider else {
            return Ok(caller);
        };
        let access_ended = || ToolRefusal("Access ended during the wait. Sign in again.".into());
        let token = request_bearer(&caller.headers).ok_or_else(access_ended)?;
        match provider.revalidate_api_credential(token, &self.state).await {
            Ok(Some(actor)) => Ok(Caller { actor, ..caller }),
            Ok(None) => Err(access_ended()),
            Err(_) => Err(ToolRefusal(
                "Access could not be checked after the wait. Try again.".into(),
            )),
        }
    }

    // INVARIANT: A member removed during a wait keeps a valid credential, so the
    // robot's access is checked again as well.
    async fn confirm_access_after_wait(
        &self,
        caller: &Caller,
        robot_id: Uuid,
    ) -> Result<(), ToolRefusal> {
        let caller = self.reauthorized(caller.clone()).await?;
        match authorized_robot(&self.state, &caller.actor, robot_id).await {
            Ok(_) => Ok(()),
            Err(response) => Err(response_body(response)
                .await
                .err()
                .unwrap_or_else(|| ToolRefusal("The robot is unavailable".into()))),
        }
    }

    async fn observe_robot(
        &self,
        mut caller: Caller,
        arguments: McpObserveRobotArguments,
    ) -> Result<CallToolResult, ToolRefusal> {
        let robot_id = parse_robot_id(&arguments.robot_id)?;
        if !(0.0..=MCP_MAX_OBSERVATION_WAIT_SECONDS).contains(&arguments.wait_seconds) {
            return Err(ToolRefusal(format!(
                "wait_seconds must be between 0 and {MCP_MAX_OBSERVATION_WAIT_SECONDS}"
            )));
        }
        if arguments.wait_seconds > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(arguments.wait_seconds)).await;
            caller = self.reauthorized(caller).await?;
        }
        // WHY: An unlisted robot still reaches the robot route, which tells a
        // retired robot apart from one this account cannot use.
        let cameras = self
            .visible_robots(&caller, Some(robot_id))
            .await?
            .pop()
            .and_then(|robot| robot.cameras);
        let camera_list_available = cameras.is_some();
        let observation = ObservationRequest {
            control_groups: Vec::new(),
            required_cameras: Vec::new(),
            optional_cameras: available_cameras(cameras),
            wait: None,
        };
        let answer = self
            .robot_request(
                &caller,
                RobotCall::post(robot_id, "/observations", &observation)?,
            )
            .await?;
        let answer = parse_answer(answer)?;
        let mut result = observation_content(answer)?;
        if !camera_list_available {
            result.content.push(ContentBlock::text(
                "The robot's cameras could not be listed, so no images are included. Try again.",
            ));
        }
        Ok(result)
    }
}

impl RobotToolServer {
    async fn run_tool(
        &self,
        tool: McpTool,
        caller: Caller,
        arguments: Option<Map<String, Value>>,
        job_trace: Option<JobTraceContext>,
    ) -> Result<CallToolResult, ToolRefusal> {
        match tool {
            McpTool::ListRobots => {
                let McpListRobotsArguments {} = parse_arguments(arguments)?;
                self.list_robots(&caller).await
            }
            McpTool::ObserveRobot => {
                self.observe_robot(caller, parse_arguments(arguments)?)
                    .await
            }
            McpTool::ConnectRobot => {
                self.connect_robot(&caller, parse_arguments(arguments)?)
                    .await
            }
            McpTool::DisconnectRobot => {
                self.disconnect_robot(&caller, parse_arguments(arguments)?)
                    .await
            }
            McpTool::PowerOnControlGroup => {
                self.power_on(&caller, parse_arguments(arguments)?).await
            }
            McpTool::PowerOffControlGroup => {
                let disable = ControlCommand::Disable { immediately: false };
                self.make_safe(&caller, parse_arguments(arguments)?, disable)
                    .await
            }
            McpTool::StopControlGroup => {
                self.make_safe(&caller, parse_arguments(arguments)?, ControlCommand::Stop)
                    .await
            }
            McpTool::PreviewPose => self.preview_pose(&caller, arguments).await,
            McpTool::RunJob => self.run_job(&caller, arguments, job_trace).await,
            McpTool::RehomeControlGroup => {
                self.rehome(&caller, parse_arguments(arguments)?, job_trace)
                    .await
            }
            McpTool::GetJob => self.get_job(&caller, parse_arguments(arguments)?).await,
            McpTool::CancelJob => self.cancel_job(&caller, parse_arguments(arguments)?).await,
        }
    }
}

impl ServerHandler for RobotToolServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("rua", env!("CARGO_PKG_VERSION")).with_title("Hebbian RUA"),
            )
            .with_instructions(format!(
                "See and control the robots this account can use. Call list_robots first. To move a robot: observe_robot, connect_robot, power_on_control_group, then run_job. Observe again after moving. When finished, power_off_control_group every control group you powered on, then disconnect_robot. Conventions: {}",
                robot_tool_context()
            ))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
        std::future::ready(Ok(ListToolsResult::with_all_items(
            McpTool::ALL.into_iter().map(definition).collect(),
        )))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let tool = McpTool::named(&request.name).ok_or_else(|| {
            ErrorData::invalid_params(format!("Unknown tool {}", request.name), None)
        })?;
        let caller = context
            .extensions
            .get::<Parts>()
            .and_then(Caller::from_request)
            .ok_or_else(|| ErrorData::internal_error("The caller was not identified", None))?;
        let call = trace::ToolCall::new(tool, request.arguments.as_ref());
        // WHY: Connecting can start the session the call belongs to.
        let task_before = match (tool, call.robot_id()) {
            (McpTool::ConnectRobot, _) | (_, None) => None,
            (_, Some(robot_id)) => self.app_task(&caller, robot_id).await,
        };
        let job_trace = task_before
            .as_deref()
            .map(|task_id| trace::job_trace(task_id, &call.id));
        let result = self
            .run_tool(tool, caller.clone(), request.arguments, job_trace)
            .await
            .unwrap_or_else(|ToolRefusal(detail)| {
                // WHY: Shared refusals name the CLI command, which an app cannot run.
                let detail = detail.replace("rua connect", "call connect_robot");
                CallToolResult::error(vec![ContentBlock::text(detail)])
            });
        let task = match (tool, call.robot_id()) {
            (McpTool::ConnectRobot, Some(robot_id)) => self.app_task(&caller, robot_id).await,
            (McpTool::ConnectRobot, None) => None,
            _ => task_before,
        };
        if let Some(task_id) = task {
            self.record_tool_call(&caller, call, &task_id, &result)
                .await;
        }
        Ok(result.into())
    }
}

// INVARIANT: The caller wraps this endpoint in the authentication that supplies an `Actor`.
pub(super) fn routes(state: &Workspaces, provider: Option<Provider>) -> Router<Workspaces> {
    let server = RobotToolServer {
        state: state.clone(),
        provider: provider.clone(),
        robots: live::routes(provider).with_state(state.clone()),
    };
    // WHY: Without sessions, replacing the server never interrupts a connected app.
    // The surrounding authentication already checks the caller, and for a local
    // server its Host and Origin, so the transport's own Host list is redundant.
    let configuration = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(MAX_REQUEST_BODY_BYTES)
        .disable_allowed_hosts();
    Router::new().route_service(
        PATH,
        StreamableHttpService::new(
            move || Ok(server.clone()),
            Arc::new(NeverSessionManager::default()),
            configuration,
        ),
    )
}
