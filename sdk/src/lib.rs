//! An async client for a Hebbian robot-use server.
//!
//! [`RuaClient::connect`] opens a resumable HTTP event stream and submits commands
//! over HTTP with operation identifiers. Acquire
//! the lease with [`RuaClient::acquire_lease`]; the [`LeaseGuard`] it returns carries every
//! command that moves an arm, while power, stop and reads stay on [`RuaClient`].
//! Wire types come from `hebbian-rua-contracts`, re-exported as [`contracts`].

#![warn(clippy::missing_errors_doc, clippy::missing_panics_doc)]

mod authentication;
mod connection;
mod error;
mod history_tool;
pub mod hosted;
mod job_images;
mod response_format;
mod robot_tools;
mod server;
mod transport;
mod units;

pub use hebbian_contracts as contracts;
pub use hebbian_contracts::{
    ArmCommand, CompiledJob, ExecutionTrace, Job, JobContinuation, JobRun, JobStep, RobotState,
};

pub use connection::RunUpdate;
pub use error::{Error, Result};
pub use history_tool::{HistoryTool, HistoryToolDefinition};
pub use job_images::{JobImage, JobImageBoundary, JobImageHistory};
pub use response_format::{
    ConciseOptions, concise_output, concise_response, concise_response_with, model_response,
};
pub use robot_tools::{
    RobotContext, RobotToolCall, RobotToolOutcome, RobotToolResult, RobotTools,
    normalize_robot_tool_arguments,
};
pub use server::{
    CameraJpeg, CommandOptions, ConnectOptions, DEFAULT_MEDIA_SERVER, DEFAULT_SERVER, JobRunHandle,
    JobSubmissionOptions, LeaseGuard, LeaseRequest, RuaClient,
};

pub use units::{AngleUnit, LengthUnit};

mod tool_operations;
