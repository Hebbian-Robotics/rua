//! Job source, inspectable compilations, and execution records.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::{ControlGroupRecord, GripperOpening, JointSpeed, PoseOrientation};

/// A goal in the configured command space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MoveGoal {
    #[schemars(title = "JobJointsGoal")]
    Joints { joints: Vec<f64> },
    #[schemars(title = "JobPoseGoal")]
    Pose {
        position: [f64; 3],
        orientation: PoseOrientation,
    },
    #[schemars(title = "JobPlanarGoal")]
    Planar {
        forward_meters: f64,
        left_meters: f64,
        yaw_radians: f64,
    },
    #[schemars(title = "JobScalarGoal")]
    Scalar {
        #[schemars(range(min = 0.0, max = 1.0))]
        scalar: f64,
    },
    #[schemars(title = "JobBinaryGoal")]
    Binary { binary: bool },
}

impl MoveGoal {
    /// # Errors
    /// Rejects commands outside the selected space or its per-step limits.
    pub fn validate_for_space(
        &self,
        space: Option<crate::CommandSpace>,
    ) -> Result<(), &'static str> {
        use crate::CommandSpace;
        match (self, space) {
            (
                Self::Planar {
                    forward_meters,
                    left_meters,
                    yaw_radians,
                },
                Some(CommandSpace::Planar {
                    motion,
                    max_translation_meters,
                    max_yaw_radians,
                    ..
                }),
            ) => {
                if motion == crate::PlanarMotion::StraightOrTurn
                    && (*left_meters != 0.0 || (*forward_meters != 0.0 && *yaw_radians != 0.0))
                {
                    return Err(
                        "Drive straight or turn in place per step. Sideways travel is unavailable.",
                    );
                }
                if !forward_meters.is_finite()
                    || !left_meters.is_finite()
                    || !yaw_radians.is_finite()
                    || forward_meters.hypot(*left_meters) > max_translation_meters
                    || yaw_radians.abs() > max_yaw_radians
                {
                    return Err(
                        "Planar displacement must be finite and within translation and yaw limits",
                    );
                }
            }
            (Self::Scalar { scalar }, Some(CommandSpace::Scalar { .. })) => {
                if !(0.0..=1.0).contains(scalar) {
                    return Err("Scalar goal must be between 0 and 1");
                }
            }
            (Self::Binary { .. }, Some(CommandSpace::Binary { .. }))
            | (Self::Joints { .. } | Self::Pose { .. }, None) => {}
            _ => return Err("Goal does not match the control group's command space"),
        }
        Ok(())
    }
}

/// An intermediate configuration along one continuous move.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobWaypoint {
    pub at: MoveGoal,
    /// Earliest reference crossing in seconds from the start of this move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("minimum" = 0.0, "x-omit-when-none" = true))]
    pub at_seconds: Option<f64>,
    /// Start moving the gripper when passing this waypoint.
    #[schemars(extend("x-omit-when-none" = true))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gripper_opening: Option<GripperOpening>,
}

/// A control group command can move, set a gripper opening, or return to the saved home pose.
/// A move with a gripper opening starts both resources together.
/// The compiler validates the opening and motion limits with step and control group context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlGroupCommand {
    #[schemars(title = "JobRehome")]
    Rehome,
    #[schemars(title = "JobMove")]
    Move {
        goal: MoveGoal,
        /// Pass through these intermediate configurations before settling at the goal.
        #[serde(default)]
        waypoints: Vec<JobWaypoint>,
        /// Earliest reference arrival in seconds from the start of this move.
        /// For one planned control group per step. Time every waypoint and the goal in increasing order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("minimum" = 0.0, "x-omit-when-none" = true))]
        at_seconds: Option<f64>,
        #[serde(default)]
        #[schemars(range(min = 0.0, max = 1.0))]
        gripper_opening: Option<f64>,
        /// Speed in rad/s for planned control group motion and gripper motion.
        /// Learned control group motion follows the policy profile.
        #[serde(default)]
        max_joint_speed: Option<f64>,
        /// Joint acceleration cap in rad/s²; defaults to the control group profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
        max_joint_acceleration: Option<f64>,
        /// Joint jerk cap in rad/s³; defaults to the control group profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
        max_joint_jerk: Option<f64>,
    },
    #[schemars(title = "JobGripper")]
    Gripper {
        #[schemars(range(min = 0.0, max = 1.0))]
        gripper_opening: f64,
        /// Gripper speed in rad/s.
        #[serde(default)]
        max_joint_speed: Option<f64>,
    },
}

