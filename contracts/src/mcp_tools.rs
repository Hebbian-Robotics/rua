//! Tools the server offers to MCP apps, which choose a robot on every call.

use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{JobScope, JobToolConfiguration, ModelPreviewCandidate, RobotToolCapability};

/// The longest wait accepted by [`McpObserveRobotArguments::wait_seconds`].
pub const MCP_MAX_OBSERVATION_WAIT_SECONDS: f64 = 10.0;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpListRobotsArguments {}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpObserveRobotArguments {
    /// A robot id returned by `list_robots`.
    pub robot_id: String,
    /// Wait this long before observing.
    #[serde(default)]
    #[schemars(range(min = 0.0, max = 10.0))]
    pub wait_seconds: f64,
}

const fn record_by_default() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpConnectRobotArguments {
    /// A robot id returned by `list_robots`.
    pub robot_id: String,
    /// Record the session if this call starts it. Some servers require recording.
    #[serde(default = "record_by_default")]
    pub record: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpDisconnectRobotArguments {
    /// A robot id returned by `list_robots`.
    pub robot_id: String,
    /// The `connection_id` returned by `connect_robot`.
    pub connection_id: String,
}

/// Arguments for a tool that needs a connection and acts on one control group.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpConnectedControlGroupArguments {
    /// A robot id returned by `list_robots`.
    pub robot_id: String,
    /// The `connection_id` returned by `connect_robot`.
    pub connection_id: String,
    /// A control group name from `list_robots`.
    pub control_group: String,
}

/// Arguments for a tool that works without a connection and acts on one control group.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpControlGroupArguments {
    /// A robot id returned by `list_robots`.
    pub robot_id: String,
    /// A control group name from `list_robots`.
    pub control_group: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpPreviewPoseArguments {
    /// A robot id returned by `list_robots`.
    pub robot_id: String,
    /// A control group name from `list_robots`.
    pub control_group: String,
    #[schemars(length(min = 1))]
    pub poses: Vec<ModelPreviewCandidate>,
}

/// The fields that `run_job` adds to the shared job arguments.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct McpJobTarget {
    /// A robot id returned by `list_robots`.
    pub robot_id: String,
    /// The `connection_id` returned by `connect_robot`.
    pub connection_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpJobRunArguments {
    /// A robot id returned by `list_robots`.
    pub robot_id: String,
    /// The `job_run_id` returned by `run_job` or `rehome_control_group`.
    pub job_run_id: String,
}

/// What an app should expect a tool to do before it asks the user to allow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpToolEffect {
    ReadsOnly,
    /// Changes something without moving or powering an control group.
    ChangesConnection,
    MakesSafe,
    MovesOrPowersControlGroup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTool {
    ListRobots,
    ObserveRobot,
    ConnectRobot,
    DisconnectRobot,
    PowerOnControlGroup,
    PowerOffControlGroup,
    PreviewPose,
    RunJob,
    GetJob,
    CancelJob,
    RehomeControlGroup,
    StopControlGroup,
}

/// The arguments and configuration of the MCP job tool.
#[must_use]
pub fn mcp_job_configuration() -> JobToolConfiguration {
    JobToolConfiguration {
        scope: JobScope::AnyControlGroup,
        ..JobToolConfiguration::default()
    }
}

#[expect(
    clippy::expect_used,
    reason = "The job configuration is fixed and covered by the tool contract test."
)]
fn shared_job_definition() -> crate::RobotToolDefinition {
    RobotToolCapability::Job(mcp_job_configuration())
        .definition()
        .expect("MCP job configuration")
}

fn job_parameters() -> Value {
    let mut parameters = shared_job_definition().parameters;
    let target = crate::adapt_model_schema(schema_for!(McpJobTarget));
    if let (Some(properties), Some(added)) = (
        parameters["properties"].as_object_mut(),
        target["properties"].as_object(),
    ) {
        properties.extend(added.clone());
    }
    parameters["required"] = json!(["robot_id", "connection_id", "purpose", "steps"]);
    parameters
}

