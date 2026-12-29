//! Model-facing tool definitions derived from the server contract.
//!
//! The model supplies orientation fields without the server's `kind` tag;
//! SDK adapters add that tag before sending the request.

use schemars::{JsonSchema, Schema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    CommandSpace, ControlGroupCommand, DEGREES_PER_RADIAN, JobStep, MILLIMETRES_PER_METRE,
    MoveGoal, PlantAccess, PreviewPose, RobotControlGroupCapabilities,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobAction {
    Pose,
    Joints,
    Gripper,
    Planar,
    Scalar,
    Binary,
}

impl JobAction {
    fn from_goal(goal: &MoveGoal) -> Self {
        match goal {
            MoveGoal::Pose { .. } => Self::Pose,
            MoveGoal::Joints { .. } => Self::Joints,
            MoveGoal::Planar { .. } => Self::Planar,
            MoveGoal::Scalar { .. } => Self::Scalar,
            MoveGoal::Binary { .. } => Self::Binary,
        }
    }

    fn is_direct(self) -> bool {
        matches!(self, Self::Planar | Self::Scalar | Self::Binary)
    }
}

/// Server-reported capabilities, optionally narrowed for this job.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobTarget {
    pub capabilities: RobotControlGroupCapabilities,
    pub actions: Option<BTreeSet<JobAction>>,
}