impl ControlGroupCommand {
    /// Options unavailable when a step coordinates multiple control groups.
    pub fn grouped_option_errors(&self) -> impl Iterator<Item = &'static str> {
        let errors = match self {
            Self::Rehome => [
                Some("Returning home requires its own step"),
                None,
                None,
                None,
            ],
            Self::Gripper { .. } => [None; 4],
            Self::Move {
                waypoints,
                at_seconds,
                max_joint_acceleration,
                max_joint_jerk,
                ..
            } => [
                (!waypoints.is_empty()).then_some("Waypoints require a single-group step"),
                at_seconds.map(|_| "Timing requires a single-group step"),
                max_joint_acceleration.map(|_| "Custom acceleration requires a single-group step"),
                max_joint_jerk.map(|_| "Custom jerk requires a single-group step"),
            ],
        };
        errors.into_iter().flatten()
    }

    #[must_use]
    pub fn goal(&self) -> Option<&MoveGoal> {
        match self {
            Self::Move { goal, .. } => Some(goal),
            Self::Gripper { .. } | Self::Rehome => None,
        }
    }

    #[must_use]
    pub fn gripper_opening(&self) -> Option<f64> {
        match self {
            Self::Move {
                gripper_opening, ..
            } => *gripper_opening,
            Self::Gripper {
                gripper_opening, ..
            } => Some(*gripper_opening),
            Self::Rehome => None,
        }
    }
}

/// One synchronized step; a single-group action is a map with one entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobStep {
    pub control_groups: BTreeMap<String, ControlGroupCommand>,
}

impl JobStep {
    #[must_use]
    pub fn single(control_group: impl Into<String>, action: ControlGroupCommand) -> Self {
        Self {
            control_groups: BTreeMap::from([(control_group.into(), action)]),
        }
    }
}

/// The role attributed to a job in execution history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperatorRole {
    /// A model loop, started from the terminal or the agent server.
    Agent,
    /// A person driving the control groups from the viewer's manual controls.
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobOperator {
    pub holder: OperatorRole,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum JobProgram {
    Interactive {
        control_group: String,
        max_joint_speed: Option<crate::JointSpeed>,
    },
    Source {
        job: Job,
    },
    Compiled {
        compilation_id: String,
        #[serde(default)]
        continuation: Option<JobContinuation>,
    },
    Continue {
        prior_job_run_id: String,
        remaining: Job,
    },
}

/// Maximum number of steps accepted when compiling a job.
pub const MAX_JOB_STEPS: usize = 1024;

/// An ordered set of steps to execute as a server-owned job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Job {
    #[schemars(schema_with = "job_steps_schema")]
    pub steps: Vec<JobStep>,
}

fn job_steps_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut schema = Vec::<JobStep>::json_schema(generator);
    // WHY: Let the compiler return a structured diagnostic for oversized jobs.
    schema.insert(
        "description".into(),
        format!("The compiler accepts at most {MAX_JOB_STEPS} steps.").into(),
    );
    schema
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "BTreeMap<String, CompiledSynchronizedTarget>")]
#[schemars(!try_from, inline)]
#[schemars(extend("minProperties" = 2))]
pub struct SynchronizedMoves(BTreeMap<String, CompiledSynchronizedTarget>);

impl TryFrom<BTreeMap<String, CompiledSynchronizedTarget>> for SynchronizedMoves {
    type Error = &'static str;

    fn try_from(moves: BTreeMap<String, CompiledSynchronizedTarget>) -> Result<Self, Self::Error> {
        if moves.len() < 2 {
            return Err("A synchronized group requires at least two control groups");
        }
        Ok(Self(moves))
    }
}

impl std::ops::Deref for SynchronizedMoves {
    type Target = BTreeMap<String, CompiledSynchronizedTarget>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompiledStep {
    SingleControlGroup {
        control_group: String,
        controller_group: Option<String>,
        op: CompiledSingleControlGroupOp,
    },
    SynchronizedGroup {
        controller_group: Option<String>,
        moves: SynchronizedMoves,
    },
}

impl CompiledStep {
    pub fn control_groups(&self) -> impl Iterator<Item = &String> {
        let (single, grouped) = match self {
            Self::SingleControlGroup { control_group, .. } => (Some(control_group), None),
            Self::SynchronizedGroup { moves, .. } => (None, Some(moves.keys())),
        };
        single.into_iter().chain(grouped.into_iter().flatten())
    }

