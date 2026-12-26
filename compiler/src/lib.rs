#![deny(clippy::disallowed_methods)]

use std::collections::{BTreeMap, BTreeSet};

use hebbian_contracts::{
    Approach, ArmCommand, ArmControlMode, CompilationDiagnostic, CompilationTarget,
    CompiledGroupArmMove, CompiledJobPlan, CompiledSingleArmOp, CompiledStep, CompiledWaypoint,
    ContinuousWaypoints, GripperOpening, GroupedArmMoves, Job, JobWaypoint, JointSpeed,
    MAX_JOB_STEPS, MinimumSectionDuration, MoveGoal, PoseOrientation, TrajectoryLimits,
};
use hebbian_robot_geometry::orientation::pose_orientation_rotation;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn compile(
    request: &Job,
    targets: &BTreeMap<String, CompilationTarget>,
) -> Result<CompiledJobPlan, Vec<CompilationDiagnostic>> {
    let mut diagnostics = Vec::new();
    check_program_shape(request, &mut diagnostics);
    resolve_arms_and_groups(request, targets, &mut diagnostics);
    check_steps(request, targets, &mut diagnostics);
    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }
    lower_steps(request, targets)
}

fn check_program_shape(request: &Job, diagnostics: &mut Vec<CompilationDiagnostic>) {
    let shape_error = if request.steps.is_empty() {
        Some("A job must contain at least one step".into())
    } else if request.steps.len() > MAX_JOB_STEPS {
        Some(format!("A job may contain at most {MAX_JOB_STEPS} steps"))
    } else {
        None
    };
    if let Some(detail) = shape_error {
        diagnostics.push(CompilationDiagnostic {
            step: None,
            arm: None,
            detail,
        });
    }
    for (step, source) in request.steps.iter().enumerate() {
        if source.arms.is_empty() {
            diagnostics.push(CompilationDiagnostic {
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
                None => Some("Unknown arm"),
                Some(target)
                    if *group.get_or_insert(target.controller_group.as_deref())
                        != target.controller_group.as_deref() =>
                {
                    Some("A synchronized step must use arms on one controller")
                }
                Some(_) => None,
            };
            if let Some(detail) = error {
                diagnostics.push(CompilationDiagnostic {
                    step: Some(step),
                    arm: Some(arm.clone()),
                    detail: detail.into(),
                });
            }
        }
    }
}

fn check_steps(
    request: &Job,
    targets: &BTreeMap<String, CompilationTarget>,
    diagnostics: &mut Vec<CompilationDiagnostic>,
) {
    for (step, source) in request.steps.iter().enumerate() {
        for (arm, action) in &source.arms {
            check_action(
                action,
                targets.get(arm),
                source.arms.len() > 1,
                &mut |detail| {
                    diagnostics.push(CompilationDiagnostic {
                        step: Some(step),
                        arm: Some(arm.clone()),
                        detail: detail.into(),
                    });
                },
            );
        }
    }
}

fn lower_steps(
    request: &Job,
    targets: &BTreeMap<String, CompilationTarget>,
) -> Result<CompiledJobPlan, Vec<CompilationDiagnostic>> {
    let mut steps = Vec::with_capacity(request.steps.len());
    for (step_index, step) in request.steps.iter().enumerate() {
        let mut actions = step.arms.iter();
        let Some((arm, first)) = actions.next() else {
            continue;
        };
        let target = &targets[arm];
        let controller_group = target.controller_group.clone();
        let diagnostic = |arm: &str, detail: &str| {
            vec![CompilationDiagnostic {
                step: Some(step_index),
                arm: Some(arm.into()),
                detail: detail.into(),
            }]
        };
        if actions.len() == 0 {
            let op = compile_arm_action(first.clone(), target)
                .map_err(|detail| diagnostic(arm, detail))?;
            steps.push(CompiledStep::SingleArm {
                arm: arm.clone(),
                controller_group,
                op,
            });
        } else {
            let moves = step
                .arms
                .iter()
                .map(|(arm, source)| match source {
                    ArmCommand::Move {
                        goal,
                        max_joint_speed,
                        ..
                    } => Ok((
                        arm.clone(),
                        CompiledGroupArmMove {
                            goal: goal.clone(),
                            max_joint_speed: compile_speed(*max_joint_speed)
                                .map_err(|detail| diagnostic(arm, detail))?,
                        },
                    )),
                    ArmCommand::Gripper { .. } | ArmCommand::Rehome => {
                        Err(diagnostic(arm, "Grouped steps require an arm move"))
                    }
                })
                .collect::<Result<BTreeMap<_, _>, _>>()?;
            let moves =
                GroupedArmMoves::try_from(moves).map_err(|detail| diagnostic(arm, detail))?;
            steps.push(CompiledStep::SynchronizedGroup {
                controller_group,
                moves,
            });
        }
    }
    let arms = steps
        .iter()
        .flat_map(CompiledStep::arms)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(CompiledJobPlan { steps, arms })
}

fn check_goal(goal: &MoveGoal, target: Option<&CompilationTarget>, report: &mut impl FnMut(&str)) {
    match goal {
        MoveGoal::Joints { joints } => {
            if joints.iter().any(|joint| !joint.is_finite()) {
                report("Joint targets must be finite");
            }
            if let Some(target) = target {
                if !target.control_mode.supports_joint_moves() {
                    report("This arm does not support joint movements");
                }
                if joints.len() != target.joint_count {
                    report("Joint targets must match the configured joint count");
                }
                for (index, (joint, [lower, upper])) in
                    joints.iter().zip(&target.joint_limits).enumerate()
                {
                    if joint.is_finite() && (joint < lower || joint > upper) {
                        report(&format!(
                            "Joint {index} target is outside [{lower}, {upper}]"
                        ));
                    }
                }
            }
        }
        MoveGoal::Pose {
            position,
            orientation,
        } => {
            if position.iter().any(|coordinate| !coordinate.is_finite()) {
                report("Pose positions must be finite");
            }
            if target.is_some_and(|target| !target.control_mode.supports_pose_moves()) {
                report("This arm does not support pose movements");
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
                report("Pose orientation components must be finite");
            } else if pose_orientation_rotation(*orientation, axis).is_err() {
                report("Invalid pose orientation");
            }
        }
    }
}

fn check_limit(
    requested: Option<f64>,
    ceiling: Option<f64>,
    quantity: &str,
    report: &mut impl FnMut(&str),
) {
    if let Some(value) = requested {
        if !TrajectoryLimits::is_valid_limit(value) {
            report(&format!("A joint {quantity} must be positive and finite"));
        } else if let Some(ceiling) = ceiling
            && value > ceiling
        {
            report(&format!(
                "Requested joint {quantity} exceeds the arm profile ceiling of {ceiling}"
            ));
        }
    }
}

fn check_action(
    action: &ArmCommand,
    target: Option<&CompilationTarget>,
    grouped: bool,
    report: &mut impl FnMut(&str),
) {
    if target.is_some_and(|target| target.control_mode == ArmControlMode::ObservationOnly) {
        report("This arm is observation-only");
        return;
    }
    let planned = target.is_none_or(|target| target.control_mode.supports_joint_moves());
    if grouped {
        check_grouped_action(action, target, planned, report);
    }
    let mut requires_gripper = action.gripper_opening().is_some();
    if let Some(opening) = action.gripper_opening()
        && GripperOpening::try_from(opening).is_err()
    {
        report("A gripper opening must be finite and between 0 and 1");
    }
    match action {
        ArmCommand::Rehome => {
            if !planned {
                report("Returning home requires a planned joint move");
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
            check_goal(goal, target, report);
            for waypoint in waypoints {
                check_goal(&waypoint.at, target, report);
                requires_gripper |= waypoint.gripper_opening.is_some();
            }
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
                report(detail);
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
                        report(detail);
                    }
                }
            }
        }
    }
    if requires_gripper && target.is_some_and(|target| !target.has_gripper) {
        report("This arm has no gripper");
    }
}

