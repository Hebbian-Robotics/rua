//! Records what a connected app did with a robot in the robot's run history.
//!
//! The app runs its own model, so the server sees only calls to its tools. Each
//! connection an app makes to a robot is one task. Its tool calls, and the jobs
//! they start, are recorded under that task.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use hebbian_contracts::{
    AgentHistoryEvent, AgentHistoryPayload, ClientName, JobTraceContext, McpTool, TaskOutcome,
    UnixNanos,
};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{Caller, RobotCall, RobotToolServer, parse_robot_id};
use crate::workspace_catalog::Actor;

// WHY: A token from our own clients does not say which app holds it.
const UNIDENTIFIED_APP: &str = "AI app";

// WHY: Fixes the derivation of task ids from connection ids.
const TASK_NAMESPACE: Uuid = Uuid::from_u128(0x6a0d_33c1_8f2e_4b57_9d1c_2e4f_7a85_b913);

/// The app behind a caller, and a key that tells one account's apps apart.
pub(super) struct CallingApp {
    pub(super) name: String,
    key: String,
}

impl CallingApp {
    pub(super) fn of(actor: &Actor) -> Self {
        match actor {
            Actor::ConnectedApp {
                issuer,
                subject,
                app,
                ..
            } => Self {
                // WHY: Sessions show the name to everyone connected, so it must
                // be a valid client name. The provider supplies it.
                name: ClientName::try_from(app.name.clone())
                    .map_or_else(|_| UNIDENTIFIED_APP.into(), |name| name.as_str().to_owned()),
                key: format!("app\n{issuer}\n{subject}\n{}", app.client_id),
            },
            Actor::Account {
                issuer, subject, ..
            }
            | Actor::ApiToken {
                issuer, subject, ..
            } => Self {
                name: UNIDENTIFIED_APP.into(),
                key: format!("account\n{issuer}\n{subject}"),
            },
            Actor::Local => Self {
                name: UNIDENTIFIED_APP.into(),
                key: "local".into(),
            },
        }
    }
}

/// The task for one connection.
// INVARIANT: The connection id authorizes commands, so history stores only an id
// derived from it.
pub(super) fn connection_task(connection_id: &str) -> String {
    Uuid::new_v5(&TASK_NAMESPACE, connection_id.as_bytes()).to_string()
}

/// Links a job an app starts to the tool call that started it.
pub(super) fn job_trace(connection_id: &str, tool_call_id: &str) -> JobTraceContext {
    JobTraceContext {
        task_id: Some(connection_task(connection_id)),
        turn_id: None,
        tool_call_id: Some(tool_call_id.to_owned()),
        trace: None,
    }
}

// WHY: An app can hold a few connections to a robot whose sessions end without
// a disconnect, such as after going idle. Older ones are no longer recorded.
const MAX_OPEN_TASKS_PER_ROBOT: usize = 8;

// INVARIANT: Only tasks started here receive events, so a call with an unknown
// or refused connection id cannot write to a task. Some tools act on a robot
// without a connection id, such as stopping an arm; their calls belong to the
// app's most recently used connection.
/// Open task ids by app key and robot, the most recently used last.
type OpenTasks = HashMap<(String, Uuid), VecDeque<String>>;

#[derive(Clone, Default)]
pub(super) struct AppTasks(Arc<Mutex<OpenTasks>>);

impl AppTasks {
    fn with_tasks<T>(&self, operate: impl FnOnce(&mut OpenTasks) -> T) -> T {
        operate(
            &mut self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn start(&self, app: &CallingApp, robot_id: Uuid, task_id: String) {
        self.with_tasks(|tasks| {
            let open = tasks.entry((app.key.clone(), robot_id)).or_default();
            open.retain(|open_task| *open_task != task_id);
            open.push_back(task_id);
            if open.len() > MAX_OPEN_TASKS_PER_ROBOT {
                open.pop_front();
            }
        });
    }

    /// Make an open task the app's latest. False when it is not open.
    fn resume(&self, app: &CallingApp, robot_id: Uuid, task_id: &str) -> bool {
        self.with_tasks(|tasks| {
            let Some(open) = tasks.get_mut(&(app.key.clone(), robot_id)) else {
                return false;
            };
            let Some(position) = open.iter().position(|open_task| open_task == task_id) else {
                return false;
            };
            if let Some(task) = open.remove(position) {
                open.push_back(task);
            }
            true
        })
    }

    fn latest(&self, app: &CallingApp, robot_id: Uuid) -> Option<String> {
        self.with_tasks(|tasks| tasks.get(&(app.key.clone(), robot_id))?.back().cloned())
    }

    fn finish(&self, app: &CallingApp, robot_id: Uuid, task_id: &str) {
        self.with_tasks(|tasks| {
            let key = (app.key.clone(), robot_id);
            if let Some(open) = tasks.get_mut(&key) {
                open.retain(|open_task| open_task != task_id);
                if open.is_empty() {
                    tasks.remove(&key);
                }
            }
        });
    }
}

// INVARIANT: A connection id authorizes commands, so recorded arguments and
// results never contain one.
fn without_connection_ids(value: Value) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .filter(|(name, _)| name != "connection_id")
                .map(|(name, field)| (name, without_connection_ids(field)))
                .collect(),
        ),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(without_connection_ids).collect())
        }
        scalar @ (Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => scalar,
    }
}

