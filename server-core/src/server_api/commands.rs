use std::collections::BTreeMap;

use crate::action_step::{PreparedArmAction, PreparedGripper, PreparedMovement};
use crate::config::ControllerConfig;
use crate::control_link::LinkHandle;
use crate::corner_path::StopRequiredWaypoints;
use crate::planning::Planner;
use hebbian_contracts::{
    ArmMode, CompiledSingleArmOp, CompiledWaypoint, GripperOpening, JointSpeed, MoveGoal,
    PlannedMotion, PoseOrientation, PoseProjection, PreviewPose, RejectionReason, Sample, Waypoint,
};

use crate::arm::{Rejection, rejection};

const FEEDBACK_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

fn fresh_sample(link: &LinkHandle) -> Result<Sample, Rejection> {
    link.wait_for_fresh_sample(FEEDBACK_WAIT)
        .ok_or_else(|| rejection(RejectionReason::ArmBusy, "No fresh feedback from the arm"))
}

pub(super) struct StepSnapshot {
    arms: BTreeMap<String, Sample>,
}

pub(super) struct StepLoweringContext<'a> {
    arms: BTreeMap<&'a str, ArmLoweringTarget<'a>>,
}

#[derive(Clone, Copy)]
struct ArmLoweringTarget<'a> {
    config: &'a ControllerConfig,
    planner: Option<&'a Planner>,
    gripper: Option<&'a crate::config::GripperLimits>,
}

impl<'a> From<&'a LinkHandle> for ArmLoweringTarget<'a> {
    fn from(link: &'a LinkHandle) -> Self {
        Self {
            config: link.config(),
            planner: link.planner(),
            gripper: link.gripper(),
        }
    }
}

#[derive(Debug)]
pub(super) struct StepLoweringError {
    pub arm: String,
    pub cause: ActionPreparationError,
}

pub(super) fn capture_step_snapshot<'a>(
    links: &'a BTreeMap<String, LinkHandle>,
    arms: impl Iterator<Item = &'a String>,
) -> Result<(StepSnapshot, StepLoweringContext<'a>), StepLoweringError> {
    let mut snapshot = StepSnapshot {
        arms: BTreeMap::new(),
    };
    let mut context = StepLoweringContext {
        arms: BTreeMap::new(),
    };
    for arm in arms {
        let link = links.get(arm).ok_or_else(|| StepLoweringError {
            arm: arm.clone(),
            cause: rejection(
                RejectionReason::InvalidTarget,
                format!("No arm named {arm}"),
            )
            .into(),
        })?;
        let sample = fresh_sample(link).map_err(|cause| StepLoweringError {
            arm: arm.clone(),
            cause: cause.into(),
        })?;
        snapshot.arms.insert(arm.clone(), sample);
        context.arms.insert(arm, ArmLoweringTarget::from(link));
    }
    Ok((snapshot, context))
}

#[deny(clippy::disallowed_methods)]
pub(super) fn lower_compiled_step(
    step: &hebbian_contracts::CompiledStep,
    snapshot: &StepSnapshot,
    targets: &StepLoweringContext<'_>,
) -> Result<Vec<PreparedArmAction>, StepLoweringError> {
    let run = |arm: &String, op: &CompiledSingleArmOp| {
        let lower_arm = || {
            let target = targets.arms.get(arm.as_str()).ok_or_else(|| {
                rejection(
                    RejectionReason::InvalidTarget,
                    format!("No lowering target for {arm}"),
                )
            })?;
            let sample = snapshot.arms.get(arm).ok_or_else(|| {
                rejection(
                    RejectionReason::ArmBusy,
                    format!("Missing step feedback for {arm}"),
                )
            })?;
            prepare_compiled_action(*target, sample, arm, op)
        };
        lower_arm().map_err(|cause| StepLoweringError {
            arm: arm.clone(),
            cause,
        })
    };
    match step {
        hebbian_contracts::CompiledStep::SingleArm { arm, op, .. } => Ok(vec![run(arm, op)?]),
        hebbian_contracts::CompiledStep::SynchronizedGroup { moves, .. } => moves
            .iter()
            .map(|(arm, motion)| {
                run(
                    arm,
                    &CompiledSingleArmOp::DirectMove {
                        goal: motion.goal.clone(),
                        minimum_duration_seconds: None,
                        gripper_opening: None,
                        max_joint_speed: motion.max_joint_speed,
                        trajectory_limits: None,
                    },
                )
            })
            .collect(),
    }
}

