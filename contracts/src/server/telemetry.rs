//! A model loop's live telemetry: unix timestamps, trace
//! spans, plan, notes, usage and the typed run events.

use crate::UnixNanos;
use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Maximum number of run events and spans the server can replay per connection.
pub const MAX_RUN_REPLAY_RECORDS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub enum SpanStatusCode {
    #[default]
    #[serde(rename = "STATUS_CODE_UNSET")]
    Unset,
    #[serde(rename = "STATUS_CODE_OK")]
    Ok,
    #[serde(rename = "STATUS_CODE_ERROR")]
    Error,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
pub struct SpanStatus {
    #[serde(default)]
    pub code: SpanStatusCode,
    #[serde(default)]
    pub message: Option<String>,
}

/// One span of a model loop's trace, in OpenTelemetry's terms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TraceSpan {
    pub trace_id: String,
    pub span_id: String,
    #[serde(default)]
    pub parent_span_id: Option<String>,
    pub name: String,
    pub start_time_unix_nano: UnixNanos,
    pub end_time_unix_nano: UnixNanos,
    #[serde(default)]
    pub attributes: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub status: SpanStatus,
}

impl TraceSpan {
    /// A span still running, which the viewer draws up to now.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.attributes.get("hebbian.active") == Some(&serde_json::Value::Bool(true))
    }

    #[must_use]
    pub fn is_run(&self) -> bool {
        self.attributes.get("hebbian.kind") == Some(&serde_json::Value::from("run"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    Pending,
    Active,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlanStep {
    pub text: String,
    pub status: PlanStepStatus,
}

/// A model run's token use so far.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunUsage {
    pub run_id: String,
    pub turns: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
}

/// What the model keeps in mind: its task, its plan and its notes.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
pub struct RunMemory {
    pub task: Option<String>,
    pub plan: Option<Vec<PlanStep>>,
    pub notes: Vec<String>,
}

/// A run event the server acts on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KnownRunEvent {
    #[schemars(title = "RunStartedEvent")]
    RunStarted {
        #[serde(default)]
        task: Option<String>,
    },
    #[schemars(title = "PlanUpdateEvent")]
    PlanUpdate { steps: Vec<PlanStep> },
    #[schemars(title = "NotesUpdateEvent")]
    NotesUpdate { notes: Vec<String> },
    #[schemars(title = "UsageUpdateEvent")]
    UsageUpdate { usage: RunUsage },
}

/// An event a model loop reports: one the server acts on, or any other kept
/// as it came.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RunEvent {
    Known(KnownRunEvent),
    Other(serde_json::Value),
}

/// A set of model-loop trace span updates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunSpansRequest {
    pub spans: Vec<TraceSpan>,
}

/// The model loop's live telemetry, as the viewer draws it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
pub struct LiveRun {
    pub revision: u64,
    pub spans: Vec<TraceSpan>,
    pub usage: Option<RunUsage>,
    pub memory: RunMemory,
}

/// One durable event reported by an agent harness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentHistoryEvent {
    pub event_id: String,
    pub task_id: String,
    pub occurred_unix_nano: UnixNanos,
    pub event: AgentHistoryPayload,
}

/// Stored task starts can carry a `record` choice from before sessions owned
/// recording, so unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentHistoryPayload {
    #[schemars(title = "AgentTaskStarted")]
    TaskStarted {
        description: String,
    },
    #[schemars(title = "AgentModelTurn")]
    ModelTurn {
        turn_id: String,
        provider: String,
        model: String,
        provider_response_id: Option<String>,
        settings: serde_json::Value,
        input: serde_json::Value,
        output: serde_json::Value,
        reasoning_summary: Option<String>,
        #[serde(default)]
        tool_calls: Vec<AgentToolCall>,
    },
    #[schemars(title = "AgentToolResult")]
    ToolResult {
        turn_id: String,
        tool_call_id: String,
        result: serde_json::Value,
    },
    #[schemars(title = "AgentTaskFinished")]
    TaskFinished {
        outcome: TaskOutcome,
        detail: Option<String>,
    },
    /// An app such as Claude called one of this server's tools. The app runs its
    /// own model, so the server records each call and its result without a turn.
    #[schemars(title = "AppToolCall")]
    AppToolCall {
        /// The app's name: its product for a recognized hosted app, otherwise the
        /// name it registered with.
        app: String,
        tool_call_id: String,
        tool: String,
        arguments: serde_json::Value,
        result: serde_json::Value,
        is_error: bool,
    },
}

/// An event read back from history. Servers can record kinds this client does
/// not know yet; those keep their stored payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoredAgentHistoryEvent {
    pub event_id: String,
    pub task_id: String,
    pub occurred_unix_nano: UnixNanos,
    pub event: StoredAgentHistoryPayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum StoredAgentHistoryPayload {
    Known(AgentHistoryPayload),
    Unknown(UnknownAgentHistoryPayload),
}

/// A kind of agent event this client does not know, with its stored fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UnknownAgentHistoryPayload {
    pub kind: String,
    #[serde(flatten)]
    pub fields: serde_json::Map<String, serde_json::Value>,
}

impl From<AgentHistoryEvent> for StoredAgentHistoryEvent {
    fn from(event: AgentHistoryEvent) -> Self {
        Self {
            event_id: event.event_id,
            task_id: event.task_id,
            occurred_unix_nano: event.occurred_unix_nano,
            event: StoredAgentHistoryPayload::Known(event.event),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AgentToolCall {
    pub tool_call_id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskOutcome {
    Succeeded,
    Failed,
    Abandoned,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentHistoryPage {
    pub events: Vec<StoredAgentHistoryEvent>,
    /// Pass this cursor as the next page's after value.
    pub next_after: Option<String>,
}