impl From<RobotControlGroupCapabilities> for JobTarget {
    fn from(capabilities: RobotControlGroupCapabilities) -> Self {
        Self {
            capabilities,
            actions: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum JobScope {
    SingleControlGroup(Option<JobTarget>),
    NamedControlGroups(Vec<String>),
    NamedTargets(BTreeMap<String, JobTarget>),
    /// The server checks the control group names, for a tool that serves several robots.
    AnyControlGroup,
}

#[derive(Debug, Clone)]
pub struct JobToolConfiguration {
    pub scope: JobScope,
    pub actions: BTreeSet<JobAction>,
}

impl Default for JobToolConfiguration {
    fn default() -> Self {
        Self {
            scope: JobScope::SingleControlGroup(None),
            actions: BTreeSet::from([
                JobAction::Pose,
                JobAction::Joints,
                JobAction::Gripper,
                JobAction::Planar,
                JobAction::Scalar,
                JobAction::Binary,
            ]),
        }
    }
}

struct JobPermissions<'a> {
    actions: BTreeSet<JobAction>,
    capabilities: Option<&'a RobotControlGroupCapabilities>,
}

impl JobPermissions<'_> {
    fn has_motion(&self) -> bool {
        self.actions
            .iter()
            .any(|action| *action != JobAction::Gripper)
    }

    fn allows_planned_moves(&self) -> bool {
        self.capabilities
            .is_none_or(|group| group.supports_joint_moves)
            && (self.actions.contains(&JobAction::Pose)
                || self.actions.contains(&JobAction::Joints))
    }

    fn validate_action(&self, group: &str, action: &ControlGroupCommand) -> Result<(), String> {
        if matches!(action, ControlGroupCommand::Rehome) {
            return Err("Use the dedicated rehome tool to restore the saved pose".into());
        }
        if !self.actions.contains(&JobAction::Gripper)
            && (action.gripper_opening().is_some()
                || matches!(action, ControlGroupCommand::Move { waypoints, .. }
                    if waypoints.iter().any(|point| point.gripper_opening.is_some())))
        {
            return Err(format!("Gripper motion is not available for {group}"));
        }
        let ControlGroupCommand::Move {
            goal,
            waypoints,
            at_seconds,
            max_joint_speed,
            max_joint_acceleration,
            max_joint_jerk,
            ..
        } = action
        else {
            return Ok(());
        };
        let direct = JobAction::from_goal(goal).is_direct();
        if direct && (max_joint_speed.is_some() || action.gripper_opening().is_some()) {
            return Err(format!(
                "This goal for {group} cannot include a joint speed or gripper opening"
            ));
        }
        if (direct || !self.allows_planned_moves())
            && (!waypoints.is_empty()
                || at_seconds.is_some()
                || max_joint_acceleration.is_some()
                || max_joint_jerk.is_some())
        {
            return Err(format!(
                "Waypoints, timing, acceleration and jerk require a planned move for {group}"
            ));
        }
        for (index, goal) in std::iter::once(goal)
            .chain(waypoints.iter().map(|point| &point.at))
            .enumerate()
        {
            let required_action = JobAction::from_goal(goal);
            if index != 0 && required_action.is_direct() {
                return Err(format!(
                    "A waypoint for {group} requires a joint or pose goal"
                ));
            }
            if !self.actions.contains(&required_action) {
                return Err(format!(
                    "{required_action:?} motion is not available for {group}"
                ));
            }
            if let Some(capabilities) = self.capabilities {
                goal.validate_for_space(capabilities.command_space)
                    .map_err(|reason| format!("Control group {group}: {reason}"))?;
            } else if let MoveGoal::Scalar { scalar } = goal
                && !(0.0..=1.0).contains(scalar)
            {
                return Err(format!("Scalar goal for {group} must be between 0 and 1"));
            }
            if let MoveGoal::Joints { joints } = goal
                && let Some(capabilities) = self.capabilities
                && joints.len() != capabilities.joint_names.len()
            {
                return Err(format!(
                    "Control group {group} expects one angle per joint ({})",
                    capabilities.joint_names.join(", ")
                ));
            }
        }
        Ok(())
    }
}

impl JobToolConfiguration {
    fn permissions<'a>(&self, target: Option<&'a JobTarget>) -> JobPermissions<'a> {
        let capabilities = target.map(|target| &target.capabilities);
        let mut actions = self.actions.clone();
        if let Some(target) = target {
            actions.retain(|action| {
                target
                    .actions
                    .as_ref()
                    .is_none_or(|enabled| enabled.contains(action))
                    && match action {
                        JobAction::Pose => target.capabilities.supports_pose_moves,
                        JobAction::Joints => target.capabilities.supports_joint_moves,
                        JobAction::Planar => matches!(
                            target.capabilities.command_space,
                            Some(CommandSpace::Planar { .. })
                        ),
                        JobAction::Scalar => matches!(
                            target.capabilities.command_space,
                            Some(CommandSpace::Scalar { .. })
                        ),
                        JobAction::Binary => matches!(
                            target.capabilities.command_space,
                            Some(CommandSpace::Binary { .. })
                        ),
                        JobAction::Gripper => {
                            target.capabilities.gripper_access == Some(PlantAccess::Commandable)
                        }
                    }
            });
        }
        JobPermissions {
            actions,
            capabilities,
        }
    }

    fn default_permissions(&self) -> JobPermissions<'_> {
        self.permissions(match &self.scope {
            JobScope::SingleControlGroup(target) => target.as_ref(),
            JobScope::NamedControlGroups(_)
            | JobScope::NamedTargets(_)
            | JobScope::AnyControlGroup => None,
        })
    }

    fn named_permissions(&self) -> Option<BTreeMap<&str, JobPermissions<'_>>> {
        match &self.scope {
            JobScope::NamedControlGroups(groups) => Some(
                groups
                    .iter()
                    .map(|group| (group.as_str(), self.permissions(None)))
                    .collect(),
            ),
            JobScope::NamedTargets(targets) => Some(
                targets
                    .iter()
                    .filter(|(_, target)| target.capabilities.supports_motion())
                    .map(|(group, target)| (group.as_str(), self.permissions(Some(target))))
                    .collect(),
            ),
            JobScope::SingleControlGroup(_) | JobScope::AnyControlGroup => None,
        }
    }

    /// # Errors
    /// Group names or joint counts are invalid, or a group has no enabled action.
    pub fn validate(&self) -> Result<(), String> {
        if self.actions.is_empty() {
            return Err("A job needs at least one available action".into());
        }
        if let JobScope::NamedControlGroups(control_groups) = &self.scope
            && (control_groups.is_empty()
                || control_groups.iter().any(String::is_empty)
                || control_groups.iter().collect::<BTreeSet<_>>().len() != control_groups.len())
        {
            return Err("Control group names must be nonempty and unique".into());
        }
        let validate_target = |group: &str, target: &JobTarget| {
            let permissions = self.permissions(Some(target));
            if permissions.actions.is_empty() {
                return Err(format!(
                    "Control group {group} has no available job actions"
                ));
            }
            if permissions.actions.contains(&JobAction::Joints)
                && (target.capabilities.joint_count == 0
                    || target.capabilities.joint_count != target.capabilities.joint_names.len())
            {
                return Err(format!(
                    "Control group {group} reported an inconsistent joint count"
                ));
            }
            Ok(())
        };
        match &self.scope {
            JobScope::SingleControlGroup(Some(target)) => validate_target("selected", target)?,
            JobScope::NamedTargets(targets) => {
                if targets.keys().any(String::is_empty) {
                    return Err("Control group names must be nonempty".into());
                }
                let mut available = targets
                    .iter()
                    .filter(|(_, target)| target.capabilities.supports_motion())
                    .peekable();
                if available.peek().is_none() {
                    return Err("A job needs at least one commandable control group".into());
                }
                for (group, target) in available {
                    validate_target(group, target)?;
                }
            }
            JobScope::SingleControlGroup(None)
            | JobScope::NamedControlGroups(_)
            | JobScope::AnyControlGroup => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SingleControlGroupJobArguments {
    pub purpose: String,
    #[schemars(length(min = 1))]
    pub steps: Vec<ControlGroupCommand>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewPoseArguments {
    #[schemars(length(min = 1))]
    pub poses: Vec<ModelPreviewCandidate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelPreviewCandidate {
    pub pose: PreviewPose,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobArguments {
    pub purpose: String,
    #[schemars(length(min = 1))]
    pub steps: Vec<JobStep>,
}

/// Select fresh observations or retained evidence from the latest job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ObservationSource {
    #[default]
    Current,
    LastJobRun,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObserveArguments {
    #[serde(default)]
    pub source: ObservationSource,
    #[serde(default)]
    #[schemars(range(min = 0.0, max = 10.0))]
    pub wait_seconds: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StopArguments {}

/// Server operation, or local observation behavior, used by a model tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RobotToolOperation {
    StartJob,
    Preview,
    Rehome,
    Stop,
    Observe,
}

#[must_use]
pub fn default_robot_tool_operations() -> BTreeSet<RobotToolOperation> {
    BTreeSet::from([
        RobotToolOperation::StartJob,
        RobotToolOperation::Preview,
        RobotToolOperation::Stop,
        RobotToolOperation::Observe,
    ])
}

/// Typed capabilities transformed before schemas and argument permissions are built.
#[derive(Debug, Clone)]
pub enum RobotToolCapability {
    Job(JobToolConfiguration),
    PreviewPose,
    Rehome,
    Stop,
    Observe,
}

impl RobotToolCapability {
    #[must_use]
    pub fn operation(&self) -> RobotToolOperation {
        match self {
            Self::Job(_) => RobotToolOperation::StartJob,
            Self::PreviewPose => RobotToolOperation::Preview,
            Self::Rehome => RobotToolOperation::Rehome,
            Self::Stop => RobotToolOperation::Stop,
            Self::Observe => RobotToolOperation::Observe,
        }
    }

    /// Return a capability with only the job actions accepted by the predicate.
    #[must_use]
    pub fn filter_job_actions(mut self, mut keep: impl FnMut(JobAction) -> bool) -> Self {
        if let Self::Job(configuration) = &mut self {
            configuration.actions.retain(|action| keep(*action));
        }
        self
    }
}

/// All independently selectable capabilities, including standalone operations.
#[must_use]
pub fn all_robot_tool_capabilities() -> Vec<RobotToolCapability> {
    vec![
        RobotToolCapability::Job(JobToolConfiguration::default()),
        RobotToolCapability::PreviewPose,
        RobotToolCapability::Rehome,
        RobotToolCapability::Stop,
        RobotToolCapability::Observe,
    ]
}

#[must_use]
pub fn default_robot_tool_mapping(
    capabilities: Vec<RobotToolCapability>,
) -> Vec<RobotToolCapability> {
    let operations = default_robot_tool_operations();
    capabilities
        .into_iter()
        .filter(|tool| operations.contains(&tool.operation()))
        .collect()
}

pub fn filter_job_actions(
    mut keep: impl FnMut(JobAction) -> bool,
) -> impl FnOnce(Vec<RobotToolCapability>) -> Vec<RobotToolCapability> {
    move |capabilities| {
        capabilities
            .into_iter()
            .map(|tool| tool.filter_job_actions(&mut keep))
            .collect()
    }
}

/// Model-facing classification shared by command and job adapters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelOutcome {
    Completed,
    StoppedShort,
    Faulted,
    Interrupted,
    Incomplete,
}

impl From<crate::CommandOutcome> for ModelOutcome {
    fn from(outcome: crate::CommandOutcome) -> Self {
        use crate::CommandOutcome;
        match outcome {
            CommandOutcome::Completed => Self::Completed,
            CommandOutcome::StoppedShort => Self::StoppedShort,
            CommandOutcome::Faulted => Self::Faulted,
            CommandOutcome::Interrupted => Self::Interrupted,
            CommandOutcome::Stopped
            | CommandOutcome::Tripped
            | CommandOutcome::TimedOut
            | CommandOutcome::Superseded
            | CommandOutcome::Failed => Self::Incomplete,
        }
    }
}

/// Lowest to highest priority when combining command records into a group result.
pub const MODEL_GROUP_STATUSES: [crate::GoalStatus; 4] = [
    crate::GoalStatus::Reached,
    crate::GoalStatus::Limited,
    crate::GoalStatus::Partial,
    crate::GoalStatus::StoppedShort,
];

impl ModelOutcome {
    #[must_use]
    pub fn goal_status(self, limited: bool) -> crate::GoalStatus {
        use crate::GoalStatus;
        match self {
            Self::Completed if limited => GoalStatus::Limited,
            Self::Completed => GoalStatus::Reached,
            Self::StoppedShort => GoalStatus::StoppedShort,
            Self::Incomplete | Self::Faulted | Self::Interrupted => GoalStatus::Partial,
        }
    }
}

/// Fields selected by the concise model response formatter.
#[derive(Debug, Serialize)]
pub struct ModelResponseFields {
    pub server_context: &'static [&'static str],
    pub control_group: &'static [&'static str],
    pub diagnostic: &'static [&'static str],
    pub earlier_step: &'static [&'static str],
}

