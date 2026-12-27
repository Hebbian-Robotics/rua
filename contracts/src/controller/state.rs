use crate::{BasePose, IkFailure, Interlock, UnixNanos};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SurfaceGuardConfig {
    pub surface_height_meters: f64,
    pub leeway_meters: f64,
}

/// Where the control group stood, as measured, when it settled at the end of a segment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Checkpoint {
    pub label: String,
    pub measured_joints: Vec<f64>,
    pub destination_position: Option<[f64; 3]>,
    pub destination_quaternion: Option<[f64; 4]>,
}

/// The tool-frame axis the gripper's jaws close along.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum JawClosingAxis {
    X,
    Y,
}

/// The world axis jaw yaw zero is projected from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JawYawReference {
    WorldX,
    WorldY,
}

/// A tool orientation in grasp terms: where the jaws
/// point, how far that is from straight down, and the jaw yaw about it. With a
/// target, also how far the orientation is from it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OrientationSummary {
    pub approach: [f64; 3],
    #[schemars(range(min = 0.0, max = std::f64::consts::PI))]
    pub radians_from_down: f64,
    #[schemars(range(min = 0.0), extend("exclusiveMaximum" = std::f64::consts::TAU))]
    pub jaw_yaw_radians: f64,
    pub jaw_yaw_reference: JawYawReference,
    pub goal: Option<GoalComparison>,
}

/// How an orientation compares with the one it was sent toward. Each jaw yaw
/// names its own reference: a change of reference near the switch is not a
/// physical error.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GoalComparison {
    #[schemars(range(min = 0.0), extend("exclusiveMaximum" = std::f64::consts::TAU))]
    pub jaw_yaw_radians: f64,
    pub jaw_yaw_reference: JawYawReference,
    #[schemars(range(min = 0.0, max = std::f64::consts::PI))]
    pub approach_error_radians: f64,
    #[schemars(range(min = 0.0, max = std::f64::consts::PI))]
    pub orientation_error_radians: f64,
}

/// The tool's pose at some joints, in the server's world frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PoseDescription {
    pub position: [f64; 3],
    pub quaternion: [f64; 4],
    pub orientation: OrientationSummary,
    /// Each joint's origin, then the tool's: the points a viewer draws the control group through.
    pub model_points: Vec<[f64; 3]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ControllerKind {
    Joints,
    Ik,
    Policy,
}

/// Static actuator access selected by the plant owner, independent of live torque state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlantAccess {
    ObservationOnly,
    Commandable,
}

/// Where the control group stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ControlGroupMode {
    /// Torque off; only `enable` is accepted.
    Disabled,
    /// Torque on, holding between commands.
    Holding,
    /// Following a motion or a stream.
    Moving,
    /// Powered off after a hard fault; refuses everything until `clear_fault`.
    Faulted,
    /// The bus stopped answering: torque is off as far as the bus allowed, and
    /// the port is opened again every second. Refuses everything meanwhile.
    Disconnected,
    /// The bus answers again, set up as at startup, with torque off. Nothing
    /// resumes on its own: as when disabled, only `enable` is accepted.
    Reconnected,
}

impl ControlGroupMode {
    /// Torque off, ready for `enable`.
    #[must_use]
    pub fn accepts_enable(self) -> bool {
        matches!(self, Self::Disabled | Self::Reconnected)
    }

    /// Refusing every command: faulted, or waiting for the bus to come back.
    #[must_use]
    pub fn refuses_everything(self) -> bool {
        matches!(self, Self::Faulted | Self::Disconnected)
    }
}

/// How a command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutcome {
    Completed,
    // INVARIANT: The client asked it to stop, or the control group was disabled.
    Stopped,
    // INVARIANT: A safety limit tripped; the control group stopped and holds where it was.
    Tripped,
    // INVARIANT: It ran past its budget; the control group holds where it is.
    TimedOut,
    // INVARIANT: A planned motion came to rest short of its target, outside the settled
    // tolerance, and was no longer closing on it; `achieved` has each joint's error.
    StoppedShort,
    // INVARIANT: A new command replaced it while it was only settling; `achieved` has the
    // error at that moment.
    Superseded,
    // INVARIANT: A hard fault: the motors were powered off at once.
    Faulted,
    // INVARIANT: Communication was lost; the control group may have continued toward its last goal.
    Interrupted,
    // INVARIANT: A command failed. Its phase records whether it ran.
    Failed,
}

/// A move cut short where its straight joint path would first fold the control group into
/// itself or drive it down into the table: the plan's target is the last clear
/// sample before that, not what was asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PathLimited {
    pub reason: String,
}