fn check_grouped_action(
    action: &ArmCommand,
    target: Option<&CompilationTarget>,
    planned: bool,
    report: &mut impl FnMut(&str),
) {
    if !planned {
        report("Grouped motion requires planned IK");
    }
    if target.is_some_and(|target| !target.supports_grouped_clearance) {
        report("Grouped motion requires a base pose and collision geometry");
    }
    match action {
        ArmCommand::Rehome => report("Returning home requires its own step"),
        ArmCommand::Gripper { .. } => report("Moving a jaw requires its own step"),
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
                    report(detail);
                }
            }
        }
    }
}

fn compile_speed(requested: Option<f64>) -> Result<Option<JointSpeed>, &'static str> {
    requested
        .map(JointSpeed::new)
        .transpose()
        .map_err(|_| "A joint speed must be positive and finite")
}

fn compile_arm_action(
    action: ArmCommand,
    target: &CompilationTarget,
) -> Result<CompiledSingleArmOp, &'static str> {
    let opening = |requested| {
        GripperOpening::try_from(requested)
            .map_err(|_| "A gripper opening must be finite and between 0 and 1")
    };
    match action {
        ArmCommand::Rehome => Ok(CompiledSingleArmOp::Rehome),
        ArmCommand::Gripper {
            gripper_opening,
            max_joint_speed,
        } => Ok(CompiledSingleArmOp::Gripper {
            opening: opening(gripper_opening)?,
            max_joint_speed: compile_speed(max_joint_speed)?,
        }),
        ArmCommand::Move {
            waypoints,
            goal,
            at_seconds,
            gripper_opening,
            max_joint_speed,
            max_joint_acceleration,
            max_joint_jerk,
        } => {
            let gripper_opening = gripper_opening.map(opening).transpose()?;
            let max_joint_speed = compile_speed(max_joint_speed)?;
            if target.control_mode == ArmControlMode::LearnedPolicy
                && let MoveGoal::Pose {
                    position,
                    orientation,
                } = goal
            {
                return Ok(CompiledSingleArmOp::PolicyReach {
                    position,
                    orientation,
                    gripper_opening,
                    gripper_joint_speed: gripper_opening.and(max_joint_speed),
                });
            }
            let (waypoints, minimum_duration_seconds) = compile_move_timing(waypoints, at_seconds)?;
            let trajectory_limits = (max_joint_acceleration.is_some() || max_joint_jerk.is_some())
                .then(|| TrajectoryLimits {
                    acceleration_limit: max_joint_acceleration
                        .unwrap_or(target.trajectory_limits.acceleration_limit),
                    jerk_limit: max_joint_jerk.unwrap_or(target.trajectory_limits.jerk_limit),
                });
            if waypoints.is_empty() {
                Ok(CompiledSingleArmOp::DirectMove {
                    goal,
                    minimum_duration_seconds,
                    gripper_opening,
                    max_joint_speed,
                    trajectory_limits,
                })
            } else {
                Ok(CompiledSingleArmOp::ContinuousMove {
                    waypoints: ContinuousWaypoints::try_from(waypoints)?,
                    goal,
                    minimum_duration_seconds,
                    gripper_opening,
                    max_joint_speed,
                    trajectory_limits,
                })
            }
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
            goal: MoveGoal::Joints {
                joints: vec![joint],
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
    fn compilation_is_deterministic() {
        let targets = BTreeMap::from([("arm".into(), planned_target())]);
        let job = Job {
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
        let diagnostics = compile(&job, &targets).unwrap_err();
        assert_eq!(
            diagnostics
                .iter()
                .map(|diagnostic| diagnostic.step)
                .collect::<Vec<_>>(),
            [Some(0), Some(1), Some(2), Some(2), Some(2)]
        );
        assert!(diagnostics[2].detail.contains("outside"));
        assert!(diagnostics[3].detail.contains("acceleration exceeds"));
        assert!(diagnostics[4].detail.contains("jerk exceeds"));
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
        for detail in ["one controller", "collision geometry", "planned IK"] {
            assert!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.detail.contains(detail))
            );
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
                at: MoveGoal::Joints { joints: vec![0.1] },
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
            (ArmCommand::Rehome, 1),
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
                    .all(|diagnostic| diagnostic.detail.contains("step"))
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
                    goal: MoveGoal::Joints { joints: vec![0.2] },
                    waypoints: vec![JobWaypoint {
                        at: MoveGoal::Joints { joints: vec![0.1] },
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
        let CompiledStep::SingleArm {
            op:
                CompiledSingleArmOp::ContinuousMove {
                    waypoints,
                    minimum_duration_seconds,
                    ..
                },
            ..
        } = &program.steps[0]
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
                .any(|diagnostic| diagnostic.detail.contains("step"))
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
        let goal = MoveGoal::Pose {
            position: [0.2, 0.0, 0.1],
            orientation: hebbian_contracts::PoseOrientation::Quaternion {
                quaternion: [0.0, 0.0, 0.0, 1.0],
            },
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

        let mut untimed = request(None, vec![], None, None);
        let ArmCommand::Move {
            gripper_opening,
            max_joint_speed,
            ..
        } = untimed.steps[0].arms.get_mut("policy").unwrap()
        else {
            panic!("Expected a pose move");
        };
        *gripper_opening = Some(0.5);
        *max_joint_speed = Some(0.4);
        let compiled = compile(&untimed, &targets).unwrap();
        assert!(matches!(
            &compiled.steps[0],
            CompiledStep::SingleArm {
                op: CompiledSingleArmOp::PolicyReach { gripper_joint_speed: Some(speed), .. },
                ..
            } if f64::from(*speed).to_bits() == 0.4_f64.to_bits()
        ));
        let waypoint = JobWaypoint {
            at: MoveGoal::Pose {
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
            goal: MoveGoal::Joints { joints: vec![0.1] },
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
    fn a_move_with_a_gripper_preserves_the_shared_step_speed() {
        let step = |gripper_speed| ArmCommand::Move {
            at_seconds: None,
            waypoints: vec![],
            goal: MoveGoal::Joints { joints: vec![0.1] },
            gripper_opening: Some(0.5),
            max_joint_speed: gripper_speed,
            max_joint_acceleration: None,
            max_joint_jerk: None,
        };
        let targets = BTreeMap::from([("arm".into(), planned_target())]);
        for (requested, expected) in [(Some(0.7), 0.7), (Some(0.3), 0.3)] {
            let job = Job {
                steps: vec![hebbian_contracts::JobStep::single("arm", step(requested))],
            };
            let compiled = compile(&job, &targets).unwrap();
            assert!(matches!(
                &compiled.steps[0],
                CompiledStep::SingleArm {
                    op: CompiledSingleArmOp::DirectMove {
                        goal: MoveGoal::Joints { .. },
                        gripper_opening: Some(_),
                        max_joint_speed: Some(speed),
                        ..
                    },
                    ..
                } if (speed.radians_per_second() - expected).abs() < f64::EPSILON
            ));
        }
    }
}
