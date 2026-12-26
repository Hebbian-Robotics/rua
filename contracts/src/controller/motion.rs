//! The motion types clients send and read: commands, plans, orientations,
//! projections, inverse-kinematics results and control answers.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{PathLimited, PoseLimited};

/// Above this absolute normalized approach X, jaw yaw zero uses world Y.
pub const JAW_REFERENCE_SWITCH_APPROACH_X: f64 = 0.95;

/// A positive, finite joint speed in radians per second.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct JointSpeed(f64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidSpeed;

impl std::fmt::Display for InvalidSpeed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("A joint speed must be positive and finite")
    }
}

impl std::error::Error for InvalidSpeed {}

impl TryFrom<f64> for JointSpeed {
    type Error = InvalidSpeed;

    fn try_from(speed: f64) -> Result<Self, Self::Error> {
        Self::new(speed)
    }
}

impl From<JointSpeed> for f64 {
    fn from(speed: JointSpeed) -> Self {
        speed.radians_per_second()
    }
}

impl JointSpeed {
    /// # Errors
    /// Refuses zero, negative, and non-finite speeds.
    pub fn new(radians_per_second: f64) -> Result<Self, InvalidSpeed> {
        if radians_per_second.is_finite() && radians_per_second > 0.0 {
            Ok(Self(radians_per_second))
        } else {
            Err(InvalidSpeed)
        }
    }

    /// # Errors
    /// Refuses invalid default or maximum speeds.
    pub fn for_request(
        requested: Option<Self>,
        default: f64,
        maximum: f64,
    ) -> Result<Self, InvalidSpeed> {
        let speed = match requested {
            Some(speed) => speed,
            None => Self::new(default)?,
        };
        let cap = Self::new(maximum)?;
        Ok(Self(speed.0.min(cap.0)))
    }

    #[must_use]
    pub fn radians_per_second(self) -> f64 {
        self.0
    }
}

impl JsonSchema for JointSpeed {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "JointSpeed".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"title": "JointSpeed", "type": "number", "exclusiveMinimum": 0.0})
    }
}

/// A finite gripper joint target in radians.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct JawAngle(f64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidJawAngle;

impl std::fmt::Display for InvalidJawAngle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("A gripper goal must be finite")
    }
}

impl std::error::Error for InvalidJawAngle {}

impl TryFrom<f64> for JawAngle {
    type Error = InvalidJawAngle;

    fn try_from(radians: f64) -> Result<Self, Self::Error> {
        if radians.is_finite() {
            Ok(Self(radians))
        } else {
            Err(InvalidJawAngle)
        }
    }
}

impl From<JawAngle> for f64 {
    fn from(angle: JawAngle) -> Self {
        angle.radians()
    }
}

impl JawAngle {
    #[must_use]
    pub fn radians(self) -> f64 {
        self.0
    }
}

impl JsonSchema for JawAngle {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "JawAngle".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        f64::json_schema(generator)
    }
}

/// A normalized gripper target, from closed (0) to open (1).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct GripperOpening(f64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidGripperOpening;

impl std::fmt::Display for InvalidGripperOpening {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("A gripper opening must be a finite number from 0 (closed) to 1 (open)")
    }
}

impl std::error::Error for InvalidGripperOpening {}

impl TryFrom<f64> for GripperOpening {
    type Error = InvalidGripperOpening;

    fn try_from(opening: f64) -> Result<Self, Self::Error> {
        if (0.0..=1.0).contains(&opening) {
            Ok(Self(opening))
        } else {
            Err(InvalidGripperOpening)
        }
    }
}

impl From<GripperOpening> for f64 {
    fn from(opening: GripperOpening) -> Self {
        opening.0
    }
}

impl JsonSchema for GripperOpening {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "GripperOpening".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"title": "GripperOpening", "type": "number", "minimum": 0.0, "maximum": 1.0})
    }
}

/// Why a command was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RejectionReason {
    ControlGroupBusy,
    NotEnabled,
    // INVARIANT: An interlock was raised on the control group since the caller's `expected_revision`.
    StaleRevision,
    // INVARIANT: An interlock on the control group refuses motion.
    Interlocked,
    Faulted,
    InvalidTarget,
    StreamEnded,
    Unreachable,
    Malformed,
}

/// A replaceable destination within one live motion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LiveTarget {
    Joints {
        positions: Vec<f64>,
        gripper_angle: Option<JawAngle>,
    },
    /// Tool pose for a controller with a learned policy.
    LearnedPose {
        position: [f64; 3],
        quaternion: [f64; 4],
    },
}