/// Shared field selections for server snapshots and command history.
pub const MODEL_RESPONSE_FIELDS: ModelResponseFields = ModelResponseFields {
    server_context: &["description"],
    control_group: &[
        "control_group",
        "profile",
        "joint_names",
        "max_joint_speed",
        "surface_guard",
        "fixed_joint_origins",
        "mode",
        "fault",
        "active_trip",
        "interlocks",
        "recovery_issue",
        "revision",
        "sampled_unix_nano",
        "measured_joints",
        "mobile_base",
        "odometry_base_pose",
        "measured_planar_pose",
        "measured_scalar",
        "measured_binary",
        "contacts",
        "tool",
        "gripper_opening",
    ],
    diagnostic: &[
        "id",
        "command_id",
        "synchronized_move_id",
        "stream_command_id",
        "job_run_id",
        "checkpoints",
        "trace_context",
        "model_points",
        "accepted_unix_nano",
        "finished_unix_nano",
    ],
    earlier_step: &[
        "label",
        "completion",
        "phase",
        "goal_status",
        "pose_limited",
        "path_limited",
    ],
};

/// Server field, model field, and multiplier for model-facing output.
pub const MODEL_OUTPUT_UNITS: &[(&str, &str, f64)] = &[
    ("origin_meters", "origin_mm", MILLIMETRES_PER_METRE),
    ("position", "position_mm", MILLIMETRES_PER_METRE),
    ("position_meters", "position_mm", MILLIMETRES_PER_METRE),
    ("forward_meters", "forward_mm", MILLIMETRES_PER_METRE),
    ("left_meters", "left_mm", MILLIMETRES_PER_METRE),
    ("yaw_radians", "yaw_degrees", DEGREES_PER_RADIAN),
    ("goal_position", "goal_position_mm", MILLIMETRES_PER_METRE),
    (
        "destination_position",
        "destination_position_mm",
        MILLIMETRES_PER_METRE,
    ),
    ("tool_position", "tool_position_mm", MILLIMETRES_PER_METRE),
    (
        "surface_height_meters",
        "surface_height_mm",
        MILLIMETRES_PER_METRE,
    ),
    ("leeway_meters", "leeway_mm", MILLIMETRES_PER_METRE),
    ("model_points", "model_points_mm", MILLIMETRES_PER_METRE),
    (
        "position_error_meters",
        "position_error_mm",
        MILLIMETRES_PER_METRE,
    ),
    (
        "position_shortfall_meters",
        "position_shortfall_mm",
        MILLIMETRES_PER_METRE,
    ),
    ("jaw_yaw_radians", "jaw_yaw_degrees", DEGREES_PER_RADIAN),
    ("radians_from_down", "degrees_from_down", DEGREES_PER_RADIAN),
    (
        "approach_error_radians",
        "approach_error_degrees",
        DEGREES_PER_RADIAN,
    ),
    ("from_radians", "from_degrees", DEGREES_PER_RADIAN),
    ("to_radians", "to_degrees", DEGREES_PER_RADIAN),
    ("joints", "joints_degrees", DEGREES_PER_RADIAN),
    (
        "measured_joints",
        "measured_joints_degrees",
        DEGREES_PER_RADIAN,
    ),
    (
        "measured_joint_velocities",
        "measured_joint_velocities_degrees_per_second",
        DEGREES_PER_RADIAN,
    ),
    (
        "commanded_joints",
        "commanded_joints_degrees",
        DEGREES_PER_RADIAN,
    ),
    ("rest_pose", "rest_pose_degrees", DEGREES_PER_RADIAN),
    (
        "destination_joints",
        "destination_joints_degrees",
        DEGREES_PER_RADIAN,
    ),
    ("goal_joints", "goal_joints_degrees", DEGREES_PER_RADIAN),
    (
        "joint_error_radians",
        "joint_error_degrees",
        DEGREES_PER_RADIAN,
    ),
    (
        "joint_errors_radians",
        "joint_errors_degrees",
        DEGREES_PER_RADIAN,
    ),
    (
        "orientation_error_radians",
        "orientation_error_degrees",
        DEGREES_PER_RADIAN,
    ),
    (
        "orientation_shortfall_radians",
        "orientation_shortfall_degrees",
        DEGREES_PER_RADIAN,
    ),
    (
        "measured_angle_radians",
        "measured_angle_degrees",
        DEGREES_PER_RADIAN,
    ),
    (
        "target_angle_radians",
        "target_angle_degrees",
        DEGREES_PER_RADIAN,
    ),
    (
        "joint_speed",
        "joint_speed_degrees_per_second",
        DEGREES_PER_RADIAN,
    ),
    (
        "max_joint_speed",
        "max_joint_speed_degrees_per_second",
        DEGREES_PER_RADIAN,
    ),
    (
        "max_joint_acceleration",
        "max_joint_acceleration_degrees_per_second_squared",
        DEGREES_PER_RADIAN,
    ),
    (
        "max_joint_jerk",
        "max_joint_jerk_degrees_per_second_cubed",
        DEGREES_PER_RADIAN,
    ),
];

/// A numeric tool argument whose model units differ from the server contract.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ModelInputUnit {
    pub model_field: &'static str,
    pub server_field: &'static str,
    pub model_units_per_server_unit: f64,
}

/// Unit conversions shared by the model tool schema and all SDK adapters.
pub const MODEL_INPUT_UNITS: [ModelInputUnit; 9] = [
    ModelInputUnit {
        model_field: "forward_mm",
        server_field: "forward_meters",
        model_units_per_server_unit: MILLIMETRES_PER_METRE,
    },
    ModelInputUnit {
        model_field: "left_mm",
        server_field: "left_meters",
        model_units_per_server_unit: MILLIMETRES_PER_METRE,
    },
    ModelInputUnit {
        model_field: "yaw_degrees",
        server_field: "yaw_radians",
        model_units_per_server_unit: DEGREES_PER_RADIAN,
    },
    ModelInputUnit {
        model_field: "position_mm",
        server_field: "position",
        model_units_per_server_unit: MILLIMETRES_PER_METRE,
    },
    ModelInputUnit {
        model_field: "jaw_yaw_degrees",
        server_field: "jaw_yaw_radians",
        model_units_per_server_unit: DEGREES_PER_RADIAN,
    },
    ModelInputUnit {
        model_field: "joints_degrees",
        server_field: "joints",
        model_units_per_server_unit: DEGREES_PER_RADIAN,
    },
    ModelInputUnit {
        model_field: "max_joint_speed_degrees_per_second",
        server_field: "max_joint_speed",
        model_units_per_server_unit: DEGREES_PER_RADIAN,
    },
    ModelInputUnit {
        model_field: "max_joint_acceleration_degrees_per_second_squared",
        server_field: "max_joint_acceleration",
        model_units_per_server_unit: DEGREES_PER_RADIAN,
    },
    ModelInputUnit {
        model_field: "max_joint_jerk_degrees_per_second_cubed",
        server_field: "max_joint_jerk",
        model_units_per_server_unit: DEGREES_PER_RADIAN,
    },
];

