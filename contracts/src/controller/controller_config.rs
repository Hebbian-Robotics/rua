use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{JawClosingAxis, SurfaceGuardConfig};

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelfCollisionConfig {
    /// Hulls may overlap this deeply before the pair counts as colliding.
    pub penetration_tolerance_meters: f64,
    /// Link contacts permitted without a geometry query, in either pair order.
    #[serde(default)]
    pub allowed_collision_pairs: Vec<[String; 2]>,
}

/// The jaw angles (the URDF gripper joint's) a gripper goal may ask for.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GripperLimits {
    /// The jaw angle at opening 0.
    pub closed_radians: f64,
    /// The jaw angle at opening 1.
    pub open_radians: f64,
    /// Within this of the target, the jaw has arrived.
    pub position_tolerance_radians: f64,
    /// Short of the target and still for this long, the jaw is holding something.
    pub contact_dwell_seconds: f64,
}

impl GripperLimits {
    /// # Errors
    /// The jaw must have finite travel and positive arrival and contact thresholds.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.closed_radians.is_finite()
            || !self.open_radians.is_finite()
            || self.minimum_radians() >= self.maximum_radians()
        {
            return Err("The gripper's range is empty or not finite");
        }
        if [self.position_tolerance_radians, self.contact_dwell_seconds]
            .iter()
            .any(|value| !value.is_finite() || *value <= 0.0)
        {
            return Err("Gripper position tolerance and contact dwell must be positive and finite");
        }
        Ok(())
    }

    #[must_use]
    pub fn minimum_radians(&self) -> f64 {
        self.closed_radians.min(self.open_radians)
    }

    #[must_use]
    pub fn maximum_radians(&self) -> f64 {
        self.closed_radians.max(self.open_radians)
    }

    /// The jaw angle for an opening from 0 (closed) to 1 (open).
    #[must_use]
    pub fn angle(&self, opening: f64) -> f64 {
        self.closed_radians + opening * (self.open_radians - self.closed_radians)
    }

    /// The opening, 0 closed to 1 open, at a jaw angle.
    #[must_use]
    pub fn opening(&self, angle: f64) -> f64 {
        (angle - self.closed_radians) / (self.open_radians - self.closed_radians)
    }
}

/// How planned motions are followed: the trajectory caps between corners, and
/// when a rest point has settled or the settle timeout passes outside tolerance.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MotionLimits {
    pub acceleration_limit: f64,
    pub jerk_limit: f64,
    pub settled_error_radians: f64,
    pub settle_dwell_seconds: f64,
    /// After the reference stops, how long the control group may take to come within
    /// `settled_error_radians` before the move ends as stopped short.
    pub settle_timeout_seconds: f64,
}

impl MotionLimits {
    #[must_use]
    pub fn trajectory_limits(&self) -> crate::TrajectoryLimits {
        crate::TrajectoryLimits {
            acceleration_limit: self.acceleration_limit,
            jerk_limit: self.jerk_limit,
        }
    }
}

/// How the guard process watches the control group if the controller stops: the timings of
/// the profile's `guard` section.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardConfig {
    /// Without a heartbeat for this long, the guard takes over.
    pub heartbeat_timeout_seconds: f64,
    /// How often the guard checks a hold it supervises.
    pub poll_seconds: f64,
    /// A supervised hold ends after this long, so an abandoned control group is never
    /// energized forever.
    pub hold_limit_seconds: f64,
}

/// What enabling checks: the control group must not move while it is checked and while torque
/// goes on, so a bumped or backdriven control group is refused rather than held in a new place.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnableChecks {
    /// The most any joint may move between the preflight and the pose enable holds.
    pub preflight_drift_limit_radians: f64,
    /// The most any joint may move while torque goes on.
    pub enable_drift_limit_radians: f64,
}

/// The registered pose policy selected by a profile or controller configuration.
pub type PolicyKind = crate::Identifier;

/// The learned pose policy, loaded from a model.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyConfig {
    pub kind: PolicyKind,
    pub reach_deadline_seconds: f64,
    pub settle_dwell_seconds: f64,
    pub settled_velocity_radians_per_second: f64,
    pub preview_lag_seconds: f64,
    pub onnx: String,
    /// A joint whose target the policy holds at the full lead while it moves no faster than
    /// the settled speed for longer than this has stalled, and the control group trips.
    pub stall_seconds: f64,
    /// The URDF link whose pose the policy tracks.
    pub tool_link: String,
    /// A reach has arrived when the tool is this close to the goal.
    pub position_tolerance_meters: f64,
    pub orientation_tolerance_radians: f64,
}

/// An external simulator connects to the control group's plant
/// socket (`NAME.plant.sock` in the socket directory) and drives time. See
/// `sim_plant.rs`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SimPlantConfig {
    /// How long the controller waits for the simulator to connect at startup.
    pub connect_timeout_seconds: f64,
    /// How long a simulator may take to answer one step before the control group trips.
    pub reply_timeout_seconds: f64,
    /// Whether simulated time follows the wall clock (the default, which the
    /// server's own timeouts assume), or runs as fast as the simulator replies,
    /// for batch runs without clients.
    #[serde(default = "default_real_time")]
    pub real_time: bool,
}

fn default_real_time() -> bool {
    true
}

/// A fixed placement of a control group's base: a position, and a turn about the world's
/// vertical axis.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BasePose {
    pub position_meters: [f64; 3],
    #[serde(default)]
    pub yaw_radians: f64,
}

impl BasePose {
    pub const IDENTITY: Self = Self {
        position_meters: [0.0; 3],
        yaw_radians: 0.0,
    };

    #[must_use]
    pub fn is_finite(self) -> bool {
        self.position_meters.into_iter().all(f64::is_finite) && self.yaw_radians.is_finite()
    }