#[derive(Clone, Copy)]
struct HoldingFeedback<'a> {
    pose: &'a [f64],
    gripper_angle: Option<f64>,
}

impl<'a> TryFrom<&'a Sample> for HoldingFeedback<'a> {
    type Error = Rejection;

    fn try_from(sample: &'a Sample) -> Result<Self, Rejection> {
        match (sample.mode, sample.hold_pose.as_deref()) {
            (ArmMode::Holding, Some(pose)) => Ok(Self {
                pose,
                gripper_angle: sample.gripper_angle,
            }),
            (ArmMode::Disabled, _) => Err(rejection(
                RejectionReason::NotEnabled,
                "The arm is disabled; send enable, then repeat the command",
            )),
            (ArmMode::Faulted, _) => Err(rejection(
                RejectionReason::Faulted,
                "The arm is faulted; send clear_fault after inspecting it",
            )),
            _ => Err(rejection(
                RejectionReason::ArmBusy,
                "Another command is active; send stop first",
            )),
        }
    }
}

fn jaw_angle(
    target: ArmLoweringTarget<'_>,
    arm: &str,
    opening: hebbian_contracts::GripperOpening,
) -> Result<hebbian_contracts::JawAngle, Rejection> {
    let gripper = target.gripper.ok_or_else(|| {
        rejection(
            RejectionReason::InvalidTarget,
            format!("{arm} has no gripper"),
        )
    })?;
    hebbian_contracts::JawAngle::try_from(gripper.angle(f64::from(opening)))
        .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))
}

fn planner_or_refuse(planner: Option<&Planner>) -> Result<&Planner, Rejection> {
    planner.ok_or_else(|| {
        rejection(
            RejectionReason::InvalidTarget,
            "This arm has no tool link to plan for",
        )
    })
}

fn plan_trajectory(
    planner: &Planner,
    holding: HoldingFeedback<'_>,
    waypoints: &[Waypoint],
    max_joint_speed: Option<JointSpeed>,
) -> Result<PlannedMotion, Rejection> {
    planner.plan(
        holding.pose,
        waypoints,
        max_joint_speed,
        holding.gripper_angle,
    )
}

fn planned_speed(motion: &PlannedMotion) -> Result<JointSpeed, Rejection> {
    JointSpeed::new(motion.plan.peak_speed)
        .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))
}

fn prepare_trajectory(label: &str, motion: PlannedMotion) -> Result<PreparedMovement, Rejection> {
    Ok(PreparedMovement::Trajectory {
        label: label.to_owned(),
        joint_speed: planned_speed(&motion)?,
        plan: motion.plan,
        path_limited: motion.path_limited,
        pose_limited: motion.pose_limited,
    })
}

enum ServerMovement {
    Rehome,
    Trajectory {
        label: &'static str,
        waypoints: Vec<Waypoint>,
        max_joint_speed: Option<JointSpeed>,
    },
    Pose {
        position: [f64; 3],
        orientation: PoseOrientation,
        max_joint_speed: Option<JointSpeed>,
    },
}

impl ServerMovement {
    fn direct(goal: &MoveGoal, max_joint_speed: Option<JointSpeed>) -> Self {
        match goal {
            MoveGoal::Joints { joints } => Self::Trajectory {
                label: "move_to_joints",
                waypoints: vec![Waypoint::Joints {
                    joints: joints.clone(),
                }],
                max_joint_speed,
            },
            MoveGoal::Pose {
                position,
                orientation,
            } => Self::Pose {
                position: *position,
                orientation: *orientation,
                max_joint_speed,
            },
        }
    }
}