/// A pose move whose target no joints reach exactly, run to the closest pose the
/// solver found instead: the plan's target is that pose, not what was asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PoseLimited {
    /// The waypoint the move stops at, counted from 0; later waypoints are left out.
    pub waypoint: usize,
    pub reason: IkFailure,
    /// From the closest pose's tool position to the requested one.
    #[schemars(range(min = 0.0))]
    pub position_shortfall_meters: f64,
    /// From the closest pose's orientation to the requested one.
    #[schemars(range(min = 0.0))]
    pub orientation_shortfall_radians: f64,
    /// The shortfall and the closest pose's tool position in millimetres, then what
    /// would be reachable exactly instead, in the terms a pose takes.
    pub advice: String,
}

/// Whether the control group ended where the command was aimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Reached,
    /// The control group reached an adjusted pose or path target.
    Limited,
    // INVARIANT: Rest outside the settled tolerance, no longer closing on the target.
    StoppedShort,
    Partial,
    NotStarted,
}

/// Where the control group was, measured, when a command ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Achieved {
    pub sampled_at: f64,
    pub joints: Vec<f64>,
    /// The tool pose at `joints`; absent when the controller has no tool link.
    pub position: Option<[f64; 3]>,
    pub quaternion: Option<[f64; 4]>,
    #[schemars(range(min = 0.0))]
    pub joint_error_radians: Option<f64>,
    /// Each joint's absolute distance from the target joints.
    pub joint_errors_radians: Option<Vec<f64>>,
    #[schemars(range(min = 0.0))]
    pub position_error_meters: Option<f64>,
    #[schemars(range(min = 0.0))]
    pub orientation_error_radians: Option<f64>,
    /// The tool orientation in grasp terms, against the target's when there is one.
    pub orientation: Option<OrientationSummary>,
}

/// The caller's W3C trace context for a command, so a recorder can make the
/// command's span a child of the caller's span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TraceContext {
    /// `00-<trace id>-<parent span id>-<flags>`.
    pub traceparent: String,
    #[serde(default)]
    pub tracestate: Option<String>,
}

/// The target pose or streamed goal in the server world frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandPose {
    pub position: [f64; 3],
    pub quaternion: [f64; 4],
}

/// State-changing commands with no position target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ControlAction {
    Enable,
    Disable,
    ApproveRecovery,
    ClearFault,
    Stop,
    Shutdown,
}

/// Data specific to the command the controller accepted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RecordedCommand {
    #[schemars(title = "RecordedMove")]
    Move {
        destination_joints: Vec<f64>,
        destination_position: Option<[f64; 3]>,
        destination_quaternion: Option<[f64; 4]>,
        joint_speed: f64,
        /// The effective trajectory caps at admission.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("x-omit-when-none" = true))]
        effective_motion_limits: Option<crate::EffectiveMotionLimits>,
        path_limited: Option<PathLimited>,
        pose_limited: Option<PoseLimited>,
        synchronized_move_id: Option<String>,
    },
    #[schemars(title = "RecordedPolicyReach")]
    PolicyReach { goal_pose: CommandPose },
    #[schemars(title = "RecordedJointStream")]
    JointStream {
        goal_joints: Vec<f64>,
        joint_speed: f64,
    },
    #[schemars(title = "RecordedPoseStream")]
    PoseStream { goal_pose: CommandPose },
    #[schemars(title = "RecordedGripper")]
    Gripper {
        target_angle_radians: f64,
        joint_speed: f64,
        /// The motion or joint stream that owns this jaw command, if any.
        stream_command_id: Option<crate::CommandId>,
    },
    #[schemars(title = "RecordedControl")]
    Control { action: ControlAction },
}

/// Server identifier for one accepted command and its subsequent records.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
#[schemars(inline)]
pub struct CommandId(String);

impl CommandId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for CommandId {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl std::borrow::Borrow<str> for CommandId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl From<String> for CommandId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for CommandId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl std::fmt::Display for CommandId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One command, from acceptance to its end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandRecord {
    pub command_id: crate::CommandId,
    /// A readable description, including the originating operation's name.
    pub label: String,
    pub accepted_unix_nano: UnixNanos,
    pub command: RecordedCommand,
    pub phase: CommandPhase,
    pub checkpoints: Vec<Checkpoint>,
    pub trace_context: Option<TraceContext>,
}

/// How a gripper command ended, in the jaw's own angle. The controller sees where the jaw
/// stopped, not what stopped it, so it cannot tell a held object from a blocked jaw.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GripperResult {
    /// The jaw arrived at the angle it was asked for.
    Reached { measured_angle_radians: f64 },
    /// The jaw stopped short of its target and stayed there: it closed on something,
    /// was blocked opening, or its target was clipped to the jaw's range.
    StoppedShort {
        measured_angle_radians: f64,
        target_angle_radians: f64,
    },
}

