//! Tools the server offers to MCP apps, which choose a robot on every call.

use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTool {
    ListRobots,
    ObserveRobot,
}

impl McpTool {
    pub const ALL: [Self; 2] = [Self::ListRobots, Self::ObserveRobot];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ListRobots => "list_robots",
            Self::ObserveRobot => "observe_robot",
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
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::ListRobots => {
                "List the robots this account can use, with each robot's id, arms, cameras and readiness. Offline robots are included."
            }
            Self::ObserveRobot => {
                "Get one robot's current arm state and camera images without moving it. Optionally wait up to 10 seconds before observing."
            }
        }
    }

    /// JSON Schema for the tool's arguments.
    #[must_use]
    pub fn parameters(self) -> Value {
        crate::adapt_model_schema(match self {
            Self::ListRobots => schema_for!(McpListRobotsArguments),
            Self::ObserveRobot => schema_for!(McpObserveRobotArguments),
        })
    }
}