    #[must_use]
    pub fn requested_joints(&self, control_group_name: &str) -> Option<&[f64]> {
        let goal = match self {
            Self::SingleControlGroup {
                control_group, op, ..
            } if control_group == control_group_name => match op {
                CompiledSingleControlGroupOp::DirectMove { goal, .. }
                | CompiledSingleControlGroupOp::ContinuousMove { goal, .. } => Some(goal),
                CompiledSingleControlGroupOp::PolicyReach { .. }
                | CompiledSingleControlGroupOp::Gripper { .. }
                | CompiledSingleControlGroupOp::Rehome => None,
            },
            Self::SingleControlGroup { .. } => None,
            Self::SynchronizedGroup { moves, .. } => {
                moves
                    .get(control_group_name)
                    .and_then(|motion| match motion {
                        CompiledSynchronizedTarget::Move { goal, .. } => Some(goal),
                        CompiledSynchronizedTarget::Gripper { .. } => None,
                    })
            }
        };
        match goal {
            Some(MoveGoal::Joints { joints }) => Some(joints),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompiledSynchronizedTarget {
    #[schemars(title = "SynchronizedMove")]
    Move {
        goal: MoveGoal,
        gripper_opening: Option<GripperOpening>,
        max_joint_speed: Option<JointSpeed>,
    },
    #[schemars(title = "SynchronizedGripper")]
    Gripper {
        opening: GripperOpening,
        max_joint_speed: Option<JointSpeed>,
    },
}

/// A finite, non-negative lower bound on a section's duration in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct MinimumSectionDuration(f64);

impl MinimumSectionDuration {
    #[must_use]
    pub fn seconds(self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for MinimumSectionDuration {
    type Error = &'static str;

    fn try_from(seconds: f64) -> Result<Self, Self::Error> {
        if seconds.is_finite() && seconds >= 0.0 {
            Ok(Self(seconds))
        } else {
            Err("A section duration must be finite and non-negative")
        }
    }
}

impl From<MinimumSectionDuration> for f64 {
    fn from(duration: MinimumSectionDuration) -> Self {
        duration.seconds()
    }
}

impl JsonSchema for MinimumSectionDuration {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "MinimumSectionDuration".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": "number", "minimum": 0.0})
    }
}

/// A pass-through configuration with the lower bound for the section ending there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompiledWaypoint {
    pub at: MoveGoal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-omit-when-none" = true))]
    pub minimum_duration_seconds: Option<MinimumSectionDuration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-omit-when-none" = true))]
    pub gripper_opening: Option<GripperOpening>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "Vec<CompiledWaypoint>")]
#[schemars(!try_from, inline)]
pub struct ContinuousWaypoints(#[schemars(length(min = 1))] Vec<CompiledWaypoint>);

impl TryFrom<Vec<CompiledWaypoint>> for ContinuousWaypoints {
    type Error = &'static str;

    fn try_from(waypoints: Vec<CompiledWaypoint>) -> Result<Self, Self::Error> {
        if waypoints.is_empty() {
            return Err("A continuous move requires at least one waypoint");
        }
        Ok(Self(waypoints))
    }
}

impl std::ops::Deref for ContinuousWaypoints {
    type Target = Vec<CompiledWaypoint>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompiledSingleControlGroupOp {
    DirectMove {
        goal: MoveGoal,
        minimum_duration_seconds: Option<MinimumSectionDuration>,
        gripper_opening: Option<GripperOpening>,
        max_joint_speed: Option<JointSpeed>,
        trajectory_limits: Option<crate::TrajectoryLimits>,
    },
    ContinuousMove {
        waypoints: ContinuousWaypoints,
        goal: MoveGoal,
        minimum_duration_seconds: Option<MinimumSectionDuration>,
        gripper_opening: Option<GripperOpening>,
        max_joint_speed: Option<JointSpeed>,
        trajectory_limits: Option<crate::TrajectoryLimits>,
    },
    PolicyReach {
        position: [f64; 3],
        orientation: PoseOrientation,
        gripper_opening: Option<GripperOpening>,
        #[serde(default)]
        gripper_joint_speed: Option<JointSpeed>,
    },
    Gripper {
        opening: GripperOpening,
        max_joint_speed: Option<JointSpeed>,
    },
    Rehome,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CompiledJobPlan {
    pub steps: Vec<CompiledStep>,
    pub control_groups: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CompilationTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_space: Option<crate::CommandSpace>,
    pub controller_group: Option<String>,
    pub configuration_identity: String,
    pub joint_count: usize,
    pub jaw_closing_axis: Option<crate::JawClosingAxis>,
    pub control_mode: MotionStrategy,
    pub joint_limits: Vec<[f64; 2]>,
    pub max_joint_speed: f64,
    pub trajectory_limits: crate::TrajectoryLimits,
    pub supports_grouped_clearance: bool,
    pub has_gripper: bool,
}

impl CompilationTarget {
    #[must_use]
    pub fn gripper_access(&self) -> Option<crate::PlantAccess> {
        self.has_gripper.then_some(match self.control_mode {
            MotionStrategy::ObservationOnly => crate::PlantAccess::ObservationOnly,
            MotionStrategy::GripperOnly
            | MotionStrategy::PlannedIk
            | MotionStrategy::PlannedJoints
            | MotionStrategy::LearnedPolicy => crate::PlantAccess::Commandable,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MotionStrategy {
    PlannedJoints,
    PlannedIk,
    LearnedPolicy,
    GripperOnly,
    ObservationOnly,
}

impl MotionStrategy {
    #[must_use]
    pub fn supports_joint_moves(self) -> bool {
        matches!(self, Self::PlannedJoints | Self::PlannedIk)
    }

    #[must_use]
    pub fn supports_pose_moves(self) -> bool {
        matches!(self, Self::PlannedIk | Self::LearnedPolicy)
    }
}

/// A structural diagnostic located in the submitted source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CompilationDiagnostic {
    pub step: Option<usize>,
    pub control_group: Option<String>,
    pub detail: String,
}

impl std::fmt::Display for CompilationDiagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(step) = self.step {
            write!(formatter, "Step {}", step + 1)?;
            if let Some(control_group) = &self.control_group {
                write!(formatter, ", control group {control_group}")?;
            }
            write!(formatter, ": ")?;
        }
        formatter.write_str(&self.detail)
    }
}

pub const COMPILATION_SCHEMA_VERSION: u32 = 9;

fn deserialize_compilation_version<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u32, D::Error> {
    let version = u32::deserialize(deserializer)?;
    if version != COMPILATION_SCHEMA_VERSION {
        return Err(serde::de::Error::custom(format!(
            "Unsupported compilation schema {version}. Recompile the job with schema version {COMPILATION_SCHEMA_VERSION}."
        )));
    }
    Ok(version)
}

fn compilation_version_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    // WHY: The Python generator supplies defaults for literal discriminators.
    // A single-value enum requires the version to be present on imported jobs.
    schemars::json_schema!({
        "title": "CompilationSchemaVersion",
        "type": "integer",
        "enum": [COMPILATION_SCHEMA_VERSION],
    })
}

/// Structural operations still require preparation from live measured state.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CompiledJob {
    #[serde(deserialize_with = "deserialize_compilation_version")]
    #[schemars(schema_with = "compilation_version_schema")]
    pub schema_version: u32,
    pub compiler_version: String,
    pub structural_compilation_seconds: f64,
    pub compilation_id: String,
    pub server_instance_id: String,
    pub targets: BTreeMap<String, CompilationTarget>,
    pub source: Job,
    pub compiled: CompiledJobPlan,
    pub diagnostics: Vec<CompilationDiagnostic>,
}

/// Compilation only analyzes the requested job.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[schemars(rename = "CompilationOutcome")]
pub enum CompilationOutcome<Artifact = Box<CompiledJob>> {
    #[schemars(title = "JobCompiled")]
    Compiled { artifact: Artifact },
    #[schemars(title = "JobCompilationRejected")]
    Rejected {
        diagnostics: Vec<CompilationDiagnostic>,
    },
}

/// Lineage for a new job linked to a terminal execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobContinuation {
    pub prior_job_run_id: String,
    /// Number of parent steps that reached or may have reached the controller.
    pub parent_attempted_steps: usize,
}

/// The boundary where an execution stopped; uncertain admission may already have acted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum ExecutionFailure {
    #[schemars(title = "PreparationFailure")]
    Preparation {
        step: usize,
        control_group: String,
        reason: crate::RejectionReason,
        detail: String,
        /// All zero-based indices in the failed control group's waypoint list that require a stop or
        /// reversal, in ascending order. Present only for this continuous-path failure.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("x-omit-when-none" = true))]
        stop_required_waypoint_indices: Option<Vec<usize>>,
    },
    #[schemars(title = "AdmissionFailure")]
    Admission {
        step: usize,
        reason: crate::RejectionReason,
        detail: String,
    },
    #[schemars(title = "DispatchNotStarted")]
    DispatchNotStarted { step: usize, detail: String },
    #[schemars(title = "UncertainAdmission")]
    AdmissionUnknown { step: usize, detail: String },
    #[schemars(title = "MotionFailure")]
    Execution { step: usize, detail: String },
    #[schemars(title = "ExecutionCanceled")]
    Cancellation { step: usize, detail: String },
    #[schemars(title = "ExecutionAuthorityLost")]
    Authority { step: usize, detail: String },
    #[schemars(title = "RuntimeFailure")]
    Runtime { step: usize, detail: String },
}

impl ExecutionFailure {
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Preparation { detail, .. }
            | Self::Admission { detail, .. }
            | Self::DispatchNotStarted { detail, .. }
            | Self::AdmissionUnknown { detail, .. }
            | Self::Execution { detail, .. }
            | Self::Cancellation { detail, .. }
            | Self::Authority { detail, .. }
            | Self::Runtime { detail, .. } => detail,
        }
    }
}

/// Progress of a job, including the records of each finished step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JobRunPhase {
    #[schemars(title = "JobRunPreparing")]
    Preparing { step: usize },
    #[schemars(title = "JobRunDispatchIntent")]
    DispatchIntent { step: usize },
    #[schemars(title = "JobRunRunning")]
    Running { step: usize },
    #[schemars(title = "JobRunStopping")]
    Stopping { step: usize },
    #[schemars(title = "JobRunCanceling")]
    Canceling { step: usize, dispatch_started: bool },
    #[schemars(title = "JobRunCanceled")]
    Canceled { step: usize },
    #[schemars(title = "JobRunCompleted")]
    Completed,
    #[schemars(title = "JobRunStopped")]
    Stopped { failure: ExecutionFailure },
}

