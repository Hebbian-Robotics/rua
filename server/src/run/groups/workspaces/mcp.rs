use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, header, request::Parts};
use axum::response::Response;
use hebbian_contracts::{
    CameraListing, MCP_MAX_OBSERVATION_WAIT_SECONDS, McpListRobotsArguments,
    McpObserveRobotArguments, McpTool, ObservationAnswer, ObservationRequest, Robot, SnapshotName,
    concise_response, robot_tool_context,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::identity::{Provider, request_bearer};
use super::{Actor, Workspaces, live, robots};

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
    Tool::new(tool.name(), tool.description(), schema).with_annotations(
        ToolAnnotations::with_title(tool.title())
            .read_only(true)
            .open_world(false),
    )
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

async fn response_body(response: Response) -> Result<Value, ToolRefusal> {
    let status = response.status();
    let body = to_bytes(response.into_body(), MAX_ROBOT_RESPONSE_BYTES)
        .await
        .map_err(|_| ToolRefusal("The robot's response could not be read".into()))?;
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
        unavailable @ (ObservationAnswer::ObservationArmDisconnected { .. }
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

    async fn observe_robot(
        &self,
        mut caller: Caller,
        arguments: McpObserveRobotArguments,
    ) -> Result<CallToolResult, ToolRefusal> {
        let robot_id = Uuid::parse_str(&arguments.robot_id)
            .map_err(|_| ToolRefusal("robot_id must be an id returned by list_robots".into()))?;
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
            arms: Vec::new(),
            required_cameras: Vec::new(),
            optional_cameras: available_cameras(cameras),
            wait: None,
        };
        let unreadable = || ToolRefusal("The observation request could not be prepared".into());
        let mut request = Request::post(format!("/v1/robots/{robot_id}/observations"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&observation).map_err(|_| unreadable())?,
            ))
            .map_err(|_| unreadable())?;
        if let Some(authorization) = caller.headers.get(header::AUTHORIZATION) {
            request
                .headers_mut()
                .insert(header::AUTHORIZATION, authorization.clone());
        }
        request.extensions_mut().insert(caller.actor.clone());
        request.extensions_mut().insert(ConnectInfo(caller.peer));
        let Ok(response) = self.robots.clone().oneshot(request).await;
        let answer = serde_json::from_value(response_body(response).await?)
            .map_err(|_| ToolRefusal("The robot's response could not be read".into()))?;
        let mut result = observation_content(answer)?;
        if !camera_list_available {
            result.content.push(ContentBlock::text(
                "The robot's cameras could not be listed, so no images are included. Try again.",
            ));
        }
        Ok(result)
    }
}

impl ServerHandler for RobotToolServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("rua", env!("CARGO_PKG_VERSION")).with_title("RUA robots"),
            )
            .with_instructions(format!(
                "See the robots this account can use. Call list_robots first, then observe_robot with a robot's id. Conventions: {}",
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
        let outcome = match tool {
            McpTool::ListRobots => {
                match parse_arguments::<McpListRobotsArguments>(request.arguments) {
                    Ok(McpListRobotsArguments {}) => self.list_robots(&caller).await,
                    Err(refusal) => Err(refusal),
                }
            }
            McpTool::ObserveRobot => match parse_arguments(request.arguments) {
                Ok(arguments) => self.observe_robot(caller, arguments).await,
                Err(refusal) => Err(refusal),
            },
        };
        Ok(outcome
            .unwrap_or_else(|ToolRefusal(detail)| {
                CallToolResult::error(vec![ContentBlock::text(detail)])
            })
            .into())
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
