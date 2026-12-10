#![deny(clippy::disallowed_methods)]

use std::collections::{BTreeMap, BTreeSet};

use hebbian_contracts::{
    Approach, ArmControlMode, CompilationDiagnostic, CompilationDiagnosticCode as Code,
    CompiledArmCommand, CompiledGoal, CompiledOperation, CompiledWaypoint, MinimumSectionDuration,
    PoseOrientation,
};
pub(crate) use hebbian_contracts::{CompilationTarget, CompiledJobPlan, CompiledStep};
use sha2::{Digest, Sha256};

use hebbian_contracts::{
    ArmCommand, GripperOpening, Job, JobMoveGoal, JobWaypoint, JointSpeed, MAX_JOB_STEPS,
};

use crate::motion_values::is_valid_trajectory_limit;

pub(crate) fn requested_joints(action: &CompiledArmCommand) -> Option<&[f64]> {
    match action {
        CompiledArmCommand::Move {
            goal: CompiledGoal::Joints { joints },
            ..
        } => Some(joints),
        CompiledArmCommand::Move {
            goal: CompiledGoal::Pose { .. },
            ..
        }
        | CompiledArmCommand::Gripper { .. }
        | CompiledArmCommand::Rehome => None,
    }
}

// INVARIANT: Each barrier uses one configured controller. The runtime
// still checks live authority and feedback before executing it.
#[derive(Debug)]
pub(crate) struct VerifiedBarrier {
    controller_group: Option<String>,
    operations: CompiledStep,
}

impl VerifiedBarrier {
    pub(crate) fn operations(&self) -> &CompiledStep {
        &self.operations
    }
}

#[derive(Debug)]
pub(crate) struct VerifiedJobPlan {
    barriers: Vec<VerifiedBarrier>,
    arms: Vec<String>,
}

impl VerifiedJobPlan {
    pub(crate) fn new(
        plan: &CompiledJobPlan,
        targets: &BTreeMap<String, CompilationTarget>,
    ) -> Self {
        Self {
            arms: plan.arms.clone(),
            barriers: plan
                .steps
                .iter()
                .map(|operations| VerifiedBarrier {
                    controller_group: operations
                        .keys()
                        .next()
                        .and_then(|arm| targets[arm].controller_group.clone()),
                    operations: operations.clone(),
                })
                .collect(),
        }
    }

    pub(crate) fn barriers(&self) -> &[VerifiedBarrier] {
        &self.barriers
    }

    pub(crate) fn participating_arms(&self) -> &[String] {
        &self.arms
    }

    pub(crate) fn matches_targets(
        &self,
        original: &BTreeMap<String, CompilationTarget>,
        current: &BTreeMap<String, CompilationTarget>,
    ) -> bool {
        self.barriers.iter().all(|barrier| {
            barrier.operations.keys().all(|arm| {
                current.get(arm).is_some_and(|target| {
                    Some(target) == original.get(arm)
                        && target.controller_group == barrier.controller_group
                })
            })
        })
    }
}

pub(crate) fn compile(
    request: &Job,
    targets: &BTreeMap<String, CompilationTarget>,
) -> Result<CompiledJobPlan, Vec<CompilationDiagnostic>> {
    let mut diagnostics = Vec::new();
    check_program_shape(request, &mut diagnostics);
    resolve_arms_and_groups(request, targets, &mut diagnostics);
    let plan = check_and_lower_steps(request, targets, &mut diagnostics);
    if diagnostics.is_empty() {
        verify_compiled_plan(&plan, targets);
        Ok(plan)
    } else {
        Err(diagnostics)
    }
}

fn check_program_shape(request: &Job, diagnostics: &mut Vec<CompilationDiagnostic>) {
    let shape_error = if request.steps.is_empty() {
        Some((
            Code::EmptyJob,
            "A job must contain at least one step".into(),
        ))
    } else if request.steps.len() > MAX_JOB_STEPS {
        Some((
            Code::StepLimitExceeded,
            format!("A job may contain at most {MAX_JOB_STEPS} steps"),
        ))
    } else {
        None
    };
    if let Some((code, detail)) = shape_error {
        diagnostics.push(CompilationDiagnostic {
            code,
            step: None,
            arm: None,
            detail,
        });
    }
    for (step, source) in request.steps.iter().enumerate() {
        if source.arms.is_empty() {
            diagnostics.push(CompilationDiagnostic {
                code: Code::EmptyStep,
                step: Some(step),
                arm: None,
                detail: "A job step must contain at least one arm".into(),
            });
        }
    }
}