#[deny(clippy::disallowed_methods)]
fn plan_server_movement(
    movement: ServerMovement,
    config: &ControllerConfig,
    planner: Option<&Planner>,
    sample: &Sample,
) -> Result<PreparedMovement, Rejection> {
    let is_rehome = matches!(movement, ServerMovement::Rehome);
    let release_angle = if is_rehome {
        config
            .gripper
            .as_ref()
            .map(|gripper| hebbian_contracts::JawAngle::try_from(gripper.open_radians))
            .transpose()
            .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))?
    } else {
        None
    };
    let (label, waypoints, max_joint_speed, final_gripper_angle) = match movement {
        ServerMovement::Pose {
            position,
            orientation,
            max_joint_speed,
        } => (
            "move_to_pose",
            vec![Waypoint::Pose {
                position,
                orientation,
            }],
            max_joint_speed,
            None,
        ),
        ServerMovement::Trajectory {
            label,
            waypoints,
            max_joint_speed,
        } => (label, waypoints, max_joint_speed, None),
        ServerMovement::Rehome => {
            let rest_pose = sample.rest_pose.as_deref().ok_or_else(|| {
                rejection(
                    RejectionReason::NotEnabled,
                    "The arm has no saved home pose; enable it first",
                )
            })?;
            let joints = config.recovery_limits().clamp(rest_pose).map_err(|error| {
                rejection(
                    RejectionReason::InvalidTarget,
                    format!("Saved home pose: {error}"),
                )
            })?;
            let speed = JointSpeed::new(config.max_joint_speed.min(2.0))
                .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))?;
            let gripper_angle = sample
                .rest_gripper_angle
                .filter(|_| config.gripper.is_some())
                .map(hebbian_contracts::JawAngle::try_from)
                .transpose()
                .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))?;
            (
                "rehome",
                vec![Waypoint::Joints { joints }],
                Some(speed),
                gripper_angle,
            )
        }
    };
    let planner = planner_or_refuse(planner)?;
    let mut holding = HoldingFeedback::try_from(sample)?;
    // WHY: Check the path with the jaw geometry that will be present during travel.
    if let Some(angle) = release_angle {
        holding.gripper_angle = Some(angle.radians());
    }
    let mut motion = plan_trajectory(planner, holding, &waypoints, max_joint_speed)?;
    if is_rehome {
        if let Some(limited) = &motion.path_limited {
            return Err(rejection(
                RejectionReason::InvalidTarget,
                format!("Cannot reach the saved home pose: {}", limited.reason),
            ));
        }
        if let Some(first_segment) = motion.plan.segments.first_mut() {
            first_segment.initial_gripper_angle = release_angle;
        }
        if let Some(final_segment) = motion.plan.segments.last_mut() {
            final_segment.final_gripper_angle = final_gripper_angle;
        }
    }
    prepare_trajectory(label, motion)
}

fn resolve_trajectory_limits(
    config: &ControllerConfig,
    acceleration: Option<f64>,
    jerk: Option<f64>,
) -> Result<hebbian_contracts::TrajectoryLimits, Rejection> {
    crate::motion_values::resolve_trajectory_limits(
        config.motion.trajectory_limits(),
        acceleration,
        jerk,
    )
    .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))
}

fn prepare_gripper(
    target: ArmLoweringTarget<'_>,
    arm: &str,
    opening: GripperOpening,
    max_joint_speed: Option<JointSpeed>,
) -> Result<PreparedGripper, Rejection> {
    Ok(PreparedGripper {
        angle: jaw_angle(target, arm, opening)?,
        joint_speed: max_joint_speed,
    })
}

#[derive(Debug)]
pub(super) enum ActionPreparationError {
    Rejected(Rejection),
    StopRequired(StopRequiredWaypoints),
}

impl From<Rejection> for ActionPreparationError {
    fn from(rejection: Rejection) -> Self {
        Self::Rejected(rejection)
    }
}

fn prepare_waypoint_crossings(
    target: ArmLoweringTarget<'_>,
    sample: &Sample,
    arm: &str,
    movement: &mut PreparedMovement,
    waypoints: &[CompiledWaypoint],
    gripper_opening: Option<GripperOpening>,
) -> Result<(), ActionPreparationError> {
    let PreparedMovement::Trajectory {
        plan,
        path_limited,
        pose_limited,
        ..
    } = movement
    else {
        return Err(rejection(
            RejectionReason::InvalidTarget,
            "Expected a continuous trajectory",
        )
        .into());
    };
    if path_limited.is_some() || pose_limited.is_some() {
        return Err(rejection(
            RejectionReason::InvalidTarget,
            "Continuous move cannot reach its requested path",
        )
        .into());
    }
    let (_, waypoint_sections) = plan
        .segments
        .split_last_mut()
        .filter(|(_, sections)| sections.len() == waypoints.len())
        .ok_or_else(|| {
            rejection(
                RejectionReason::InvalidTarget,
                "Continuous move needs one section per waypoint and goal",
            )
        })?;
    for (segment, point) in waypoint_sections.iter_mut().zip(waypoints) {
        segment.minimum_duration_seconds = point.minimum_duration_seconds.map(f64::from);
        segment.pass_through = Some(hebbian_contracts::PassThrough {
            gripper_angle: point
                .gripper_opening
                .map(|opening| jaw_angle(target, arm, opening))
                .transpose()?,
        });
    }
    let initial_jaw_goal = gripper_opening
        .map(|opening| jaw_angle(target, arm, opening))
        .transpose()?
        .map(hebbian_contracts::JawAngle::radians);
    planner_or_refuse(target.planner)?
        .check_continuous_path(plan, target.config, sample.gripper_angle, initial_jaw_goal)
        .map_err(|error| match error.downcast::<StopRequiredWaypoints>() {
            Ok(stops) => ActionPreparationError::StopRequired(stops),
            Err(error) => rejection(RejectionReason::InvalidTarget, format!("{error:#}")).into(),
        })
}