/// A provider-independent model tool specification.
#[derive(Debug, Clone, Serialize)]
pub struct RobotToolDefinition {
    pub name: &'static str,
    pub description: String,
    pub parameters: Value,
    pub operation: RobotToolOperation,
}

fn model_arguments<T: JsonSchema>() -> Value {
    adapt_model_schema(schema_for!(T))
}

/// Adapt an argument schema for model providers and apply model input conventions.
#[must_use]
pub fn adapt_model_schema(schema: Schema) -> Value {
    let mut schema = schema.to_value();
    if let Some(object) = schema.as_object_mut() {
        object.remove("$schema");
        object.remove("title");
    }
    adapt(&mut schema);
    schema
}

// CONSTRAINT: SDK adapters infer variant tags and convert explicit model units to SI.
fn adapt(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.remove("format");
            object.remove("x-omit-when-none");
            // CONSTRAINT: Use the broadly supported anyOf spelling for nullable values.
            if let Some(Value::Array(types)) = object.get("type")
                && types.len() == 2
                && types.iter().any(|kind| kind == "null")
                && let Some(non_null) = types.iter().find(|kind| *kind != "null").cloned()
            {
                object.remove("type");
                object.insert(
                    "anyOf".into(),
                    json!([{ "type": non_null }, { "type": "null" }]),
                );
            }
            if object.get("type") == Some(&json!("object"))
                && !object.contains_key("properties")
                && object.get("additionalProperties") == Some(&json!(false))
            {
                object.insert("properties".into(), json!({}));
            }
            if let Some(Value::Object(properties)) = object.get_mut("properties")
                && let Some(Value::Object(kind)) = properties.get_mut("kind")
                && let Some(tag) = kind.get("const").and_then(Value::as_str)
                && matches!(
                    tag,
                    "grasp"
                        | "quaternion"
                        | "joints"
                        | "pose"
                        | "planar"
                        | "scalar"
                        | "binary"
                        | "move"
                        | "gripper"
                )
            {
                properties.remove("kind");
                if let Some(Value::Array(required)) = object.get_mut("required") {
                    required.retain(|field| field != "kind");
                }
            }
            for ModelInputUnit {
                server_field,
                model_field,
                ..
            } in MODEL_INPUT_UNITS
            {
                if let Some(Value::Object(properties)) = object.get_mut("properties")
                    && let Some(mut property) = properties.remove(server_field)
                {
                    let description = match server_field {
                        "jaw_yaw_radians" => Some("Jaw yaw in degrees."),
                        "forward_meters" => {
                            Some("Forward displacement in mm in the starting chassis frame.")
                        }
                        "left_meters" => {
                            Some("Left displacement in mm in the starting chassis frame.")
                        }
                        "yaw_radians" => {
                            Some("Turn in degrees during this move. Positive turns left.")
                        }
                        "max_joint_speed" => Some(
                            "Peak speed in degrees per second; clamped to the profile maximum.",
                        ),
                        "max_joint_acceleration" => Some(
                            "Joint acceleration cap in degrees per second squared; defaults to the control group profile.",
                        ),
                        "max_joint_jerk" => Some(
                            "Joint jerk cap in degrees per second cubed; defaults to the control group profile.",
                        ),
                        _ => None,
                    };
                    if let Some(description) = description
                        && let Ok(schema) = <&mut Schema>::try_from(&mut property)
                    {
                        schema.insert("description".into(), json!(description));
                    }
                    properties.insert(model_field.into(), property);
                    if let Some(Value::Array(required)) = object.get_mut("required") {
                        for field in required {
                            if field == server_field {
                                *field = json!(model_field);
                            }
                        }
                    }
                }
            }
            for child in object.values_mut() {
                adapt(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                adapt(item);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// The explicit set of robot capabilities exposed to model frameworks.
///
/// # Panics
/// Panics if the built-in default job or generated command schemas are inconsistent.
#[must_use]
#[expect(
    clippy::expect_used,
    reason = "The default job configuration is valid and covered by the catalog contract tests."
)]
pub fn robot_tool_catalog() -> Vec<RobotToolDefinition> {
    all_robot_tool_capabilities()
        .into_iter()
        .map(|capability| capability.definition().expect("default job configuration"))
        .collect()
}

fn job_description(configuration: &JobToolConfiguration) -> String {
    let permissions = match &configuration.scope {
        JobScope::NamedTargets(targets) => targets
            .values()
            .map(|target| configuration.permissions(Some(target)))
            .collect(),
        JobScope::NamedControlGroups(_)
        | JobScope::SingleControlGroup(_)
        | JobScope::AnyControlGroup => vec![configuration.default_permissions()],
    };
    let mut description = String::from("Run steps in order, waiting for each to finish. ");
    if permissions.iter().any(JobPermissions::allows_planned_moves) {
        description.push_str("A move passes through waypoints and settles at its goal. Waypoints must pass through without stopping; make a required stop a goal in a separate step. ");
        if !matches!(configuration.scope, JobScope::SingleControlGroup(_)) {
            description.push_str(
                "Waypoints, timing, and per-move acceleration or jerk require a single-group step. ",
            );
        }
        if permissions.iter().any(|group| {
            group.allows_planned_moves() && group.actions.contains(&JobAction::Gripper)
        }) {
            description.push_str("A waypoint gripper_opening starts at that crossing. ");
        }
    }
    if permissions
        .iter()
        .any(|group| group.actions.iter().any(|action| action.is_direct()))
    {
        description.push_str("Planar, scalar and binary goals take no waypoints, timing, joint limits or gripper opening. ");
    }
    if permissions.iter().any(JobPermissions::has_motion) {
        description.push_str("A refusal, incomplete move, or limited goal ends the job; earlier steps may already have run.");
    } else {
        description.push_str("A refusal or incomplete action ends the job; earlier steps may already have run. Contact does not confirm a grasp.");
    }
    description
}

impl RobotToolCapability {
    /// The model-facing name, independent of the arguments schema.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Job(_) => "run_job",
            Self::PreviewPose => "preview_pose",
            Self::Rehome => "rehome",
            Self::Stop => "stop",
            Self::Observe => "observe_robot",
        }
    }

    fn standalone_groups<'a>(&self, scope: &'a JobScope) -> Option<Vec<&'a str>> {
        if matches!(self, Self::Job(_) | Self::Observe) {
            return None;
        }
        let available = |group: &RobotControlGroupCapabilities| match self {
            Self::PreviewPose => group.supports_pose_moves,
            Self::Rehome => group.supports_joint_moves,
            Self::Stop => group.supports_motion(),
            Self::Job(_) | Self::Observe => true,
        };
        match scope {
            JobScope::SingleControlGroup(Some(target)) if !available(&target.capabilities) => {
                Some(Vec::new())
            }
            JobScope::NamedTargets(targets) => Some(
                targets
                    .iter()
                    .filter(|(_, target)| available(&target.capabilities))
                    .map(|(name, _)| name.as_str())
                    .collect(),
            ),
            JobScope::NamedControlGroups(names) => Some(names.iter().map(String::as_str).collect()),
            JobScope::SingleControlGroup(_) | JobScope::AnyControlGroup => None,
        }
    }

    /// Include only groups that can execute this operation.
    ///
    /// # Errors
    /// The job configuration or generated arguments are invalid.
    pub fn definition_for(&self, scope: &JobScope) -> Result<Option<RobotToolDefinition>, String> {
        let mut definition = self.definition()?;
        if let Some(names) = self.standalone_groups(scope) {
            if names.is_empty() {
                return Ok(None);
            }
            definition.parameters["properties"]["control_group"] =
                json!({"type":"string","enum": names});
            let required = definition
                .parameters
                .as_object_mut()
                .ok_or("Expected tool parameters")?
                .entry("required")
                .or_insert_with(|| json!([]));
            required
                .as_array_mut()
                .ok_or("Expected required fields")?
                .push(json!("control_group"));
        }
        Ok(Some(definition))
    }

    /// Extract the selected group before decoding the operation's remaining arguments.
    ///
    /// # Errors
    /// The caller omitted a required group or selected an unavailable group.
    pub fn take_control_group(
        &self,
        scope: &JobScope,
        arguments: &mut Value,
    ) -> Result<Option<String>, String> {
        let Some(groups) = self.standalone_groups(scope) else {
            return Ok(None);
        };
        let Some(Value::String(name)) = arguments
            .as_object_mut()
            .and_then(|fields| fields.remove("control_group"))
        else {
            return Err(format!("{} requires a control_group", self.name()));
        };
        if !groups.contains(&name.as_str()) {
            return Err(format!(
                "Control group {name} is not available for {}",
                self.name()
            ));
        }
        Ok(Some(name))
    }

    /// Build the model-facing definition with the selected job configuration.
    ///
    /// # Errors
    /// Returns an error for invalid job configuration or missing server schema fields.
    pub fn definition(&self) -> Result<RobotToolDefinition, String> {
        let parameters = match self {
            Self::Job(configuration) => job_tool_schema(configuration)?,
            Self::PreviewPose => model_arguments::<PreviewPoseArguments>(),
            Self::Rehome | Self::Stop => model_arguments::<StopArguments>(),
            Self::Observe => model_arguments::<ObserveArguments>(),
        };
        Ok(RobotToolDefinition {
            name: self.name(),
            description: self.description(),
            parameters,
            operation: self.operation(),
        })
    }

    /// The model-facing description, independent of the arguments schema.
    #[must_use]
    pub fn description(&self) -> String {
        match self {
            Self::Job(configuration) => job_description(configuration),
            Self::PreviewPose => "Resolve pose feasibility without moving: returns projected poses, errors, available jaw yaws or refusal in input order. within_tolerance is a preview result, not a command input. Omitting orientation lets the solver choose one. Point previews do not validate the job path or clearance from workspace objects.".into(),
            Self::Rehome => "Return this control group to the joint pose recorded when enabled. If a gripper is fitted, open it before moving and restore its saved opening.".into(),
            Self::Stop => "Stop this control group's motion and hold position; this does not disable the motors or end the agent run.".into(),
            Self::Observe => "Observe without moving. source=current (default) gets fresh state and camera images; source=last_job_run retrieves sampled images from the latest job to investigate what happened during motion. History is only returned when requested and may be unavailable or incomplete. Optionally wait up to 10 seconds before observing.".into(),
        }
    }
}

