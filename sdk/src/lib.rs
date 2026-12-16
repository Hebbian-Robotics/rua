//! An async client for a Hebbian robot-use server.
//!
//! [`RuaClient::connect`] opens a resumable HTTP event stream. The server executes
//! motion jobs and accepts immediate controls over HTTP with operation identifiers.
//! Wire types come from `hebbian-rua-contracts`, re-exported as [`contracts`].

#![warn(clippy::missing_errors_doc, clippy::missing_panics_doc)]

mod api;
mod authentication;
pub mod configuration;
mod connection;
mod error;
mod history_tool;
pub mod hosted;
mod interactive;
mod job_images;
mod response_format;
mod robot_location;
mod robot_tools;
pub use interactive::InteractiveJob;
mod server;
mod session;
pub mod telemetry;
mod transport;
mod units;

pub use hebbian_contracts as contracts;
pub use hebbian_contracts::{
    ArmCommand, CompiledJob, ExecutionTrace, Job, JobContinuation, JobRun, JobStep, RobotState,
};

pub use api::{RobotSelector, RuaApi};
pub use connection::RunUpdate;
pub use error::{Error, Result, http_detail};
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
    CameraJpeg, CommandOptions, ConnectOptions, DEFAULT_MEDIA_SERVER, DEFAULT_SERVER,
    JobContinuationOptions, JobRunHandle, JobSubmissionOptions, RetainedJobSubmissionOptions,
    RuaClient,
};

pub use units::{AngleUnit, LengthUnit};

mod tool_operations;