fn resolve_arms_and_groups(
    request: &Job,
    targets: &BTreeMap<String, CompilationTarget>,
    diagnostics: &mut Vec<CompilationDiagnostic>,
) {
    for (step, source) in request.steps.iter().enumerate() {
        let mut group = None;
        for arm in source.arms.keys() {
            let error = match targets.get(arm) {
                None => Some((Code::UnknownArm, "Unknown arm")),
                Some(target)
                    if *group.get_or_insert(target.controller_group.as_deref())
                        != target.controller_group.as_deref() =>
                {
                    Some((
                        Code::CrossControllerStep,
                        "A synchronized step must use arms on one controller",
                    ))
                }
                Some(_) => None,
            };
            if let Some((code, detail)) = error {
                diagnostics.push(CompilationDiagnostic {
                    code,
                    step: Some(step),
                    arm: Some(arm.clone()),
                    detail: detail.into(),
                });
            }
        }
    }
}

// INVARIANT: The verifier admits only values the typed lowering can represent.
#[allow(clippy::unreachable)]
fn check_and_lower_steps(
    request: &Job,
    targets: &BTreeMap<String, CompilationTarget>,
    diagnostics: &mut Vec<CompilationDiagnostic>,
) -> CompiledJobPlan {
    let steps: Vec<CompiledStep> = request
        .steps
        .iter()
        .enumerate()
        .map(|(step, source)| {
            source
                .arms
                .iter()
                .filter_map(|(arm, action)| {
                    let mut valid = true;
                    check_action(
                        action,
                        targets.get(arm),
                        source.arms.len() > 1,
                        &mut |code, detail| {
                            valid = false;
                            diagnostics.push(CompilationDiagnostic {
                                code,
                                step: Some(step),
                                arm: Some(arm.clone()),
                                detail: detail.into(),
                            });
                        },
                    );
                    if !valid || !targets.contains_key(arm) {
                        return None;
                    }
                    let Ok(compiled) = compile_arm_action(action.clone()) else {
                        unreachable!("the action was validated before lowering");
                    };
                    let Ok(identity) = serde_json::to_vec(&(arm, &compiled)) else {
                        unreachable!("a compiled operation contains only serializable values");
                    };
                    Some((
                        arm.clone(),
                        CompiledOperation {
                            source_operation_id: format!("{:x}", Sha256::digest(identity)),
                            action: compiled,
                        },
                    ))
                })
                .collect()
        })
        .collect();
    let arms = steps
        .iter()
        .flat_map(|step| step.keys().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    CompiledJobPlan { steps, arms }
}

fn verify_compiled_plan(plan: &CompiledJobPlan, targets: &BTreeMap<String, CompilationTarget>) {
    debug_assert!(!plan.steps.is_empty() && plan.steps.len() <= MAX_JOB_STEPS);
    debug_assert!(plan.steps.iter().all(|step| {
        let mut groups = step.keys().map(|arm| &targets[arm].controller_group);
        groups
            .next()
            .is_some_and(|group| groups.all(|other| other == group))
    }));
}

fn check_goal(
    goal: &CompiledGoal,
    target: Option<&CompilationTarget>,
    report: &mut impl FnMut(Code, &str),
) {
    match goal {
        CompiledGoal::Joints { joints } => {
            if joints.iter().any(|joint| !joint.is_finite()) {
                report(Code::NonFiniteValue, "Joint targets must be finite");
            }
            if let Some(target) = target {
                if target.control_mode != ArmControlMode::PlannedIk {
                    report(
                        Code::UnsupportedControlMode,
                        "This arm does not support joint movements",
                    );
                }
                if joints.len() != target.joint_count {
                    report(
                        Code::InvalidJointCount,
                        "Joint targets must match the configured joint count",
                    );
                }
                for (index, (joint, [lower, upper])) in
                    joints.iter().zip(&target.joint_limits).enumerate()
                {
                    if joint.is_finite() && (joint < lower || joint > upper) {
                        report(
                            Code::JointOutOfBounds,
                            &format!("Joint {index} target is outside [{lower}, {upper}]"),
                        );
                    }
                }
            }
        }
        CompiledGoal::Pose {
            position,
            orientation,
        } => {
            if position.iter().any(|coordinate| !coordinate.is_finite()) {
                report(Code::NonFiniteValue, "Pose positions must be finite");
            }
            if target.is_some_and(|target| target.control_mode == ArmControlMode::ObservationOnly) {
                report(
                    Code::UnsupportedControlMode,
                    "This arm does not support pose movements",
                );
            }
            let axis = target.map_or(hebbian_contracts::JawClosingAxis::X, |target| {
                target.jaw_closing_axis
            });
            let finite = match orientation {
                PoseOrientation::Quaternion { quaternion } => {
                    quaternion.iter().all(|value| value.is_finite())
                }
                PoseOrientation::Grasp {
                    approach,
                    jaw_yaw_radians,
                } => {
                    let finite_approach = match approach {
                        Approach::Named(_) => true,
                        Approach::Direction(direction) => {
                            direction.iter().all(|value| value.is_finite())
                        }
                    };
                    finite_approach && jaw_yaw_radians.is_finite()
                }
            };
            if !finite {
                report(
                    Code::NonFiniteValue,
                    "Pose orientation components must be finite",
                );
            } else if crate::orientation::pose_orientation_rotation(*orientation, axis).is_err() {
                report(Code::InvalidOrientation, "Invalid pose orientation");
            }
        }
    }
}

fn check_limit(
    requested: Option<f64>,
    ceiling: Option<f64>,
    quantity: &str,
    report: &mut impl FnMut(Code, &str),
) {
    if let Some(value) = requested {
        if !is_valid_trajectory_limit(value) {
            let code = if value.is_finite() {
                Code::InvalidMotionLimit
            } else {
                Code::NonFiniteValue
            };
            report(
                code,
                &format!("A joint {quantity} must be positive and finite"),
            );
        } else if let Some(ceiling) = ceiling
            && value > ceiling
        {
            report(
                Code::MotionLimitExceedsProfile,
                &format!("Requested joint {quantity} exceeds the arm profile ceiling of {ceiling}"),
            );
        }
    }
}

fn check_action(
    action: &ArmCommand,
    target: Option<&CompilationTarget>,
    grouped: bool,
    report: &mut impl FnMut(Code, &str),
) {
    let planned = target.is_none_or(|target| target.control_mode == ArmControlMode::PlannedIk);
    if grouped {
        check_grouped_action(action, target, planned, report);
    }
    let mut requires_gripper = action.gripper_opening().is_some();
    if let Some(opening) = action.gripper_opening()
        && GripperOpening::try_from(opening).is_err()
    {
        report(
            Code::InvalidGripperOpening,
            "A gripper opening must be finite and between 0 and 1",
        );
    }
    match action {
        ArmCommand::Rehome { .. } => {
            if !planned {
                report(
                    Code::UnsupportedControlMode,
                    "Returning home requires a planned joint move",
                );
            }
        }
        ArmCommand::Gripper {
            max_joint_speed, ..
        } => {
            check_limit(*max_joint_speed, None, "speed", report);
        }
        ArmCommand::Move {
            goal,
            waypoints,
            at_seconds,
            max_joint_speed,
            max_joint_acceleration,
            max_joint_jerk,
            ..
        } => {
            let (goal, goal_speed) = lower_goal(goal.clone());
            check_goal(&goal, target, report);
            for waypoint in waypoints {
                check_goal(&waypoint.at, target, report);
                requires_gripper |= waypoint.gripper_opening.is_some();
            }
            check_limit(goal_speed, None, "speed", report);
            check_limit(*max_joint_speed, None, "speed", report);
            check_limit(
                *max_joint_acceleration,
                target.map(|target| target.trajectory_limits.acceleration_limit),
                "acceleration",
                report,
            );
            check_limit(
                *max_joint_jerk,
                target.map(|target| target.trajectory_limits.jerk_limit),
                "jerk",
                report,
            );
            if let Err(detail) = compile_move_timing(waypoints.clone(), *at_seconds) {
                report(Code::InvalidTimingSchedule, detail);
            }
            let has_limits = max_joint_acceleration.is_some() || max_joint_jerk.is_some();
            if !planned {
                for (present, detail) in [
                    (at_seconds.is_some(), "Timing requires a planned move"),
                    (
                        !waypoints.is_empty(),
                        "Continuous moves require a planned move",
                    ),
                    (
                        has_limits,
                        "Per-move acceleration and jerk require an IK move",
                    ),
                ] {
                    if present {
                        report(Code::UnsupportedControlMode, detail);
                    }
                }
            }
        }
    }
    if requires_gripper && target.is_some_and(|target| !target.has_gripper) {
        report(Code::MissingGripper, "This arm has no gripper");
    }
}

fn check_grouped_action(
    action: &ArmCommand,
    target: Option<&CompilationTarget>,
    planned: bool,
    report: &mut impl FnMut(Code, &str),
) {
    if !planned {
        report(
            Code::GroupedStepUnsupported,
            "Grouped motion requires planned IK",
        );
    }
    if target.is_some_and(|target| !target.supports_grouped_clearance) {
        report(
            Code::GroupedClearanceUnavailable,
            "Grouped motion requires a base pose and collision geometry",
        );
    }
    match action {
        ArmCommand::Rehome { .. } => report(
            Code::GroupedStepUnsupported,
            "Returning home requires its own step",
        ),
        ArmCommand::Gripper { .. } => report(
            Code::GroupedStepUnsupported,
            "Moving a jaw requires its own step",
        ),
        ArmCommand::Move {
            waypoints,
            at_seconds,
            max_joint_acceleration,
            max_joint_jerk,
            gripper_opening,
            ..
        } => {
            for (present, detail) in [
                (!waypoints.is_empty(), "Waypoints require a single-arm step"),
                (at_seconds.is_some(), "Timing requires a single-arm step"),
                (
                    max_joint_acceleration.is_some(),
                    "Custom acceleration requires a single-arm step",
                ),
                (
                    max_joint_jerk.is_some(),
                    "Custom jerk requires a single-arm step",
                ),
                (
                    gripper_opening.is_some(),
                    "Moving a jaw requires its own step",
                ),
            ] {
                if present {
                    report(Code::GroupedStepUnsupported, detail);
                }
            }
        }
    }
}

fn lower_goal(goal: JobMoveGoal) -> (CompiledGoal, Option<f64>) {
    match goal {
        JobMoveGoal::Joints {
            joints,
            max_joint_speed,
        } => (CompiledGoal::Joints { joints }, max_joint_speed),
        JobMoveGoal::Pose {
            position,
            orientation,
            max_joint_speed,
        } => (
            CompiledGoal::Pose {
                position,
                orientation,
            },
            max_joint_speed,
        ),
    }
}

fn compile_arm_action(action: ArmCommand) -> Result<CompiledArmCommand, &'static str> {
    let speed = |requested: Option<f64>| {
        requested
            .map(JointSpeed::new)
            .transpose()
            .map_err(|_| "A joint speed must be positive and finite")
    };
    let opening = |requested| {
        GripperOpening::try_from(requested)
            .map_err(|_| "A gripper opening must be finite and between 0 and 1")
    };
    match action {
        ArmCommand::Rehome { .. } => Ok(CompiledArmCommand::Rehome),
        ArmCommand::Move {
            waypoints,
            goal,
            at_seconds,
            gripper_opening,
            max_joint_speed,
            max_joint_acceleration,
            max_joint_jerk,
        } => {
            let (waypoints, minimum_duration_seconds) = compile_move_timing(waypoints, at_seconds)?;
            let (goal, movement_speed) = lower_goal(goal);
            let max_joint_speed = speed(max_joint_speed.or(movement_speed))?;
            if !max_joint_acceleration.is_none_or(is_valid_trajectory_limit) {
                return Err("A joint acceleration must be positive and finite");
            }
            if !max_joint_jerk.is_none_or(is_valid_trajectory_limit) {
                return Err("A joint jerk must be positive and finite");
            }
            Ok(CompiledArmCommand::Move {
                waypoints,
                goal,
                minimum_duration_seconds,
                gripper_opening: gripper_opening.map(opening).transpose()?,
                max_joint_speed,
                max_joint_acceleration,
                max_joint_jerk,
            })
        }
        ArmCommand::Gripper {
            gripper_opening,
            max_joint_speed,
        } => {
            let max_joint_speed = speed(max_joint_speed)?;
            Ok(CompiledArmCommand::Gripper {
                opening: opening(gripper_opening)?,
                max_joint_speed,
            })
        }
    }
}