/// Robot conventions and limitations independent of a particular server.
#[must_use]
pub fn robot_tool_context() -> Value {
    json!({
        "frames": "Use the shared robot frame for tool poses. On a mobile robot this frame moves with the chassis. Odometry poses use the odometry frame. Tool inputs and outputs use millimeters, degrees, and degrees per second.",
        "orientation": format!("Approach points from palm toward fingertips: down (world -Z), forward (world +X), or a world vector. Jaw yaw describes the closing axis about minus approach; for down, 0 degrees closes along world X and 90 along world Y. Zero uses projected world +X, switching to +Y when the absolute normalized approach X exceeds {}. Quaternions are [x, y, z, w]. Pose moves require orientation; preview can choose it.", crate::JAW_REFERENCE_SWITCH_APPROACH_X),
        "motion": "A move passes through optional waypoints in order and settles at its goal. A waypoint gripper_opening starts at that waypoint. For one planned control group per step, optional at_seconds sets an earliest reference arrival from the start of that step. Time every waypoint and the goal in strictly increasing order. Motion limits can make each section take longer, and the next step starts after settling. A pose goal is solved to joints; the control group follows a joint-space path, not necessarily a straight Cartesian line. Use separate approach, descend and lift steps when clearance requires them. Tool position is the configured tool-frame origin, not the lowest point of the fingers or camera.",
        "surface_guard": "The configured surface height is a nominal or measured table plane. Leeway permits modeled geometry below that plane; it does not lower the table. The guard checks the lowest moving geometry, not just the tool frame, and permits recovery upward from below its limit.",
        "gripper": "Gripper opening is continuous from 0 (closed) to 1 (fully open); 0.5 is half open. Contact is estimated from a stopped-short gripper and does not prove a secure grasp. A move also limits gripper speed when given a speed cap.",
        "outcomes": "A completed move with goal_status limited finished at an adjusted target; jobs stop on pose or path limits. A stopped_short outcome means the control group settled outside tolerance and stopped closing on its target; achieved joint errors describe the remaining error. A refusal means the command was not accepted. Joint targets beyond limits are refused.",
        "limitations": "Model guards can check self-collision and a horizontal surface. Grouped moves also check modeled clearance among participating control groups. These checks do not detect workspace objects or establish physical clearance. The solver's projected pose is not necessarily the globally closest pose. Camera frames are not hardware-synchronized; retrieval timestamps are not exposure timestamps. Camera extrinsics, table plane and tool-to-fingertip offsets may be unverified."
    })
}