fn waypoint(goal: &MoveGoal) -> Waypoint {
    match goal {
        MoveGoal::Pose {
            position,
            orientation,
        } => Waypoint::Pose {
            position: *position,
            orientation: *orientation,
        },
        MoveGoal::Joints { joints } => Waypoint::Joints {
            joints: joints.clone(),
        },
    }
}

fn prepare_compiled_action(
    target: ArmLoweringTarget<'_>,
    sample: &Sample,
    arm: &str,
    action: &CompiledSingleArmOp,
) -> Result<PreparedArmAction, ActionPreparationError> {
    let plan = |movement| plan_server_movement(movement, target.config, target.planner, sample);
    let (mut movement, opening, speed, limits, duration, waypoints) = match action {
        CompiledSingleArmOp::Rehome => {
            (plan(ServerMovement::Rehome)?, None, None, None, None, None)
        }
        CompiledSingleArmOp::DirectMove {
            goal,
            minimum_duration_seconds,
            gripper_opening,
            max_joint_speed,
            trajectory_limits,
        } => (
            plan(ServerMovement::direct(goal, *max_joint_speed))?,
            *gripper_opening,
            *max_joint_speed,
            *trajectory_limits,
            *minimum_duration_seconds,
            None,
        ),
        CompiledSingleArmOp::ContinuousMove {
            waypoints,
            goal,
            minimum_duration_seconds,
            gripper_opening,
            max_joint_speed,
            trajectory_limits,
        } => {
            let movement = plan(ServerMovement::Trajectory {
                label: "continuous_move",
                waypoints: waypoints
                    .iter()
                    .map(|point| waypoint(&point.at))
                    .chain(std::iter::once(waypoint(goal)))
                    .collect(),
                max_joint_speed: *max_joint_speed,
            })?;
            (
                movement,
                *gripper_opening,
                *max_joint_speed,
                *trajectory_limits,
                *minimum_duration_seconds,
                Some(waypoints.as_slice()),
            )
        }
        CompiledSingleArmOp::PolicyReach {
            position,
            orientation,
            gripper_opening,
            gripper_joint_speed,
        } => {
            HoldingFeedback::try_from(sample)?;
            (
                PreparedMovement::PolicyPose {
                    label: "move_to_pose".into(),
                    position: *position,
                    orientation: *orientation,
                },
                *gripper_opening,
                *gripper_joint_speed,
                None,
                None,
                None,
            )
        }
        CompiledSingleArmOp::Gripper {
            opening,
            max_joint_speed,
        } => {
            let gripper = prepare_gripper(target, arm, *opening, *max_joint_speed)?;
            return Ok(PreparedArmAction::gripper(arm.to_owned(), gripper));
        }
    };
    if let PreparedMovement::Trajectory { plan, .. } = &mut movement {
        plan.trajectory_limits = limits;
        if let Some(section) = plan.segments.last_mut() {
            section.minimum_duration_seconds = duration.map(f64::from);
        }
    }
    if let Some(waypoints) = waypoints {
        prepare_waypoint_crossings(target, sample, arm, &mut movement, waypoints, opening)?;
    }
    Ok(match opening {
        Some(opening) => PreparedArmAction::move_and_gripper(
            arm.to_owned(),
            movement,
            prepare_gripper(target, arm, opening, speed)?,
        ),
        None => PreparedArmAction::movement(arm.to_owned(), movement),
    })
}