impl McpTool {
    pub const ALL: [Self; 12] = [
        Self::ListRobots,
        Self::ObserveRobot,
        Self::ConnectRobot,
        Self::DisconnectRobot,
        Self::PowerOnControlGroup,
        Self::PowerOffControlGroup,
        Self::PreviewPose,
        Self::RunJob,
        Self::GetJob,
        Self::CancelJob,
        Self::RehomeControlGroup,
        Self::StopControlGroup,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ListRobots => "list_robots",
            Self::ObserveRobot => "observe_robot",
            Self::ConnectRobot => "connect_robot",
            Self::DisconnectRobot => "disconnect_robot",
            Self::PowerOnControlGroup => "power_on_control_group",
            Self::PowerOffControlGroup => "power_off_control_group",
            Self::PreviewPose => "preview_pose",
            Self::RunJob => "run_job",
            Self::GetJob => "get_job",
            Self::CancelJob => "cancel_job",
            Self::RehomeControlGroup => "rehome_control_group",
            Self::StopControlGroup => "stop_control_group",
        }
    }

    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.name() == name)
    }

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::ListRobots => "List robots",
            Self::ObserveRobot => "Observe a robot",
            Self::ConnectRobot => "Connect to a robot",
            Self::DisconnectRobot => "Disconnect from a robot",
            Self::PowerOnControlGroup => "Power on a control group",
            Self::PowerOffControlGroup => "Power off a control group",
            Self::PreviewPose => "Preview poses",
            Self::RunJob => "Move control groups",
            Self::GetJob => "Check a job",
            Self::CancelJob => "Cancel a job",
            Self::RehomeControlGroup => "Return a control group home",
            Self::StopControlGroup => "Stop a control group",
        }
    }

    #[must_use]
    pub const fn effect(self) -> McpToolEffect {
        match self {
            Self::ListRobots | Self::ObserveRobot | Self::PreviewPose | Self::GetJob => {
                McpToolEffect::ReadsOnly
            }
            Self::ConnectRobot | Self::DisconnectRobot => McpToolEffect::ChangesConnection,
            Self::CancelJob | Self::StopControlGroup => McpToolEffect::MakesSafe,
            Self::PowerOnControlGroup
            | Self::PowerOffControlGroup
            | Self::RunJob
            | Self::RehomeControlGroup => McpToolEffect::MovesOrPowersControlGroup,
        }
    }

    #[must_use]
    pub fn description(self) -> String {
        match self {
            Self::ListRobots => "List the robots this account can use, with each robot's id, control groups, cameras and readiness. Offline robots are included.".into(),
            Self::ObserveRobot => "Get one robot's current control group state and camera images without moving it. Optionally wait up to 10 seconds before observing.".into(),
            Self::ConnectRobot => "Connect to a robot before powering on or moving its control groups. Returns a connection_id for the other tools. Everyone connected shares one session, which ends after 30 minutes without use. Call this once, then reuse the connection_id.".into(),
            Self::DisconnectRobot => "Disconnect when the work is done. Power off the control groups first: disconnecting leaves a powered control group holding its position. The session continues while anyone else is connected.".into(),
            Self::PowerOnControlGroup => "Power on a control group's motors. The control group holds its present position. Needs a clear workspace around the control group.".into(),
            Self::PowerOffControlGroup => "Stop the control group, return it to its rest pose, then power off its motors. The control group moves. If it cannot reach its rest pose it stays powered and this is refused. Works without a connection.".into(),
            Self::PreviewPose => format!("{} Requires permission to control the robot.", RobotToolCapability::PreviewPose.description()),
            Self::RunJob => format!("{} Returns the result, or a job_run_id to pass to get_job if the job is still running after about 20 seconds. Never submit a job again to check on it.", RobotToolCapability::Job(mcp_job_configuration()).description()),
            Self::GetJob => "Get a job's progress or result. Waits up to about 20 seconds for a running job to finish.".into(),
            Self::CancelJob => "Cancel a running job. Its control groups stop and hold their position.".into(),
            Self::RehomeControlGroup => format!("{} Returns the result, or a job_run_id to pass to get_job if it is still running.", RobotToolCapability::Rehome.description()),
            Self::StopControlGroup => "Stop a control group's motion now and hold its position. The motors stay powered. Works without a connection.".into(),
        }
    }

    /// JSON Schema for the tool's arguments.
    #[must_use]
    pub fn parameters(self) -> Value {
        crate::adapt_model_schema(match self {
            Self::RunJob => return job_parameters(),
            Self::ListRobots => schema_for!(McpListRobotsArguments),
            Self::ObserveRobot => schema_for!(McpObserveRobotArguments),
            Self::ConnectRobot => schema_for!(McpConnectRobotArguments),
            Self::DisconnectRobot => schema_for!(McpDisconnectRobotArguments),
            Self::PowerOnControlGroup | Self::RehomeControlGroup => {
                schema_for!(McpConnectedControlGroupArguments)
            }
            Self::PowerOffControlGroup | Self::StopControlGroup => {
                schema_for!(McpControlGroupArguments)
            }
            Self::PreviewPose => schema_for!(McpPreviewPoseArguments),
            Self::GetJob | Self::CancelJob => schema_for!(McpJobRunArguments),
        })
    }
}