/// Client to control group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Command {
    /// Run the preflight checks, then turn torque on holding the present pose.
    #[schemars(title = "EnableCommand")]
    Enable,
    /// Approve recovery of an interrupted control group after supporting it.
    #[schemars(title = "ApproveRecoveryCommand")]
    ApproveRecovery,
    /// Turn torque off, which drops the control group.
    #[schemars(title = "DisableCommand")]
    Disable,
    /// End the active motion and any queued commands, and hold where the control group is.
    #[schemars(title = "StopCommand")]
    Stop,
    /// Acknowledge a fault once feedback shows every motor healthy and disabled.
    #[schemars(title = "ClearFaultCommand")]
    ClearFault,
    /// Return to the rest pose and disable, as the server does when it shuts down.
    #[schemars(title = "ShutdownCommand")]
    Shutdown,
    /// Follow a planned path of straight joint-space segments between corners,
    /// starting from the pose the control group holds.
    #[schemars(title = "MoveCommand")]
    Move {
        /// What the client calls this kind of move (`move_to_pose`, ...).
        label: String,
        plan: CornerPlan,
        /// The speed the plan was made at, after clamping; recorded.
        joint_speed: JointSpeed,
        path_limited: Option<PathLimited>,
        pose_limited: Option<PoseLimited>,
    },
    /// Open one live motion. The returned command ID identifies every subsequent update.
    StartLiveMotion {
        target: LiveTarget,
        joint_speed: Option<JointSpeed>,
    },
    /// Replace the target without scheduling another movement. Sequence numbers start at one.
    UpdateLiveMotion {
        command_id: crate::CommandId,
        sequence: u64,
        target: LiveTarget,
    },
    /// Brake and hold. No later updates can extend this motion.
    FinishLiveMotion { command_id: crate::CommandId },
    /// Reach this tool pose with the learned policy and finish: the command ends
    /// once the tool has stayed within both tolerances and the control group has come to
    /// rest, or times out.
    #[schemars(title = "ReachPoseCommand")]
    ReachPose {
        /// What the client calls this kind of move (`move_to_pose`).
        label: String,
        position: [f64; 3],
        orientation: PoseOrientation,
    },
    /// Move the jaw to this angle (the URDF gripper joint's).
    #[schemars(title = "SetGripperCommand")]
    SetGripper {
        angle: JawAngle,
        joint_speed: Option<JointSpeed>,
    },
}

/// Continue through this configuration and optionally begin a jaw move.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq)]
pub struct PassThrough {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gripper_angle: Option<JawAngle>,
}

/// One straight run between corners, with where it is meant to end.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
pub struct Segment {
    /// Jaw target that must be reached before starting the path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_gripper_angle: Option<JawAngle>,
    /// Jaw target to apply after the joints settle at the final corner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_gripper_angle: Option<JawAngle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_through: Option<PassThrough>,
    pub label: String,
    pub corners: Vec<Vec<f64>>,
    /// Requested minimum duration for a section with exactly two corners.
    #[serde(default)]
    #[schemars(range(min = 0.0))]
    pub minimum_duration_seconds: Option<f64>,
    #[serde(default)]
    pub destination_position: Option<[f64; 3]>,
    #[serde(default)]
    pub destination_quaternion: Option<[f64; 4]>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
pub struct CornerPlan {
    pub segments: Vec<Segment>,
    #[schemars(range(min = 0.0))]
    pub peak_speed: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trajectory_limits: Option<TrajectoryLimits>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrajectoryLimits {
    pub acceleration_limit: f64,
    pub jerk_limit: f64,
}

impl TrajectoryLimits {
    #[must_use]
    pub fn is_valid_limit(value: f64) -> bool {
        value.is_finite() && value > 0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EffectiveMotionLimits {
    pub max_joint_speed: f64,
    pub max_joint_acceleration: f64,
    pub max_joint_jerk: f64,
}

impl EffectiveMotionLimits {
    #[must_use]
    pub fn new(speed: f64, limits: TrajectoryLimits) -> Self {
        Self {
            max_joint_speed: speed,
            max_joint_acceleration: limits.acceleration_limit,
            max_joint_jerk: limits.jerk_limit,
        }
    }
}

impl CornerPlan {
    #[must_use]
    pub fn is_continuous(&self) -> bool {
        self.segments
            .first()
            .is_some_and(|segment| segment.pass_through.is_some())
    }
}

/// One corner of a move: joints, or a tool pose solved for joints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Waypoint {
    #[schemars(title = "JointsWaypoint")]
    Joints { joints: Vec<f64> },
    #[schemars(title = "PoseWaypoint")]
    Pose {
        position: [f64; 3],
        orientation: PoseOrientation,
    },
}

/// What the control group is asked to run, and why it stops short of the target if it does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlannedMotion {
    pub plan: CornerPlan,
    pub path_limited: Option<PathLimited>,
    pub pose_limited: Option<PoseLimited>,
}

/// A named approach direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NamedApproach {
    /// World -Z.
    Down,
    /// World +X.
    Forward,
}

/// The direction the jaws point along: a named one, or a nonzero world direction.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Approach {
    Named(NamedApproach),
    #[schemars(title = "ApproachDirection")]
    Direction([f64; 3]),
}