pub fn answer_preview(
    links: &BTreeMap<String, LinkHandle>,
    arm: &str,
    pose: &PreviewPose,
) -> Result<PoseProjection, Rejection> {
    let link = links.get(arm).ok_or_else(|| {
        rejection(
            RejectionReason::InvalidTarget,
            format!("No arm named {arm}"),
        )
    })?;
    let config = link.config();
    let effective = if link.has_policy() {
        if pose.max_joint_acceleration.is_some() || pose.max_joint_jerk.is_some() {
            return Err(rejection(
                RejectionReason::InvalidTarget,
                "Per-move acceleration and jerk require an IK move",
            ));
        }
        None
    } else {
        let speed = JointSpeed::for_request(
            pose.max_joint_speed,
            config.default_joint_speed,
            config.max_joint_speed,
        )
        .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))?;
        let trajectory =
            resolve_trajectory_limits(config, pose.max_joint_acceleration, pose.max_joint_jerk)?;
        Some(hebbian_contracts::EffectiveMotionLimits::new(
            speed.radians_per_second(),
            trajectory,
        ))
    };
    let sample = fresh_sample(link)?;
    let mut projection = link.project(
        pose.position,
        pose.orientation,
        &sample.positions,
        sample.gripper_angle,
    )?;
    projection.effective_motion_limits = effective;
    Ok(projection)
}

