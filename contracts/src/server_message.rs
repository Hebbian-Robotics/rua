//! Shared request and event models used by the server and generated SDKs.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    CommandAnswer, Frame, Job, JobRun, LiveRun, MoveArmsCommand, PreviewAnswer, PreviewPose,
    RobotCommand, RobotState, RunEvent, TraceContext, TraceSpan, UnixNanos,
};

/// Shared client request models used by SDK command and telemetry helpers.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientMessage {
    /// Submit an ordered job.
    #[schemars(title = "StartJob")]
    StartJob {
        request_id: Option<String>,
        job: Job,
        #[serde(default)]
        expected_revisions: BTreeMap<String, u64>,
    },
    /// Cancel a job by its identifier.
    #[schemars(title = "CancelJobRun")]
    CancelJobRun {
        request_id: Option<String>,
        job_run_id: String,
    },
    /// The first message: the last sequence number seen per arm, for the arms
    /// to resume; the others start from a snapshot.
    #[schemars(title = "ClientHello")]
    Hello {
        #[serde(default)]
        resume_after: BTreeMap<String, u64>,
        /// The last run sequence number seen; without one, the run telemetry
        /// stream starts at its newest record.
        #[serde(default)]
        run_after: Option<u64>,
    },
    /// A command for one arm, answered by `command_answer`. A stop can bypass
    /// earlier requests.
    #[schemars(title = "ControllerArmCommand")]
    Command {
        #[serde(default)]
        request_id: Option<String>,
        arm: String,
        command: RobotCommand,
        /// The caller's trace context; the command's record carries it.
        #[serde(default)]
        trace_context: Option<TraceContext>,
        /// Refuse the command as `stale_revision` if the arm's revision moved on.
        #[serde(default)]
        expected_revision: Option<u64>,
    },
    /// Move several arms together, answered by `command_answer`.
    #[schemars(title = "MoveArms")]
    MoveArms {
        #[serde(default)]
        request_id: Option<String>,
        command: MoveArmsCommand,
        /// The caller's trace context; each arm's record carries it.
        #[serde(default)]
        trace_context: Option<TraceContext>,
        /// Per arm: refuse the move as `stale_revision` if that arm's revision
        /// moved on.
        #[serde(default)]
        expected_revisions: BTreeMap<String, u64>,
    },
    /// Where an arm would take the tool toward a pose, answered by
    /// `preview_answer`; nothing moves.
    #[schemars(title = "Preview")]
    Preview {
        #[serde(default)]
        request_id: Option<String>,
        arm: String,
        pose: PreviewPose,
    },
    /// An event from a model loop, for the viewer's live run.
    #[schemars(title = "RunEventMessage")]
    RunEvent { event: RunEvent },
    /// Trace spans from a model loop: running ones as they start, then finished.
    #[schemars(title = "RunSpansMessage")]
    RunSpans { spans: Vec<TraceSpan> },
}

/// Initial event-stream snapshot with server and run replay cursors.
#[derive(Debug, Serialize, Deserialize)]
pub struct ServerEventSnapshot<Item> {
    pub server_instance_id: String,
    pub sequence: u64,
    pub run_sequence: u64,
    pub items: Vec<Item>,
}

/// Server event and result models shared with SDKs.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServerMessage {
    #[schemars(title = "JobAccepted")]
    JobAccepted {
        request_id: Option<String>,
        job_run_id: String,
    },
    /// The first message: the arms this controller serves.
    #[schemars(title = "ServerHello")]
    Hello { arms: Vec<String> },
    /// One frame from one arm's link.
    #[schemars(title = "ArmFrame")]
    Frame { arm: String, frame: Box<Frame> },
    /// The answer to `command` or `move_arms`.
    #[schemars(title = "CommandAnswerMessage")]
    CommandAnswer {
        request_id: Option<String>,
        answer: CommandAnswer,
    },
    /// The answer to `preview`.
    #[schemars(title = "PreviewAnswerMessage")]
    PreviewAnswer {
        request_id: Option<String>,
        answer: PreviewAnswer,
    },
    /// The server, ten times a second.
    #[schemars(title = "StateMessage")]
    State { state: Box<RobotState> },
    /// Current or most recent job, sent on connection and when it changes.
    #[schemars(title = "JobRunState")]
    JobRunState { job_run: Option<JobRun> },
    /// An event a model loop reported, as the server received it.
    #[schemars(title = "RunEventRecord")]
    RunEvent {
        seq: u64,
        received_unix_nano: UnixNanos,
        event: RunEvent,
    },
    /// A span as a model loop reported it; every revision arrives, unlike the
    /// retained spans in `run`.
    #[schemars(title = "RunSpanRecord")]
    RunSpan {
        seq: u64,
        received_unix_nano: UnixNanos,
        span: TraceSpan,
    },
    /// The run cursor fell out of the retained records, or is ahead of them:
    /// records after it up to `oldest_retained` are lost. The stream continues
    /// after `newest`.
    #[schemars(title = "RunResync")]
    RunResync { oldest_retained: u64, newest: u64 },
    /// The model loop's telemetry, whenever it changed.
    #[schemars(title = "RunMessage")]
    Run { run: Box<LiveRun> },
    /// A message the server could not act on; the connection stays open.
    #[schemars(title = "Refused")]
    Refused {
        request_id: Option<String>,
        detail: String,
    },
}