/// A tool orientation as a client gives it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PoseOrientation {
    /// The approach direction and the jaw yaw about it.
    #[schemars(title = "GraspOrientation")]
    Grasp {
        approach: Approach,
        /// Jaw yaw in radians.
        jaw_yaw_radians: f64,
    },
    /// A raw quaternion, `[x, y, z, w]`.
    #[schemars(title = "QuaternionOrientation")]
    Quaternion { quaternion: [f64; 4] },
}

/// An orientation in the terms a pose takes it: the approach and the jaw yaw
/// about it, at full precision, in radians from 0 up to but excluding 2π, so
/// sending them back reproduces the rotation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolOrientation {
    pub approach: [f64; 3],
    #[schemars(range(min = 0.0), extend("exclusiveMaximum" = std::f64::consts::TAU))]
    pub jaw_yaw_radians: f64,
}

/// A run of jaw yaws the arm can or cannot take at a position and approach.
/// Radians follow the jaw yaw convention, from 0 up to 2π, in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JawYawRange {
    #[schemars(range(min = 0.0, max = std::f64::consts::TAU))]
    pub from_radians: f64,
    #[schemars(range(min = 0.0, max = std::f64::consts::TAU))]
    pub to_radians: f64,
    pub reachable: bool,
    pub reason: Option<String>,
}

/// Where the control group would put the tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectedPose {
    pub joints: Vec<f64>,
    pub position: [f64; 3],
    pub quaternion: [f64; 4],
    pub orientation: ToolOrientation,
    #[schemars(range(min = 0.0))]
    pub position_error_meters: f64,
    /// From the requested orientation; none when the solver chose it.
    #[schemars(range(min = 0.0))]
    pub orientation_error_radians: Option<f64>,
}

/// A usable projected pose, or why the preview could not produce one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectionOutcome {
    /// The best pose found, including an approximation when the target was not met.
    #[schemars(title = "ProjectedPoseOutcome")]
    Projected {
        pose: ProjectedPose,
        /// The solver or controller met the target without a path constraint.
        within_tolerance: bool,
        /// Why the target was not met; none when it was met within tolerance.
        reason: Option<String>,
    },
    /// The preview could not produce a usable pose.
    #[schemars(title = "UnavailableProjection")]
    Unavailable { reason: String },
}

/// The orientation the target asked for, so a caller that sent a quaternion
/// learns the approach and jaw yaw it stands for, and one that sent those gets
/// the quaternion to send instead.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RequestedOrientation {
    pub orientation: ToolOrientation,
    pub quaternion: [f64; 4],
}

/// The answer to a projection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PoseProjection {
    /// The planned IK move limits used by this preview.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-omit-when-none" = true))]
    pub effective_motion_limits: Option<EffectiveMotionLimits>,
    pub outcome: ProjectionOutcome,
    /// None for a position-only target the solver chose the orientation for.
    pub requested: Option<RequestedOrientation>,
    /// The jaw yaws the arm can take at the projected position and approach;
    /// empty when nothing was projected or the control group has no wrist roll.
    pub jaw_yaw_ranges: Vec<JawYawRange>,
    #[schemars(range(min = 0.0))]
    pub calculation_milliseconds: f64,
}

#[cfg(test)]
mod tests {
    use super::{GripperOpening, InvalidSpeed, JointSpeed};

    #[test]
    fn joint_speeds_are_valid_defaulted_preserved_and_capped() {
        let speed = JointSpeed::new(0.25).unwrap();
        assert_eq!(speed.radians_per_second(), 0.25);
        for invalid in [0.0, -0.1, f64::NAN, f64::INFINITY] {
            assert_eq!(JointSpeed::new(invalid), Err(InvalidSpeed));
        }
        assert_eq!(
            JointSpeed::for_request(None, 1.0, 2.0).map(JointSpeed::radians_per_second),
            Ok(1.0)
        );
        assert_eq!(
            JointSpeed::for_request(Some(JointSpeed::new(1.5).unwrap()), 1.0, 2.0)
                .map(JointSpeed::radians_per_second),
            Ok(1.5)
        );
        assert_eq!(
            JointSpeed::for_request(Some(JointSpeed::new(9.0).unwrap()), 1.0, 2.0)
                .map(JointSpeed::radians_per_second),
            Ok(2.0)
        );
        assert_eq!(JointSpeed::for_request(None, 0.0, 2.0), Err(InvalidSpeed));
        assert_eq!(
            JointSpeed::for_request(None, 1.0, f64::NAN),
            Err(InvalidSpeed)
        );
    }

    #[test]
    fn an_opening_accepts_the_closed_and_open_endpoints_as_wire_numbers() {
        for wire_value in ["0.0", "0.5", "1.0"] {
            let opening: GripperOpening = serde_json::from_str(wire_value).unwrap();
            assert_eq!(serde_json::to_string(&opening).unwrap(), wire_value);
        }
    }

    #[test]
    fn an_opening_rejects_values_outside_the_unit_interval() {
        for opening in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            assert!(GripperOpening::try_from(opening).is_err());
        }
        for wire_value in ["-0.1", "1.1"] {
            assert!(serde_json::from_str::<GripperOpening>(wire_value).is_err());
        }
    }
}