pub(crate) fn preview_answer(
    links: &BTreeMap<String, LinkHandle>,
    arm: &str,
    pose: &PreviewPose,
) -> hebbian_contracts::PreviewAnswer {
    match answer_preview(links, arm, pose) {
        Ok(projection) => hebbian_contracts::PreviewAnswer::Projected {
            projection: Box::new(projection),
        },
        Err(Rejection { reason, detail }) => {
            hebbian_contracts::PreviewAnswer::Refused { reason, detail }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_contracts::{CompiledGroupArmMove, CompiledStep, MinimumSectionDuration};

    fn test_config() -> ControllerConfig {
        let mut input: crate::config::ControllerConfigInput =
            serde_json::from_str(crate::config::TEST_CONFIG).unwrap();
        input.urdf = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../robots/so101/model/robot.urdf"
        )
        .into();
        input.driven_joints = [
            "shoulder_pan",
            "shoulder_lift",
            "elbow_flex",
            "wrist_flex",
            "wrist_roll",
            "gripper",
        ]
        .map(str::to_owned)
        .to_vec();
        input.tool_link = Some("gripper_frame_link".into());
        input.joint_count = 5;
        input.lower_limits = vec![-1.0; 5];
        input.upper_limits = vec![1.0; 5];
        input.joint_effort_limits = vec![10.0; 5];
        input.gripper = Some(crate::config::GripperLimits {
            closed_radians: 0.0,
            open_radians: 1.0,
            position_tolerance_radians: 0.02,
            contact_dwell_seconds: 0.1,
        });
        input.try_into().unwrap()
    }

    fn joint_goal(shoulder: f64) -> MoveGoal {
        MoveGoal::Joints {
            joints: vec![shoulder, 0.0, 0.0, 0.0, 0.0],
        }
    }

    fn single(arm: &str, op: CompiledSingleArmOp) -> CompiledStep {
        CompiledStep::SingleArm {
            arm: arm.into(),
            controller_group: None,
            op,
        }
    }

    fn direct(goal: MoveGoal) -> CompiledSingleArmOp {
        CompiledSingleArmOp::DirectMove {
            goal,
            minimum_duration_seconds: None,
            gripper_opening: None,
            max_joint_speed: None,
            trajectory_limits: None,
        }
    }

    fn holding_sample(shoulder: f64) -> Sample {
        let mut sample = Sample::blank();
        sample.mode = ArmMode::Holding;
        sample.positions = vec![shoulder, 0.0, 0.0, 0.0, 0.0];
        sample.hold_pose = Some(sample.positions.clone());
        sample.rest_pose = Some(vec![-0.1, 0.0, 0.0, 0.0, 0.0]);
        sample.gripper_angle = Some(0.25);
        sample.rest_gripper_angle = Some(0.4);
        sample
    }

    #[test]
    fn snapshot_lowers_direct_continuous_rehome_and_grouped_paths() {
        let config = test_config();
        let planner = Planner::for_arm(&config).unwrap().unwrap();
        let target = ArmLoweringTarget {
            config: &config,
            planner: Some(&planner),
            gripper: config.gripper.as_ref(),
        };
        let context = StepLoweringContext {
            arms: BTreeMap::from([("left", target), ("right", target)]),
        };
        let snapshot = StepSnapshot {
            arms: BTreeMap::from([
                ("left".into(), holding_sample(0.0)),
                ("right".into(), holding_sample(0.1)),
            ]),
        };
        let continuous = CompiledSingleArmOp::ContinuousMove {
            goal: joint_goal(0.3),
            waypoints: hebbian_contracts::ContinuousWaypoints::try_from(vec![CompiledWaypoint {
                at: joint_goal(0.15),
                minimum_duration_seconds: Some(MinimumSectionDuration::try_from(0.25).unwrap()),
                gripper_opening: Some(GripperOpening::try_from(0.5).unwrap()),
            }])
            .unwrap(),
            minimum_duration_seconds: Some(MinimumSectionDuration::try_from(0.5).unwrap()),
            gripper_opening: None,
            max_joint_speed: None,
            trajectory_limits: None,
        };
        let group_move = CompiledGroupArmMove {
            goal: joint_goal(0.3),
            max_joint_speed: None,
        };
        let grouped = CompiledStep::SynchronizedGroup {
            controller_group: None,
            moves: hebbian_contracts::GroupedArmMoves::try_from(BTreeMap::from([
                ("left".into(), group_move.clone()),
                ("right".into(), group_move),
            ]))
            .unwrap(),
        };
        for (step, expected) in [
            (
                single("left", direct(joint_goal(0.3))),
                vec![("left", 0.0, 0.3, 1)],
            ),
            (single("left", continuous), vec![("left", 0.0, 0.3, 2)]),
            (
                single("left", CompiledSingleArmOp::Rehome),
                vec![("left", 0.0, -0.1, 1)],
            ),
            (grouped, vec![("left", 0.0, 0.3, 1), ("right", 0.1, 0.3, 1)]),
        ] {
            let actions = lower_compiled_step(&step, &snapshot, &context).unwrap();
            assert_eq!(actions.len(), expected.len());
            for (action, (expected_arm, start, end, sections)) in actions.into_iter().zip(expected)
            {
                let (arm, movement, _) = action.into_parts();
                let Some(PreparedMovement::Trajectory { plan, .. }) = movement else {
                    panic!("expected a planned trajectory");
                };
                assert_eq!(arm, expected_arm);
                assert_eq!(plan.segments.len(), sections);
                assert_eq!(plan.segments[0].corners[0][0], start);
                assert_eq!(
                    plan.segments.last().unwrap().corners.last().unwrap()[0],
                    end
                );
                if sections > 1 {
                    assert_eq!(plan.segments[0].minimum_duration_seconds, Some(0.25));
                    assert_eq!(
                        plan.segments[0]
                            .pass_through
                            .unwrap()
                            .gripper_angle
                            .unwrap()
                            .radians(),
                        0.5
                    );
                }
            }
        }
    }

    #[test]
    fn snapshot_lowers_policy_reach_and_gripper() {
        let config = test_config();
        let context = StepLoweringContext {
            arms: BTreeMap::from([(
                "arm",
                ArmLoweringTarget {
                    config: &config,
                    planner: None,
                    gripper: config.gripper.as_ref(),
                },
            )]),
        };
        let snapshot = StepSnapshot {
            arms: BTreeMap::from([("arm".into(), holding_sample(0.0))]),
        };
        let position = [0.4, 0.0, 0.2];
        let orientation = PoseOrientation::Quaternion {
            quaternion: [0.0, 0.0, 0.0, 1.0],
        };
        let step = single(
            "arm",
            CompiledSingleArmOp::PolicyReach {
                position,
                orientation,
                gripper_opening: Some(GripperOpening::try_from(0.5).unwrap()),
                gripper_joint_speed: Some(JointSpeed::new(0.4).unwrap()),
            },
        );
        let action = lower_compiled_step(&step, &snapshot, &context)
            .unwrap()
            .remove(0);
        let (_, movement, gripper) = action.into_parts();
        assert!(
            matches!(movement, Some(PreparedMovement::PolicyPose { position: observed, .. }) if observed.iter().zip(position).all(|(actual, target)| (actual - target).abs() < f64::EPSILON))
        );
        assert_eq!(gripper.unwrap().joint_speed.map(f64::from), Some(0.4));

        let step = single(
            "arm",
            CompiledSingleArmOp::Gripper {
                opening: GripperOpening::try_from(0.5).unwrap(),
                max_joint_speed: None,
            },
        );
        let action = lower_compiled_step(&step, &snapshot, &context)
            .unwrap()
            .remove(0);
        let (_, movement, gripper) = action.into_parts();
        assert!(movement.is_none());
        assert_eq!(gripper.unwrap().angle.radians(), 0.5);
    }
}