#[expect(
    clippy::expect_used,
    reason = "Schema references are local to the generated contract."
)]
fn inline_schema(value: &Value, definitions: &Value) -> Value {
    match value {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                let name = reference
                    .strip_prefix("#/$defs/")
                    .expect("local schema reference");
                return inline_schema(&definitions[name], definitions);
            }
            Value::Object(
                object
                    .iter()
                    .filter(|(key, _)| key.as_str() != "$defs")
                    .map(|(key, value)| (key.clone(), inline_schema(value, definitions)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| inline_schema(item, definitions))
                .collect(),
        ),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => value.clone(),
    }
}
#[expect(
    clippy::expect_used,
    reason = "MoveGoal generates one schema variant for each goal type."
)]
fn select_goal_variants(goal: &mut Value, permissions: &JobPermissions<'_>, waypoint: bool) {
    let mut variants = goal["oneOf"].as_array().expect("goal variants").clone();
    variants.retain_mut(|variant| {
        let fields = &mut variant["properties"];
        let action = if let Some(angles) = fields.get_mut("joints_degrees") {
            if let Some(group) = permissions.capabilities {
                let names = &group.joint_names;
                angles["minItems"] = json!(names.len());
                angles["maxItems"] = json!(names.len());
                angles["description"] = json!(format!(
                    "Use absolute angles in degrees in the listed joint order ({}).",
                    names.join(", ")
                ));
            }
            JobAction::Joints
        } else if fields.get("position_mm").is_some() {
            JobAction::Pose
        } else if fields.get("forward_mm").is_some() {
            if let Some(CommandSpace::Planar {
                motion,
                max_translation_meters,
                max_yaw_radians,
                ..
            }) = permissions
                .capabilities
                .and_then(|group| group.command_space)
            {
                let distance = max_translation_meters * MILLIMETRES_PER_METRE;
                let yaw = max_yaw_radians * DEGREES_PER_RADIAN;
                for (field, limit) in [
                    ("forward_mm", distance),
                    ("left_mm", distance),
                    ("yaw_degrees", yaw),
                ] {
                    fields[field]["minimum"] = json!(-limit);
                    fields[field]["maximum"] = json!(limit);
                }
                match motion {
                    crate::PlanarMotion::Holonomic => {
                        variant["description"] = json!(format!(
                            "Translate at most {distance} mm in total in the starting chassis frame."
                        ));
                    }
                    crate::PlanarMotion::StraightOrTurn => {
                        fields["left_mm"] = json!({"type":"number","const":0});
                        variant["anyOf"] = json!([
                            {"properties":{"forward_mm":{"const":0}}},
                            {"properties":{"yaw_degrees":{"const":0}}}
                        ]);
                        variant["description"] = json!("Drive straight forward or backward, or turn in place. Use separate steps. Set left_mm to zero.");
                    }
                }
            }
            JobAction::Planar
        } else if fields.get("scalar").is_some() {
            JobAction::Scalar
        } else if fields.get("binary").is_some() {
            JobAction::Binary
        } else {
            return false;
        };
        (!waypoint || !action.is_direct()) && permissions.actions.contains(&action)
    });
    *goal = if variants.len() == 1 {
        variants.remove(0)
    } else {
        json!({"oneOf": variants})
    };
}

fn job_action_schema(mut action: Value, permissions: &JobPermissions<'_>) -> Result<Value, String> {
    // WHY: The command enum describes every action, including rehome.
    // The tool description already covers the actions selected for this job.
    let action_fields = action.as_object_mut().ok_or("move action schema")?;
    action_fields.remove("required");
    action_fields.remove("title");
    let properties = action["properties"]
        .as_object_mut()
        .ok_or("action properties")?;
    if permissions.has_motion() {
        let goal = properties.get_mut("goal").ok_or("goal schema")?;
        select_goal_variants(goal, permissions, false);
    } else {
        properties.remove("goal");
    }
    if permissions.actions.iter().all(|action| action.is_direct()) {
        properties.remove("max_joint_speed_degrees_per_second");
    }
    if !permissions.allows_planned_moves() {
        properties.remove("waypoints");
        properties.remove("at_seconds");
        properties.remove("max_joint_acceleration_degrees_per_second_squared");
        properties.remove("max_joint_jerk_degrees_per_second_cubed");
    }
    if let Some(points) = properties.get_mut("waypoints") {
        let fields = points["items"]["properties"]
            .as_object_mut()
            .ok_or("waypoint fields")?;
        select_goal_variants(
            fields.get_mut("at").ok_or("waypoint configuration")?,
            permissions,
            true,
        );
        if !permissions.actions.contains(&JobAction::Gripper) {
            fields.remove("gripper_opening");
        }
    }
    if permissions.actions.contains(&JobAction::Gripper) {
        let opening = properties
            .get_mut("gripper_opening")
            .ok_or("opening schema")?;
        if let Some(opening) = opening.as_object_mut() {
            opening.remove("anyOf");
            opening.remove("default");
            opening.insert("type".into(), json!("number"));
        }
    } else {
        properties.remove("gripper_opening");
    }
    let required_actions: Vec<_> = [("goal", "object"), ("gripper_opening", "number")]
        .into_iter()
        .filter(|(name, _)| properties.contains_key(*name))
        .map(|(name, kind)| {
            json!({
                "required": [name],
                "properties": {name: {"type": kind}},
            })
        })
        .collect();
    action["anyOf"] = json!(required_actions);
    Ok(action)
}

/// Compose the model's job schema without exposing unused actions or control group selectors.
///
/// # Errors
/// The configuration is invalid or the generated server schema lacks a selected action.
pub fn job_tool_schema(configuration: &JobToolConfiguration) -> Result<Value, String> {
    configuration.validate()?;
    let source = model_arguments::<ControlGroupCommand>();
    let variants = inline_schema(&source, &source["$defs"]);
    let template = variants["oneOf"]
        .as_array()
        .ok_or("control group action variants")?
        .iter()
        .find(|variant| variant["properties"].get("goal").is_some())
        .ok_or("move action")?
        .clone();
    let step = if let Some(groups) = configuration.named_permissions() {
        let mut properties = serde_json::Map::new();
        for (name, permissions) in groups {
            properties.insert(
                name.to_owned(),
                job_action_schema(template.clone(), &permissions)?,
            );
        }
        json!({
            "type": "object", "additionalProperties": false, "required": ["control_groups"],
            "properties": {"control_groups": {"type": "object", "minProperties": 1, "additionalProperties": false,
                "properties": properties}}
        })
    } else {
        let action = job_action_schema(template, &configuration.default_permissions())?;
        if matches!(configuration.scope, JobScope::SingleControlGroup(_)) {
            action
        } else {
            json!({
                "type": "object", "additionalProperties": false, "required": ["control_groups"],
                "properties": {"control_groups": {"type": "object", "minProperties": 1, "additionalProperties": action,
                    "description": "The action for each control group, keyed by control group name."}}
            })
        }
    };
    Ok(
        json!({"type": "object", "additionalProperties": false, "required": ["steps", "purpose"],
        "properties": {
            "steps": {"type": "array", "minItems": 1, "items": step},
            "purpose": {"type": "string", "description": "A short description of what this job should accomplish."}
        }}),
    )
}

/// Supply the action tags omitted from model tool arguments.
pub fn tag_job_actions(steps: &mut serde_json::Value) {
    let Some(steps) = steps.as_array_mut() else {
        return;
    };
    for step in steps {
        let actions = match step
            .get_mut("control_groups")
            .and_then(serde_json::Value::as_object_mut)
        {
            Some(control_groups) => control_groups.values_mut().collect::<Vec<_>>(),
            None => vec![step],
        };
        for action in actions {
            let Some(fields) = action.as_object_mut() else {
                continue;
            };
            if !fields.contains_key("kind") {
                let kind = if fields.contains_key("goal") {
                    "move"
                } else if fields.contains_key("gripper_opening") {
                    "gripper"
                } else {
                    continue;
                };
                fields.insert("kind".into(), kind.into());
            }
        }
    }
}