impl GripperResult {
    /// The human-readable form kept in [`CommandCompletion::detail`].
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Reached {
                measured_angle_radians,
            } => format!("Reached {measured_angle_radians:.3} rad"),
            Self::StoppedShort {
                measured_angle_radians,
                target_angle_radians,
            } => format!(
                "Stopped at {measured_angle_radians:.3} rad short of {target_angle_radians:.3}: holding an object or blocked"
            ),
        }
    }
}

/// A command outcome established by the controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum KnownCommandOutcome {
    Completed,
    Stopped,
    Tripped,
    TimedOut,
    StoppedShort,
    Superseded,
    Faulted,
    Failed,
}

impl From<KnownCommandOutcome> for CommandOutcome {
    fn from(outcome: KnownCommandOutcome) -> Self {
        match outcome {
            KnownCommandOutcome::Completed => Self::Completed,
            KnownCommandOutcome::Stopped => Self::Stopped,
            KnownCommandOutcome::Tripped => Self::Tripped,
            KnownCommandOutcome::TimedOut => Self::TimedOut,
            KnownCommandOutcome::StoppedShort => Self::StoppedShort,
            KnownCommandOutcome::Superseded => Self::Superseded,
            KnownCommandOutcome::Faulted => Self::Faulted,
            KnownCommandOutcome::Failed => Self::Failed,
        }
    }
}

impl CommandOutcome {
    #[must_use]
    pub fn known(self) -> Option<KnownCommandOutcome> {
        Some(match self {
            Self::Completed => KnownCommandOutcome::Completed,
            Self::Stopped => KnownCommandOutcome::Stopped,
            Self::Tripped => KnownCommandOutcome::Tripped,
            Self::TimedOut => KnownCommandOutcome::TimedOut,
            Self::StoppedShort => KnownCommandOutcome::StoppedShort,
            Self::Superseded => KnownCommandOutcome::Superseded,
            Self::Faulted => KnownCommandOutcome::Faulted,
            Self::Failed => KnownCommandOutcome::Failed,
            Self::Interrupted => return None,
        })
    }
}

/// The command was stopped or failed before it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotStartedOutcome {
    Stopped,
    Failed,
}

/// The outcome and timestamp for a command with a known end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CommandCompletion {
    pub finished_unix_nano: UnixNanos,
    pub outcome: KnownCommandOutcome,
    pub detail: Option<String>,
    /// How a gripper command ended, when jaw feedback was available.
    pub gripper: Option<GripperResult>,
}

/// Evidence of how an accepted command ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandPhase {
    /// Accepted and awaiting a terminal result.
    #[schemars(title = "PendingCommand")]
    Pending,
    #[schemars(title = "CommandNotStarted")]
    NotStarted {
        finished_unix_nano: UnixNanos,
        outcome: NotStartedOutcome,
        detail: Option<String>,
    },
    #[schemars(title = "FinishedCommand")]
    Finished {
        completion: CommandCompletion,
        achieved: Option<Box<Achieved>>,
    },
    /// Control was interrupted and the final control group position could not be confirmed.
    #[schemars(title = "CommandOutcomeUnknown")]
    OutcomeUnknown {
        finished_unix_nano: UnixNanos,
        detail: Option<String>,
    },
}

impl CommandRecord {
    #[must_use]
    pub fn new(
        command_id: crate::CommandId,
        label: &str,
        accepted_unix_nano: UnixNanos,
        command: RecordedCommand,
    ) -> Self {
        Self {
            command_id,
            label: label.to_owned(),
            accepted_unix_nano,
            command,
            phase: CommandPhase::Pending,
            checkpoints: Vec::new(),
            trace_context: None,
        }
    }

    #[must_use]
    pub fn outcome(&self) -> Option<CommandOutcome> {
        match &self.phase {
            CommandPhase::Pending => None,
            CommandPhase::Finished { completion, .. } => Some(completion.outcome.into()),
            CommandPhase::NotStarted { outcome, .. } => Some(match outcome {
                NotStartedOutcome::Stopped => CommandOutcome::Stopped,
                NotStartedOutcome::Failed => CommandOutcome::Failed,
            }),
            CommandPhase::OutcomeUnknown { .. } => Some(CommandOutcome::Interrupted),
        }
    }