fn compile_move_timing(
    waypoints: Vec<JobWaypoint>,
    goal_seconds: Option<f64>,
) -> Result<(Vec<CompiledWaypoint>, Option<MinimumSectionDuration>), &'static str> {
    let mut previous_arrival_seconds = None;
    let mut compile_arrival = |arrival: Option<f64>| {
        if arrival.is_some() != goal_seconds.is_some() {
            return Err("Set at_seconds on every waypoint and the goal, or omit all times");
        }
        let Some(arrival_seconds) = arrival else {
            return Ok(None);
        };
        if !arrival_seconds.is_finite() || arrival_seconds < 0.0 {
            return Err("at_seconds must be finite and non-negative");
        }
        if previous_arrival_seconds.is_some_and(|previous| arrival_seconds <= previous) {
            return Err("at_seconds must strictly increase from waypoint to goal");
        }
        let section_seconds = arrival_seconds - previous_arrival_seconds.unwrap_or(0.0);
        previous_arrival_seconds = Some(arrival_seconds);
        MinimumSectionDuration::try_from(section_seconds).map(Some)
    };
    let compiled_waypoints = waypoints
        .into_iter()
        .map(|waypoint| {
            compile_arrival(waypoint.at_seconds).map(|minimum_duration_seconds| CompiledWaypoint {
                at: waypoint.at,
                gripper_opening: waypoint.gripper_opening,
                minimum_duration_seconds,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((compiled_waypoints, compile_arrival(goal_seconds)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn planned_target() -> CompilationTarget {
        CompilationTarget {
            controller_group: Some("controller".into()),
            configuration_identity: "fixture".into(),
            joint_count: 1,
            joint_limits: vec![[-1.0, 1.0]],
            jaw_closing_axis: hebbian_contracts::JawClosingAxis::X,
            max_joint_speed: 2.0,
            trajectory_limits: hebbian_contracts::TrajectoryLimits {
                acceleration_limit: 2.0,
                jerk_limit: 10.0,
            },
            control_mode: ArmControlMode::PlannedIk,
            has_gripper: true,
            supports_grouped_clearance: true,
        }
    }

    fn joint_move(joint: f64) -> ArmCommand {
        ArmCommand::Move {
            goal: JobMoveGoal::Joints {
                joints: vec![joint],
                max_joint_speed: None,
            },
            waypoints: vec![],
            at_seconds: None,
            gripper_opening: None,
            max_joint_speed: None,
            max_joint_acceleration: None,
            max_joint_jerk: None,
        }
    }

    #[test]
    fn operation_identity_survives_reordering_and_compilation_is_deterministic() {
        let targets = BTreeMap::from([("arm".into(), planned_target())]);
        let mut job = Job {
            steps: vec![
                hebbian_contracts::JobStep::single("arm", joint_move(0.1)),
                hebbian_contracts::JobStep::single("arm", joint_move(0.2)),
            ],
        };
        let original = compile(&job, &targets).unwrap();
        let repeated = compile(&job, &targets).unwrap();
        assert_eq!(
            serde_json::to_vec(&original).unwrap(),
            serde_json::to_vec(&repeated).unwrap()
        );
        job.steps.swap(0, 1);
        let reordered = compile(&job, &targets).unwrap();
        assert_eq!(
            original.steps[0]["arm"].source_operation_id,
            reordered.steps[1]["arm"].source_operation_id
        );
    }

    #[test]
    fn independent_static_errors_include_bounds_and_both_profile_ceilings() {
        let targets = BTreeMap::from([("arm".into(), planned_target())]);
        let mut invalid = joint_move(2.0);
        if let ArmCommand::Move {
            max_joint_acceleration,
            max_joint_jerk,
            ..
        } = &mut invalid
        {
            *max_joint_acceleration = Some(3.0);
            *max_joint_jerk = Some(11.0);
        }
        let job = Job {
            steps: vec![
                hebbian_contracts::JobStep {
                    arms: BTreeMap::new(),
                },
                hebbian_contracts::JobStep::single("missing", joint_move(0.0)),
                hebbian_contracts::JobStep::single("arm", invalid),
            ],
        };
        let codes: Vec<_> = compile(&job, &targets)
            .unwrap_err()
            .into_iter()
            .map(|diagnostic| (diagnostic.step, diagnostic.code))
            .collect();
        assert_eq!(
            codes,
            [
                (Some(0), Code::EmptyStep),
                (Some(1), Code::UnknownArm),
                (Some(2), Code::JointOutOfBounds),
                (Some(2), Code::MotionLimitExceedsProfile),
                (Some(2), Code::MotionLimitExceedsProfile),
            ]
        );
    }

    #[test]
    fn grouped_steps_require_compatible_planned_motion_without_single_arm_options() {
        let mut targets = BTreeMap::from([
            ("left".into(), planned_target()),
            ("right".into(), planned_target()),
        ]);
        let mut job = Job {
            steps: vec![hebbian_contracts::JobStep {
                arms: BTreeMap::from([
                    ("left".into(), joint_move(0.0)),
                    ("right".into(), joint_move(0.2)),
                ]),
            }],
        };
        assert!(compile(&job, &targets).is_ok());
        targets.get_mut("right").unwrap().controller_group = Some("different".into());
        targets.get_mut("right").unwrap().supports_grouped_clearance = false;
        targets.get_mut("right").unwrap().control_mode = ArmControlMode::LearnedPolicy;
        let diagnostics = compile(&job, &targets).unwrap_err();
        for code in [
            Code::CrossControllerStep,
            Code::GroupedClearanceUnavailable,
            Code::GroupedStepUnsupported,
        ] {
            assert!(diagnostics.iter().any(|diagnostic| diagnostic.code == code));
        }
        targets.insert("right".into(), planned_target());
        let mut modified = joint_move(0.0);
        if let ArmCommand::Move {
            waypoints,
            at_seconds,
            gripper_opening,
            max_joint_acceleration,
            max_joint_jerk,
            ..
        } = &mut modified
        {
            waypoints.push(JobWaypoint {
                at: CompiledGoal::Joints { joints: vec![0.1] },
                at_seconds: Some(0.5),
                gripper_opening: None,
            });
            *at_seconds = Some(1.0);
            *gripper_opening = Some(0.5);
            *max_joint_acceleration = Some(1.0);
            *max_joint_jerk = Some(5.0);
        }
        for (action, count) in [
            (modified, 5),
            (
                ArmCommand::Rehome {
                    kind: hebbian_contracts::RehomeKind::Rehome,
                },
                1,
            ),
            (
                ArmCommand::Gripper {
                    gripper_opening: 0.5,
                    max_joint_speed: None,
                },
                1,
            ),
        ] {
            job.steps[0].arms.insert("left".into(), action);
            let diagnostics = compile(&job, &targets).unwrap_err();
            assert_eq!(diagnostics.len(), count);
            assert!(
                diagnostics
                    .iter()
                    .all(|diagnostic| diagnostic.code == Code::GroupedStepUnsupported)
            );
        }
    }

    #[test]
    fn timing_requires_a_complete_increasing_schedule_on_one_arm() {
        let target = CompilationTarget {
            controller_group: None,
            configuration_identity: "config".into(),
            joint_count: 1,
            jaw_closing_axis: hebbian_contracts::JawClosingAxis::X,
            control_mode: ArmControlMode::PlannedIk,
            joint_limits: vec![[-1.0, 1.0]],
            max_joint_speed: 2.0,
            trajectory_limits: hebbian_contracts::TrajectoryLimits {
                acceleration_limit: 2.0,
                jerk_limit: 10.0,
            },
            supports_grouped_clearance: true,
            has_gripper: true,
        };
        let targets = BTreeMap::from([("arm".into(), target.clone()), ("other".into(), target)]);
        let request = |waypoint_seconds, goal_seconds| Job {
            steps: vec![hebbian_contracts::JobStep::single(
                "arm",
                ArmCommand::Move {
                    goal: JobMoveGoal::Joints {
                        joints: vec![0.2],
                        max_joint_speed: None,
                    },
                    waypoints: vec![JobWaypoint {
                        at: CompiledGoal::Joints { joints: vec![0.1] },
                        at_seconds: waypoint_seconds,
                        gripper_opening: None,
                    }],
                    at_seconds: goal_seconds,
                    gripper_opening: None,
                    max_joint_speed: None,
                    max_joint_acceleration: None,
                    max_joint_jerk: None,
                },
            )],
        };

        for (waypoint_seconds, goal_seconds, message) in [
            (None, Some(1.0), "every waypoint"),
            (Some(0.5), None, "every waypoint"),
            (Some(1.0), Some(1.0), "strictly increase"),
            (Some(2.0), Some(1.0), "strictly increase"),
            (Some(-0.1), Some(1.0), "non-negative"),
            (Some(0.5), Some(f64::INFINITY), "finite"),
        ] {
            let errors = compile(&request(waypoint_seconds, goal_seconds), &targets).unwrap_err();
            let error = &errors[0];
            assert_eq!(error.step, Some(0));
            assert!(error.detail.contains(message));
        }
        compile(&request(Some(0.0), Some(1.0)), &targets).unwrap();
        let mut timed = request(Some(0.25), Some(1.0));
        let program = compile(&timed, &targets).unwrap();
        let CompiledArmCommand::Move {
            waypoints,
            minimum_duration_seconds,
            ..
        } = &program.steps[0]["arm"].action
        else {
            panic!("Expected a compiled move");
        };
        assert_eq!(
            waypoints[0].minimum_duration_seconds.map(f64::from),
            Some(0.25)
        );
        assert_eq!(minimum_duration_seconds.map(f64::from), Some(0.75));
        timed.steps[0].arms.insert(
            "other".into(),
            ArmCommand::Gripper {
                gripper_opening: 0.5,
                max_joint_speed: None,
            },
        );
        assert!(
            compile(&timed, &targets)
                .unwrap_err()
                .iter()
                .any(|diagnostic| diagnostic.code == Code::GroupedStepUnsupported)
        );
    }

    #[test]
    fn a_pose_only_arm_rejects_planned_move_options_during_compilation() {
        let targets = BTreeMap::from([(
            "policy".into(),
            CompilationTarget {
                controller_group: None,
                configuration_identity: "policy-config".into(),
                joint_count: 5,
                jaw_closing_axis: hebbian_contracts::JawClosingAxis::X,
                control_mode: ArmControlMode::LearnedPolicy,
                joint_limits: vec![[-1.0, 1.0]],
                max_joint_speed: 2.0,
                trajectory_limits: hebbian_contracts::TrajectoryLimits {
                    acceleration_limit: 2.0,
                    jerk_limit: 10.0,
                },
                supports_grouped_clearance: true,
                has_gripper: true,
            },
        )]);
        let goal = JobMoveGoal::Pose {
            position: [0.2, 0.0, 0.1],
            orientation: hebbian_contracts::PoseOrientation::Quaternion {
                quaternion: [0.0, 0.0, 0.0, 1.0],
            },
            max_joint_speed: None,
        };
        let request = |at_seconds, waypoints, max_joint_acceleration, max_joint_jerk| Job {
            steps: vec![hebbian_contracts::JobStep::single(
                "policy",
                ArmCommand::Move {
                    goal: goal.clone(),
                    waypoints,
                    at_seconds,
                    gripper_opening: None,
                    max_joint_speed: None,
                    max_joint_acceleration,
                    max_joint_jerk,
                },
            )],
        };

        let untimed = request(None, vec![], None, None);
        compile(&untimed, &targets).unwrap();
        let waypoint = JobWaypoint {
            at: CompiledGoal::Pose {
                position: [0.15, 0.0, 0.1],
                orientation: hebbian_contracts::PoseOrientation::Quaternion {
                    quaternion: [0.0, 0.0, 0.0, 1.0],
                },
            },
            at_seconds: None,
            gripper_opening: None,
        };
        for (mut unsupported, detail) in [
            (
                request(Some(1.0), vec![], None, None),
                "Timing requires a planned move",
            ),
            (
                request(None, vec![waypoint], None, None),
                "Continuous moves require a planned move",
            ),
            (
                request(None, vec![], Some(2.0), None),
                "Per-move acceleration and jerk require an IK move",
            ),
            (
                request(None, vec![], None, Some(2.0)),
                "Per-move acceleration and jerk require an IK move",
            ),
        ] {
            unsupported.steps.insert(0, untimed.steps[0].clone());
            let diagnostics = compile(&unsupported, &targets).unwrap_err();
            let diagnostic = &diagnostics[0];
            assert_eq!(diagnostic.step, Some(1));
            assert_eq!(diagnostic.arm.as_deref(), Some("policy"));
            assert_eq!(diagnostic.detail, detail);
        }
    }

    #[test]
    fn invalid_target_identifies_the_later_step_and_arm() {
        let request = Job {
            steps: vec![
                hebbian_contracts::JobStep::single(
                    "left",
                    ArmCommand::Gripper {
                        gripper_opening: 0.5,
                        max_joint_speed: None,
                    },
                ),
                hebbian_contracts::JobStep::single(
                    "right",
                    ArmCommand::Gripper {
                        gripper_opening: 1.5,
                        max_joint_speed: None,
                    },
                ),
            ],
        };
        let targets = ["left", "right"]
            .into_iter()
            .map(|arm| {
                (
                    arm.into(),
                    CompilationTarget {
                        controller_group: None,
                        configuration_identity: "fixture".into(),
                        joint_count: 1,
                        jaw_closing_axis: hebbian_contracts::JawClosingAxis::X,
                        control_mode: ArmControlMode::PlannedIk,
                        joint_limits: vec![[-1.0, 1.0]],
                        max_joint_speed: 2.0,
                        trajectory_limits: hebbian_contracts::TrajectoryLimits {
                            acceleration_limit: 2.0,
                            jerk_limit: 10.0,
                        },
                        supports_grouped_clearance: true,
                        has_gripper: true,
                    },
                )
            })
            .collect();
        let diagnostics = compile(&request, &targets).err().unwrap();
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.step, Some(1));
        assert_eq!(diagnostic.arm.as_deref(), Some("right"));
        assert_eq!(
            diagnostic.to_string(),
            "Step 2, arm right: A gripper opening must be finite and between 0 and 1"
        );
    }

    #[test]
    fn invalid_motion_caps_in_a_later_step_reject_the_whole_sequence() {
        let move_action = |max_joint_acceleration, max_joint_jerk| ArmCommand::Move {
            at_seconds: None,
            waypoints: vec![],
            goal: JobMoveGoal::Joints {
                joints: vec![0.1],
                max_joint_speed: None,
            },
            gripper_opening: None,
            max_joint_speed: None,
            max_joint_acceleration,
            max_joint_jerk,
        };
        let step = |acceleration, jerk| {
            hebbian_contracts::JobStep::single("arm", move_action(acceleration, jerk))
        };
        let targets = BTreeMap::from([(
            "arm".into(),
            CompilationTarget {
                controller_group: None,
                configuration_identity: "fixture".into(),
                joint_count: 1,
                jaw_closing_axis: hebbian_contracts::JawClosingAxis::X,
                control_mode: ArmControlMode::PlannedIk,
                joint_limits: vec![[-1.0, 1.0]],
                max_joint_speed: 2.0,
                trajectory_limits: hebbian_contracts::TrajectoryLimits {
                    acceleration_limit: 2.0,
                    jerk_limit: 10.0,
                },
                supports_grouped_clearance: true,
                has_gripper: false,
            },
        )]);
        let mut request = Job {
            steps: vec![step(None, None), step(Some(2.0), Some(10.0))],
        };

        assert!(compile(&request, &targets).is_ok());

        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            for (acceleration, jerk, quantity) in [
                (Some(invalid), None, "acceleration"),
                (None, Some(invalid), "jerk"),
            ] {
                request.steps[1] = step(acceleration, jerk);
                let diagnostics = compile(&request, &targets).unwrap_err();
                let diagnostic = &diagnostics[0];
                assert_eq!(diagnostic.step, Some(1));
                assert_eq!(diagnostic.arm.as_deref(), Some("arm"));
                assert_eq!(
                    diagnostic.detail,
                    format!("A joint {quantity} must be positive and finite")
                );
            }
        }
    }

    #[test]
    fn both_resources_use_the_same_effective_step_speed() {
        let step = |gripper_speed| ArmCommand::Move {
            at_seconds: None,
            waypoints: vec![],
            goal: JobMoveGoal::Joints {
                joints: vec![0.1],
                max_joint_speed: Some(0.7),
            },
            gripper_opening: Some(0.5),
            max_joint_speed: gripper_speed,
            max_joint_acceleration: None,
            max_joint_jerk: None,
        };
        for (requested, expected) in [(None, 0.7), (Some(0.3), 0.3)] {
            let compiled = compile_arm_action(step(requested)).unwrap();
            assert!(matches!(
                compiled,
                CompiledArmCommand::Move {
                    goal: CompiledGoal::Joints { .. },
                    gripper_opening: Some(_),
                    max_joint_speed: Some(speed),
                    ..
                } if (speed.radians_per_second() - expected).abs() < f64::EPSILON
            ));
        }
    }
}