/// Parse a specialized interface into the general server step representation.
///
/// # Errors
/// The arguments use an unavailable control group/action, omit an action, or are malformed.
pub fn parse_job_tool_arguments(
    mut arguments: Value,
    configuration: &JobToolConfiguration,
    selected_control_group: &str,
) -> Result<JobArguments, String> {
    configuration.validate()?;
    if let Some(steps) = arguments.get_mut("steps") {
        tag_job_actions(steps);
    }
    let job = match &configuration.scope {
        JobScope::SingleControlGroup(_) => {
            let arguments = serde_json::from_value::<SingleControlGroupJobArguments>(arguments)
                .map_err(|error| error.to_string())?;
            JobArguments {
                purpose: arguments.purpose,
                steps: arguments
                    .steps
                    .into_iter()
                    .map(|action| JobStep::single(selected_control_group, action))
                    .collect(),
            }
        }
        JobScope::NamedControlGroups(_) | JobScope::NamedTargets(_) | JobScope::AnyControlGroup => {
            serde_json::from_value::<JobArguments>(arguments).map_err(|error| error.to_string())?
        }
    };
    if job.purpose.trim().is_empty() {
        return Err("A job needs a purpose".into());
    }
    let steps = &job.steps;
    if steps.is_empty() {
        return Err("A job needs at least one step".into());
    }
    let named = configuration.named_permissions();
    let default_permissions = configuration.default_permissions();
    for step in steps {
        if step.control_groups.is_empty() {
            return Err("A step needs at least one control group".into());
        }
        for (control_group, action) in &step.control_groups {
            let permissions = match &named {
                Some(groups) => groups.get(control_group.as_str()).ok_or_else(|| {
                    format!("Control group {control_group} is not available in this job")
                })?,
                None => &default_permissions,
            };
            if step.control_groups.len() > 1 {
                if let Some(detail) = action.grouped_option_errors().next() {
                    return Err(format!("Control group {control_group}: {detail}"));
                }
                if permissions.capabilities.is_some_and(|group| {
                    !group.supports_joint_moves && group.command_space.is_none()
                }) {
                    return Err(format!(
                        "Grouped motion requires planned joint motion for {control_group}"
                    ));
                }
            }
            permissions.validate_action(control_group, action)?;
        }
    }
    Ok(job)
}

#[cfg(test)]
mod sequence_configuration_tests {
    use super::*;

    #[test]
    fn sequence_description_matches_available_actions_and_scope() {
        let single = RobotToolCapability::Job(JobToolConfiguration {
            scope: JobScope::SingleControlGroup(None),
            actions: BTreeSet::from([JobAction::Pose]),
        })
        .definition()
        .unwrap();
        assert!(single.description.contains("without stopping"));
        assert!(!single.description.contains("gripper_opening"));
        assert!(!single.description.contains("single-group step"));
        let step = &single.parameters["properties"]["steps"]["items"];
        assert!(
            step["description"]
                .as_str()
                .is_none_or(|text| !text.contains("gripper") && !text.contains("home"))
        );

        let named = RobotToolCapability::Job(JobToolConfiguration {
            scope: JobScope::NamedControlGroups(vec!["left".into(), "right".into()]),
            actions: BTreeSet::from([JobAction::Joints, JobAction::Gripper]),
        })
        .definition()
        .unwrap();
        assert!(named.description.contains("single-group step"));
        assert!(named.description.contains("gripper_opening"));

        let gripper_only = RobotToolCapability::Job(JobToolConfiguration {
            scope: JobScope::SingleControlGroup(None),
            actions: BTreeSet::from([JobAction::Gripper]),
        })
        .definition()
        .unwrap();
        assert!(!gripper_only.description.contains("waypoint"));
        assert!(
            gripper_only
                .description
                .contains("does not confirm a grasp")
        );
    }

    #[test]
    fn heterogeneous_groups_limit_goals_and_waypoints_to_their_own_capabilities() {
        let turntable = RobotControlGroupCapabilities {
            profile: None,
            command_space: None,
            description: None,
            effort_unit: None,
            joint_names: vec!["rotation".into()],
            joint_count: 1,
            supports_joint_moves: true,
            supports_pose_moves: false,
            gripper_access: Some(PlantAccess::ObservationOnly),
        };
        let policy = RobotControlGroupCapabilities {
            supports_joint_moves: false,
            supports_pose_moves: true,
            gripper_access: Some(PlantAccess::Commandable),
            ..turntable.clone()
        };
        let configuration = JobToolConfiguration {
            scope: JobScope::NamedTargets(BTreeMap::from([
                ("other".into(), turntable.clone().into()),
                ("table".into(), turntable.into()),
                ("arm".into(), policy.into()),
            ])),
            ..JobToolConfiguration::default()
        };
        let schema = job_tool_schema(&configuration).unwrap();
        let groups =
            &schema["properties"]["steps"]["items"]["properties"]["control_groups"]["properties"];
        let table = &groups["table"]["properties"];
        let waypoint = &table["waypoints"]["items"]["properties"];
        for goal in [&table["goal"], &waypoint["at"]] {
            let angles = &goal["properties"]["joints_degrees"];
            assert_eq!(angles["minItems"], 1);
            assert_eq!(angles["maxItems"], 1);
            assert!(angles["description"].as_str().unwrap().contains("rotation"));
        }
        assert!(waypoint.get("gripper_opening").is_none());
        let arm = &groups["arm"]["properties"];
        assert!(arm.get("waypoints").is_none());
        assert!(arm.get("at_seconds").is_none());
        assert!(arm["goal"]["properties"].get("position_mm").is_some());
        let parse = |groups| {
            parse_job_tool_arguments(
                json!({"purpose":"rotate", "steps":[{"control_groups":groups}]}),
                &configuration,
                "arm",
            )
        };
        let rotation = json!({"kind":"joints","joints":[0.1]});
        let wrong_length = json!({"kind":"joints","joints":[0.1,0.2]});
        let pose = json!({"kind":"pose","position":[0,0,0],
            "orientation":{"kind":"quaternion","quaternion":[0,0,0,1]}});
        let policy_move = json!({"goal":pose,"gripper_opening":0.5});
        parse(json!({"arm":policy_move})).unwrap();
        let timed = json!({"goal":rotation, "at_seconds":1});
        parse(json!({"table":timed})).unwrap();
        parse(json!({"table":{"goal":rotation},"other":{"goal":rotation}})).unwrap();
        for groups in [
            json!({"table":timed, "other":{"goal":rotation}}),
            json!({"table":{"goal":rotation},"arm":policy_move}),
            json!({"table":{"goal":wrong_length}}),
            json!({"table":{"goal":rotation,"waypoints":[{"at":wrong_length}]}}),
            json!({"table":{"goal":rotation,"waypoints":[{"at":pose}]}}),
            json!({"table":{"goal":rotation,"waypoints":[{"at":rotation,"gripper_opening":0.2}]}}),
            json!({"table":{"gripper_opening":0.2}}),
            json!({"arm":{"goal":pose,"at_seconds":1}}),
            json!({"arm":{"goal":rotation}}),
        ] {
            assert!(parse(groups).is_err());
        }
    }