    /// Place a fixed offset expressed in this base frame into the common frame.
    #[must_use]
    pub fn compose(self, offset: Self) -> Self {
        let [x, y, z] = self.position_meters;
        let [dx, dy, dz] = offset.position_meters;
        let (sin, cos) = self.yaw_radians.sin_cos();
        Self {
            position_meters: [x + cos * dx - sin * dy, y + sin * dx + cos * dy, z + dz],
            yaw_radians: self.yaw_radians + offset.yaw_radians,
        }
    }
}

/// The units used for the profile's effort feedback and limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EffortUnit {
    NewtonMetres,
    PercentOfRatedLoad,
}

/// Profile settings an external physics fixture needs to initialize its model.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SimulationModelConfig {
    pub effort_unit: EffortUnit,
    pub initial_joint_positions_radians: Option<Vec<f64>>,
    pub gripper_force_fraction: Option<f64>,
}

/// A controller backend selected by name, with settings validated by that backend.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BackendConfig {
    pub name: String,
    pub settings: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ControllerConfigInput {
    /// The robot description, and the joints the controller drives: the control group's in
    /// order, then the gripper's when it has one.
    pub urdf: String,
    pub driven_joints: Vec<String>,
    /// `None` when the profile turns the table guard off.
    pub surface_guard: Option<SurfaceGuardConfig>,
    /// `None` when the profile turns the self-collision check off.
    pub self_collision: Option<SelfCollisionConfig>,
    /// A registered controller backend with its own configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<BackendConfig>,
    /// `Some` when an external simulator is the plant, instead of the no-physics
    /// stand-in or the servos.
    #[serde(default)]
    pub sim_plant: Option<SimPlantConfig>,
    /// Physical settings for the profile's simulator model, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulation_model: Option<SimulationModelConfig>,
    /// Powered backends require drift checks before enabling torque.
    #[serde(default)]
    pub enable_checks: Option<EnableChecks>,
    /// Powered backends require a guard to supervise the controller.
    #[serde(default)]
    pub guard: Option<GuardConfig>,
    /// The URDF link whose pose a finished command reports as where the arm
    /// ended; without one, records carry joints only.
    #[serde(default)]
    pub tool_link: Option<String>,
    /// Arm joint whose positive rotation adds the same angle to jaw yaw while
    /// preserving the tool approach. Absent when the robot has no such model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jaw_yaw_roll_joint: Option<String>,
    /// Optional mapping between a joint-only group's coordinates and its commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_space: Option<crate::CommandSpace>,
    /// URDF root in the shared planning frame, fixed to the chassis on mobile robots.
    /// Inverse kinematics uses that frame. Omit at the origin of a standalone group.
    #[serde(default)]
    pub base_pose: Option<BasePose>,
    /// `None` when no policy is loaded; pose goals are then refused.
    #[serde(default)]
    pub policy: Option<PolicyConfig>,
    /// `None` when the control group has no gripper; gripper goals are then refused.
    #[serde(default)]
    pub gripper: Option<GripperLimits>,
    /// Where each run writes its cycle trace; always on, this is the only setting.
    #[serde(default = "default_trace_directory")]
    pub trace_directory: String,
    pub motion: MotionLimits,
    pub joint_count: usize,
    pub frequency_hertz: f64,
    pub loop_deadline_seconds: f64,
    pub lower_limits: Vec<f64>,
    pub upper_limits: Vec<f64>,
    pub joint_effort_limits: Vec<f64>,
    /// The servo's reported load per radian its target leads the measured joint, per joint,
    /// where the arm's servos report load in proportion to that lead (SO-101 STS3215).
    #[serde(default)]
    pub reported_load_percent_per_radian_of_lead: Option<Vec<f64>>,
    /// How long the servos take to follow a moving command: at commanded speed
    /// `v` a joint may trail it by `v * tracking_following_lag_seconds` on top
    /// of the static margin.
    pub tracking_following_lag_seconds: f64,
    /// The tracking error allowed with the command at rest, and the part of the
    /// allowance that does not scale with speed.
    pub tracking_static_margin_radians: f64,
    pub max_joint_speed: f64,
    pub default_joint_speed: f64,
    pub stream_goal_timeout_seconds: f64,
    pub joint_limit_recovery_tolerance_radians: f64,
    /// The tool-frame axis used to measure jaw yaw. Absent for joint-only control.
    pub jaw_closing_axis: Option<JawClosingAxis>,
    /// The robot as clients are told about it; none in a bare config.
    #[serde(default)]
    pub server: Option<RobotSetupDescription>,
}

impl ControllerConfigInput {
    /// Position limits in command and feedback order, in radians.
    #[must_use]
    pub fn joint_limits(&self) -> Vec<[f64; 2]> {
        self.lower_limits
            .iter()
            .zip(&self.upper_limits)
            .map(|(&lower, &upper)| [lower, upper])
            .collect()
    }

    #[must_use]
    pub fn has_group_clearance(&self) -> bool {
        self.base_pose.is_some() && self.self_collision.is_some()
    }

    #[must_use]
    pub fn is_planar_base(&self) -> bool {
        self.command_space
            .is_some_and(crate::CommandSpace::is_planar)
    }
}

/// Profile and joint layout for one control group.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RobotSetupDescription {
    pub robot: String,
    /// Layout, frames and orientation hints for a model.
    pub description: String,
    /// The control group's joints, without any control group prefix, in order.
    pub joint_names: Vec<String>,
    // WHY: The server retains the profile's unit without adding a second setting
    // to the serialized controller configuration or changing deployment identities.
    #[serde(skip)]
    pub effort_unit: Option<EffortUnit>,
}

#[must_use]
pub fn default_trace_directory() -> String {
    "traces/controller".to_owned()
}
