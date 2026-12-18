// WHY: An app runs its own model, so the server sees only calls to its tools.
// One app's calls during one robot session form a task in the robot's run
// history, which also links the jobs they start. The robot owns its sessions, so
// the task comes from the session it reports, and this module keeps no state.

use std::time::{SystemTime, UNIX_EPOCH};

use hebbian_contracts::{
    AgentHistoryEvent, AgentHistoryPage, AgentHistoryPayload, ClientName, JobTraceContext, McpTool,
    RobotSession, SessionPhase, UnixNanos,
};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{Caller, RobotCall, RobotToolServer, ToolRefusal, parse_answer, parse_robot_id};
use crate::workspace_catalog::Actor;

// WHY: A token from our own clients does not say which app holds it.
const UNIDENTIFIED_APP: &str = "AI app";

// WHY: Fixes the derivation of task ids from apps and sessions.
const TASK_NAMESPACE: Uuid = Uuid::from_u128(0x6a0d_33c1_8f2e_4b57_9d1c_2e4f_7a85_b913);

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

// INVARIANT: The task id names one app's work in one session without revealing
// the account behind it.
fn session_task(app: &CallingApp, session: &RobotSession) -> String {
    let name = format!("{}\n{}", app.key, session.id.as_str());
    Uuid::new_v5(&TASK_NAMESPACE, name.as_bytes()).to_string()
}

pub(super) fn job_trace(task_id: &str, tool_call_id: &str) -> JobTraceContext {
    JobTraceContext {
        task_id: Some(task_id.to_owned()),
        turn_id: None,
        tool_call_id: Some(tool_call_id.to_owned()),
        trace: None,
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

    pub(super) fn robot_id(&self) -> Option<Uuid> {
        parse_robot_id(self.arguments.get("robot_id")?.as_str()?).ok()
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
    // INVARIANT: Recording never changes what the app is told, so failures are
    // only logged.
    async fn recording_answer<T: serde::de::DeserializeOwned>(
        &self,
        caller: &Caller,
        call: Result<RobotCall, ToolRefusal>,
    ) -> Option<T> {
        let answer = async { parse_answer(self.robot_request(caller, call?).await?) };
        match answer.await {
            Ok(answer) => Some(answer),
            Err(ToolRefusal(detail)) => {
                tracing::warn!(%detail, "Could not record an app's tool call");
                None
            }
        }
    }

    // INVARIANT: None when the robot has no session accepting work or finishing
    // it, so calls outside a session belong to no task.
    pub(super) async fn app_task(&self, caller: &Caller, robot_id: Uuid) -> Option<String> {
        let session: Option<RobotSession> = self
            .recording_answer(caller, RobotCall::get(robot_id, "/session"))
            .await?;
        let session = session?;
        match session.phase {
            SessionPhase::Active | SessionPhase::Ending { .. } => {
                Some(session_task(&CallingApp::of(&caller.actor), &session))
            }
            SessionPhase::Ended { .. } => None,
        }
    }

    async fn record_event(
        &self,
        caller: &Caller,
        robot_id: Uuid,
        task_id: &str,
        event_id: String,
        event: AgentHistoryPayload,
    ) {
        let Some(occurred_unix_nano) = now() else {
            return;
        };
        let event = AgentHistoryEvent {
            event_id,
            task_id: task_id.to_owned(),
            occurred_unix_nano,
            event,
        };
        let _: Option<Value> = self
            .recording_answer(caller, RobotCall::post(robot_id, "/history/events", &event))
            .await;
    }

    // WHY: The task starts at the app's first recorded call in the session.
    async fn start_app_task(&self, caller: &Caller, robot_id: Uuid, task_id: &str) {
        let path = format!("/history/tasks/{task_id}/events/0");
        let page: Option<AgentHistoryPage> = self
            .recording_answer(caller, RobotCall::get(robot_id, &path))
            .await;
        if page.is_some_and(|page| page.events.is_empty()) {
            let description = format!("{} used the robot", CallingApp::of(&caller.actor).name);
            // INVARIANT: One start per task. When parallel first calls both see an
            // empty task, the history store refuses the second start's reused id.
            let event_id = Uuid::new_v5(&TASK_NAMESPACE, format!("{task_id}\nstarted").as_bytes());
            self.record_event(
                caller,
                robot_id,
                task_id,
                event_id.to_string(),
                AgentHistoryPayload::TaskStarted { description },
            )
            .await;
        }
    }

    pub(super) async fn record_tool_call(
        &self,
        caller: &Caller,
        call: ToolCall,
        task_id: &str,
        result: &CallToolResult,
    ) {
        let Some(robot_id) = call.robot_id() else {
            return;
        };
        let is_error = result.is_error == Some(true);
        self.start_app_task(caller, robot_id, task_id).await;
        let event = AgentHistoryPayload::AppToolCall {
            app: CallingApp::of(&caller.actor).name,
            tool_call_id: call.id.clone(),
            tool: call.tool.name().to_owned(),
            arguments: without_connection_ids(call.arguments),
            result: without_connection_ids(recorded_result(result)),
            is_error,
        };
        self.record_event(caller, robot_id, task_id, Uuid::new_v4().to_string(), event)
            .await;
    }
}