    #[must_use]
    pub fn finished_unix_nano(&self) -> Option<UnixNanos> {
        match &self.phase {
            CommandPhase::Pending => None,
            CommandPhase::NotStarted {
                finished_unix_nano, ..
            }
            | CommandPhase::OutcomeUnknown {
                finished_unix_nano, ..
            } => Some(*finished_unix_nano),
            CommandPhase::Finished { completion, .. } => Some(completion.finished_unix_nano),
        }
    }

    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        match &self.phase {
            CommandPhase::Pending => None,
            CommandPhase::NotStarted { detail, .. }
            | CommandPhase::OutcomeUnknown { detail, .. } => detail.as_deref(),
            CommandPhase::Finished { completion, .. } => completion.detail.as_deref(),
        }
    }

    #[must_use]
    pub fn is_pending(&self) -> bool {
        matches!(self.phase, CommandPhase::Pending)
    }

    #[must_use]
    pub fn was_limited(&self) -> bool {
        matches!(
            &self.command,
            RecordedCommand::Move {
                path_limited: Some(_),
                ..
            } | RecordedCommand::Move {
                pose_limited: Some(_),
                ..
            }
        )
    }

    #[must_use]
    pub fn synchronized_move_id(&self) -> Option<&str> {
        match &self.command {
            RecordedCommand::Move {
                synchronized_move_id,
                ..
            } => synchronized_move_id.as_deref(),
            RecordedCommand::PolicyReach { .. }
            | RecordedCommand::JointStream { .. }
            | RecordedCommand::PoseStream { .. }
            | RecordedCommand::Gripper { .. }
            | RecordedCommand::Control { .. } => None,
        }
    }

    #[must_use]
    pub fn destination_joints(&self) -> Option<&[f64]> {
        match &self.command {
            RecordedCommand::Move {
                destination_joints, ..
            } => Some(destination_joints),
            RecordedCommand::PolicyReach { .. }
            | RecordedCommand::JointStream { .. }
            | RecordedCommand::PoseStream { .. }
            | RecordedCommand::Gripper { .. }
            | RecordedCommand::Control { .. } => None,
        }
    }

    #[must_use]
    pub fn destination_position(&self) -> Option<[f64; 3]> {
        match &self.command {
            RecordedCommand::Move {
                destination_position,
                ..
            } => *destination_position,
            RecordedCommand::PolicyReach { goal_pose } => Some(goal_pose.position),
            RecordedCommand::JointStream { .. }
            | RecordedCommand::PoseStream { .. }
            | RecordedCommand::Gripper { .. }
            | RecordedCommand::Control { .. } => None,
        }
    }

    #[must_use]
    pub fn destination_quaternion(&self) -> Option<[f64; 4]> {
        match &self.command {
            RecordedCommand::Move {
                destination_quaternion,
                ..
            } => *destination_quaternion,
            RecordedCommand::PolicyReach { goal_pose } => Some(goal_pose.quaternion),
            RecordedCommand::JointStream { .. }
            | RecordedCommand::PoseStream { .. }
            | RecordedCommand::Gripper { .. }
            | RecordedCommand::Control { .. } => None,
        }
    }

    #[must_use]
    pub fn achieved(&self) -> Option<&Achieved> {
        match &self.phase {
            CommandPhase::Finished { achieved, .. } => achieved.as_deref(),
            CommandPhase::Pending
            | CommandPhase::NotStarted { .. }
            | CommandPhase::OutcomeUnknown { .. } => None,
        }
    }

    #[must_use]
    pub fn goal_status(&self) -> Option<GoalStatus> {
        self.destination_joints()?;
        match self.phase {
            CommandPhase::Pending | CommandPhase::OutcomeUnknown { .. } => None,
            CommandPhase::NotStarted { .. } => Some(GoalStatus::NotStarted),
            CommandPhase::Finished { ref completion, .. } => Some(match completion.outcome {
                KnownCommandOutcome::Completed if self.was_limited() => GoalStatus::Limited,
                KnownCommandOutcome::Completed => GoalStatus::Reached,
                KnownCommandOutcome::StoppedShort => GoalStatus::StoppedShort,
                KnownCommandOutcome::Stopped
                | KnownCommandOutcome::Tripped
                | KnownCommandOutcome::TimedOut
                | KnownCommandOutcome::Superseded
                | KnownCommandOutcome::Faulted
                | KnownCommandOutcome::Failed => GoalStatus::Partial,
            }),
        }
    }
}