/// One tool call, ready to record once it returns.
pub(super) struct ToolCall {
    pub(super) id: String,
    tool: McpTool,
    arguments: Value,
}

impl ToolCall {
    pub(super) fn new(tool: McpTool, arguments: Option<&Map<String, Value>>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            tool,
            arguments: Value::Object(arguments.cloned().unwrap_or_default()),
        }
    }

    fn argument(&self, name: &str) -> Option<&str> {
        self.arguments.get(name)?.as_str()
    }
}

// INVARIANT: History keeps what the app was told, without camera images.
fn recorded_result(result: &CallToolResult) -> Value {
    let content = result
        .content
        .iter()
        // WHY: Tools return only text and images. Any other content, including
        // kinds added upstream, is noted without its data.
        .map(
            #[allow(clippy::wildcard_enum_match_arm)]
            |block| match block {
                ContentBlock::Text(text) => serde_json::from_str(&text.text)
                    .unwrap_or_else(|_| Value::String(text.text.clone())),
                ContentBlock::Image(image) => json!({ "image_omitted": image.mime_type }),
                _ => json!({ "content_omitted": true }),
            },
        )
        .collect();
    Value::Array(content)
}

fn now() -> Option<UnixNanos> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    u64::try_from(nanos).ok().map(UnixNanos)
}

impl RobotToolServer {
    async fn record_event(
        &self,
        caller: &Caller,
        robot_id: Uuid,
        task_id: &str,
        event: AgentHistoryPayload,
    ) {
        let Some(occurred_unix_nano) = now() else {
            return;
        };
        let event = AgentHistoryEvent {
            event_id: Uuid::new_v4().to_string(),
            task_id: task_id.to_owned(),
            occurred_unix_nano,
            event,
        };
        let request = match RobotCall::post(robot_id, "/history/events", &event) {
            Ok(request) => request,
            Err(super::ToolRefusal(detail)) => {
                tracing::warn!(%detail, "Could not prepare an app history event");
                return;
            }
        };
        // INVARIANT: Recording never changes what the app is told.
        if let Err(super::ToolRefusal(detail)) = self.robot_request(caller, request).await {
            tracing::warn!(%detail, %robot_id, "Could not record an app history event");
        }
    }

    /// Start the task for a connection the app just made.
    pub(super) async fn start_app_task(
        &self,
        caller: &Caller,
        robot_id: Uuid,
        connection_id: &str,
    ) {
        let app = CallingApp::of(&caller.actor);
        let task_id = connection_task(connection_id);
        self.app_tasks.start(&app, robot_id, task_id.clone());
        let description = format!("{} connected to the robot", app.name);
        self.record_event(
            caller,
            robot_id,
            &task_id,
            AgentHistoryPayload::TaskStarted { description },
        )
        .await;
    }

    /// Record a tool call under the task of the app's connection to its robot.
    pub(super) async fn record_tool_call(
        &self,
        caller: &Caller,
        call: ToolCall,
        result: &CallToolResult,
    ) {
        let Some(robot_id) = call
            .argument("robot_id")
            .and_then(|id| parse_robot_id(id).ok())
        else {
            return;
        };
        let app = CallingApp::of(&caller.actor);
        let task_id = match call.argument("connection_id") {
            Some(connection_id) => {
                let task_id = connection_task(connection_id);
                if !self.app_tasks.resume(&app, robot_id, &task_id) {
                    return;
                }
                task_id
            }
            // WHY: A call before the app connects belongs to no task.
            None => match self.app_tasks.latest(&app, robot_id) {
                Some(task_id) => task_id,
                None => return,
            },
        };
        let is_error = result.is_error == Some(true);
        let event = AgentHistoryPayload::AppToolCall {
            app: app.name.clone(),
            tool_call_id: call.id.clone(),
            tool: call.tool.name().to_owned(),
            arguments: without_connection_ids(call.arguments.clone()),
            result: without_connection_ids(recorded_result(result)),
            is_error,
        };
        self.record_event(caller, robot_id, &task_id, event).await;
        if call.tool == McpTool::DisconnectRobot && !is_error {
            self.app_tasks.finish(&app, robot_id, &task_id);
            let finished = AgentHistoryPayload::TaskFinished {
                outcome: TaskOutcome::Unknown,
                detail: Some(format!("{} disconnected", app.name)),
            };
            self.record_event(caller, robot_id, &task_id, finished)
                .await;
        }
    }
}