    #[test]
    fn planar_goals_respect_the_group_range_and_never_become_waypoints() {
        let base = |motion| RobotControlGroupCapabilities {
            command_space: Some(CommandSpace::Planar {
                motion,
                meters_per_radian: 0.1,
                max_translation_meters: 0.35,
                max_yaw_radians: std::f64::consts::FRAC_PI_2,
            }),
            profile: None,
            description: None,
            effort_unit: None,
            joint_names: vec!["x".into(), "y".into(), "yaw".into()],
            joint_count: 3,
            supports_joint_moves: false,
            supports_pose_moves: false,
            gripper_access: None,
        };
        let configuration = |motion| JobToolConfiguration {
            scope: JobScope::SingleControlGroup(Some(base(motion).into())),
            ..JobToolConfiguration::default()
        };
        let configured = configuration(crate::PlanarMotion::Holonomic);
        let schema = job_tool_schema(&configured).unwrap();
        let fields = &schema["properties"]["steps"]["items"]["properties"];
        assert_eq!(fields.as_object().unwrap().len(), 1);
        let goal = &fields["goal"]["properties"];
        assert_eq!(goal["forward_mm"]["maximum"], 350.0);
        assert_eq!(goal["yaw_degrees"]["minimum"], -90.0);
        let parse = |action: Value, config| {
            let input = crate::normalize_robot_tool_arguments(
                json!({"purpose":"reposition", "steps":[action]}),
            )
            .unwrap();
            parse_job_tool_arguments(input, config, "base")
        };
        let drive = json!({"forward_mm": 350, "left_mm": 0, "yaw_degrees": 90});
        parse(json!({"goal":drive}), &configured).unwrap();

        let restricted = configuration(crate::PlanarMotion::StraightOrTurn);
        let restricted_schema = job_tool_schema(&restricted).unwrap();
        let movement = &restricted_schema["properties"]["steps"]["items"]["properties"]["goal"];
        assert_eq!(movement["properties"]["left_mm"]["const"], 0);
        for (forward, left, yaw, accepted) in [
            (-200, 0, 0, true),
            (0, 0, 90, true),
            (0, 5, 0, false),
            (10, 0, 5, false),
        ] {
            let action = json!({"goal":{"forward_mm":forward,"left_mm":left,"yaw_degrees":yaw}});
            assert_eq!(parse(action, &restricted).is_ok(), accepted);
        }
        for invalid in [
            json!({"goal":{"forward_mm":350,"left_mm":1,"yaw_degrees":0}}),
            json!({"goal":{"forward_mm":0,"left_mm":0,"yaw_degrees":91}}),
            json!({"goal":{"joints_degrees":[1,2,3]}}),
            json!({"goal":{"scalar":0.5}}),
            json!({"goal":drive,"max_joint_speed_degrees_per_second":1}),
            json!({"goal":drive,"at_seconds":1}),
        ] {
            assert!(parse(invalid, &configured).is_err());
        }
        let unscoped = JobToolConfiguration::default();
        for invalid in [
            json!({"goal":{"joints_degrees":[1]},"waypoints":[{"at":drive}]}),
            json!({"goal":{"scalar":1.1}}),
            json!({"goal":{"binary":1}}),
            json!({"goal":drive,"gripper_opening":0.5}),
        ] {
            assert!(parse(invalid, &unscoped).is_err());
        }
    }

    #[test]
    fn the_wire_rejects_an_arm_action_without_a_target() {
        for action in [
            json!({"kind": "move"}),
            json!({"kind": "move", "max_joint_speed": 0.5}),
            json!({"kind": "gripper"}),
        ] {
            let error = serde_json::from_value::<ControlGroupCommand>(action).unwrap_err();
            assert!(error.to_string().contains("missing field"), "{error}");
        }
        assert!(
            serde_json::from_value::<ControlGroupCommand>(
                json!({"kind": "gripper", "gripper_opening": 0.5})
            )
            .is_ok()
        );
    }

    #[test]
    fn a_single_arm_pose_gripper_interface_has_no_joint_or_arm_choices_and_rejects_them() {
        let configuration = JobToolConfiguration {
            scope: JobScope::SingleControlGroup(None),
            actions: BTreeSet::from([JobAction::Pose, JobAction::Gripper]),
        };
        let schema = job_tool_schema(&configuration).unwrap();
        let fields = &schema["properties"]["steps"]["items"]["properties"];
        assert!(fields.get("control_groups").is_none());
        assert!(fields["goal"]["properties"].get("joints_degrees").is_none());
        assert!(fields["goal"]["properties"].get("position_mm").is_some());
        assert!(fields.get("gripper_opening").is_some());
        let job = parse_job_tool_arguments(
            json!({"purpose": "Check motion", "steps": [{"gripper_opening": 0.5}]}),
            &configuration,
            "follower",
        )
        .unwrap();
        assert_eq!(
            job.steps[0].control_groups["follower"].gripper_opening(),
            Some(0.5)
        );
        for unavailable in [
            json!({"purpose": "Check motion", "steps": [{"goal": {"kind": "joints", "joints": [0.0]}}]}),
            json!({"purpose": "Check motion", "steps": [{"control_groups": {"right": {"gripper_opening": 0.5}}}]}),
            json!({"purpose": "Check motion", "steps": [{}]}),
        ] {
            assert!(parse_job_tool_arguments(unavailable, &configuration, "follower").is_err());
        }
    }

    #[test]
    fn named_arm_gripper_sequences_select_only_configured_arms_and_capabilities() {
        let configuration = JobToolConfiguration {
            scope: JobScope::NamedControlGroups(vec!["left".into(), "right".into()]),
            actions: BTreeSet::from([JobAction::Gripper]),
        };
        let schema = job_tool_schema(&configuration).unwrap();
        let control_group_fields =
            &schema["properties"]["steps"]["items"]["properties"]["control_groups"]["properties"];
        assert!(
            control_group_fields["left"]["properties"]
                .get("goal")
                .is_none()
        );
        let job = parse_job_tool_arguments(
            json!({"purpose": "Check motion", "steps": [{"control_groups": {
                "left": {"gripper_opening": 0.2}, "right": {"gripper_opening": 0.8}
            }}]}),
            &configuration,
            "left",
        )
        .unwrap();
        assert_eq!(job.steps[0].control_groups.len(), 2);
        assert_eq!(
            job.steps[0].control_groups["right"].gripper_opening(),
            Some(0.8)
        );
        assert!(
            parse_job_tool_arguments(
                json!({"purpose": "Check motion", "steps": [{"control_groups": {"other": {"gripper_opening": 0.5}}}]}),
                &configuration,
                "left"
            )
            .is_err()
        );
        assert!(
            JobToolConfiguration {
                scope: JobScope::NamedControlGroups(vec![]),
                ..configuration
            }
            .validate()
            .is_err()
        );
    }
}