/// A command record and the control group it belongs to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ControlGroupRecord {
    pub control_group: String,
    pub record: CommandRecord,
}

/// Why automatic recovery stopped, including motors found without torque.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ControlGroupRecoveryIssue {
    pub motors_without_torque: Vec<u8>,
    pub detail: String,
}

/// A named arm joint origin fixed in the server world frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FixedJointOrigin {
    /// Joint name as listed in server state.
    pub joint: String,
    /// Origin in the shared planning frame, in metres.
    pub origin_meters: [f64; 3],
}

/// One control group as clients see it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ControlGroupState {
    pub control_group: String,
    /// The profile name, absent for a bare controller configuration.
    pub profile: Option<String>,
    /// What a model is told about this robot: layout, frames, reach.
    pub description: Option<String>,
    /// Names in measurement and command order for this group.
    pub joint_names: Vec<String>,
    /// None when the profile turns the table guard off.
    pub surface_guard: Option<SurfaceGuardConfig>,
    /// The tool-frame axis the jaws close along, absent for joint-only control.
    pub jaw_closing_axis: Option<JawClosingAxis>,
    /// Maximum joint speed for this group, in radians per second.
    pub max_joint_speed: f64,
    /// URDF root in the shared planning frame, fixed to the chassis on mobile robots.
    #[serde(default)]
    pub base_pose: Option<BasePose>,
    /// Planar control group defining the chassis frame on this controller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mobile_base: Option<String>,
    /// URDF root in odometry coordinates, available while this group and its mobile base are live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub odometry_base_pose: Option<BasePose>,
    /// Live chassis pose in odometry coordinates, reported by the planar group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_planar_pose: Option<BasePose>,
    /// Live scalar position relative to the configured zero and one endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_scalar: Option<f64>,
    /// Live binary position. Absent between endpoints or without live feedback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_binary: Option<bool>,
    /// Origins of arm joints whose upstream links are rigidly attached to the base.
    pub fixed_joint_origins: Vec<FixedJointOrigin>,
    pub mode: ControlGroupMode,
    /// Server receipt time of live feedback in Unix nanoseconds. Absent before the first measurement,
    /// while disconnected or after feedback expires. Last known readings may remain for diagnostics.
    pub sampled_unix_nano: Option<UnixNanos>,
    /// Source-assigned UUID v4 of a shared observation frame. Equal non-null values identify
    /// measurements from the same source frame. Absent without live, labeled feedback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_frame_id: Option<crate::SourceFrameId>,
    pub measured_joints: Vec<f64>,
    /// Measured joint velocities in radians per second, in `measured_joints` order.
    pub measured_joint_velocities: Vec<f64>,
    /// Measured joint efforts in `measured_joints` order.
    pub measured_joint_efforts: Vec<f64>,
    /// Named contact sensors in this measurement. An absent sensor has no reading.
    #[serde(default, skip_serializing_if = "crate::ContactStates::is_empty")]
    pub contacts: crate::ContactStates,
    /// Unit of `measured_joint_efforts`, absent when the source does not declare one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_unit: Option<crate::EffortUnit>,
    /// Joint setpoint sent in the latest sample, if the control group was commanded.
    pub commanded_joints: Option<Vec<f64>>,
    /// The tool's pose at the measured joints, its orientation in grasp terms,
    /// and the joint origins a viewer sketches the control group through.
    pub tool: Option<PoseDescription>,
    /// Which controller turns commands into motion.
    pub controller: ControllerKind,
    /// The pose the control group was enabled at. Command-space groups release in place.
    pub rest_pose: Option<Vec<f64>>,
    pub segment: Option<String>,
    pub active_command: Option<CommandRecord>,
    pub last_command: Option<CommandRecord>,
    pub fault: Option<String>,
    /// The protective check currently preventing new motion, if any.
    #[serde(default)]
    pub active_trip: Option<String>,
    pub recovery_issue: Option<ControlGroupRecoveryIssue>,
    /// Measured jaw opening relative to the calibrated endpoints (0 closed, 1 open).
    /// Feedback beyond either endpoint can fall outside that range.
    pub gripper_opening: Option<f64>,
    /// Conditions refusing motion on this control group until they clear.
    pub interlocks: Vec<Interlock>,
    /// Advanced when an interlock is raised or its details change. Commands may carry it as
    /// `expected_revision`.
    pub revision: u64,
}

/// The selected robot as reported by `GET /state` and the event stream.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RobotState {
    pub control_groups: Vec<ControlGroupState>,
}