impl JobRunPhase {
    #[must_use]
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Preparing { .. }
                | Self::DispatchIntent { .. }
                | Self::Running { .. }
                | Self::Stopping { .. }
                | Self::Canceling { .. }
        )
    }
}

/// The server's retained job state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JobRun {
    pub continuation: Option<JobContinuation>,
    pub id: String,
    /// Interactive runs receive targets during execution and have no compiled plan.
    pub compilation_id: Option<String>,
    pub control_groups: Vec<String>,
    /// The submitted steps, including those not yet executed.
    pub requested_steps: Vec<JobStep>,
    pub phase: JobRunPhase,
    /// Command records for steps that have finished or been interrupted.
    pub steps: Vec<Vec<ControlGroupRecord>>,
}

impl JobRun {
    /// The first step without recorded or uncertain controller admission.
    #[must_use]
    pub fn first_unattempted_step(&self) -> usize {
        if let JobRunPhase::Stopped {
            failure: ExecutionFailure::AdmissionUnknown { step, .. },
        } = self.phase
        {
            self.steps.len().max(step.saturating_add(1))
        } else {
            self.steps.len()
        }
    }
}

#[cfg(test)]
mod compiled_collection_tests {
    use super::*;

    #[test]
    fn compiled_collections_reject_invalid_cardinalities_on_the_wire() {
        for moves in [
            serde_json::json!({}),
            serde_json::json!({"arm": {"kind": "move", "goal": {"kind": "joints", "joints": [0.0]}}}),
        ] {
            let wire = serde_json::json!({"kind": "synchronized_group", "moves": moves});
            let error = serde_json::from_value::<CompiledStep>(wire).unwrap_err();
            assert!(error.to_string().contains("at least two control groups"));
        }
        let wire = serde_json::json!({
            "kind": "continuous_move",
            "goal": {"kind": "joints", "joints": [0.0]},
            "waypoints": [],
        });
        let error = serde_json::from_value::<CompiledSingleControlGroupOp>(wire).unwrap_err();
        assert!(error.to_string().contains("at least one waypoint"));
    }
}
