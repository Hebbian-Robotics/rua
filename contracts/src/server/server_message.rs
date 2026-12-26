//! Events delivered over the server's HTTP event stream.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Frame, JobRun, LiveRun, RobotState, RunEvent, TraceSpan, UnixNanos};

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
    /// One frame from one control group's link.
    #[schemars(title = "ControlGroupFrame")]
    Frame {
        control_group: String,
        frame: Box<Frame>,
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
}
