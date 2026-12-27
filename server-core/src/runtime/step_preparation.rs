use std::collections::BTreeMap;

use hebbian_contracts::{
    BasePose, CommandSpace, CompiledSingleControlGroupOp, CompiledWaypoint, ControlGroupMode,
    GripperOpening, JointSpeed, MoveGoal, PlannedMotion, RejectionReason, Sample, Waypoint,
};
use hebbian_rua_controller::action_step::{
    PreparedControlGroupAction, PreparedGripper, PreparedMovement,
};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_link::LinkHandle;
use hebbian_rua_controller::corner_path::StopRequiredWaypoints;
use hebbian_rua_controller::planning::Planner;

use hebbian_rua_controller::control_group::{Rejection, rejection};

const FEEDBACK_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

pub(super) fn fresh_sample(link: &LinkHandle) -> Result<Sample, Rejection> {
    // INVARIANT: A recent disconnected status can carry pre-outage positions.
    // Maintenance uses that status, but planning needs a live measurement.
    link.wait_for_recent_report(FEEDBACK_WAIT)
        .filter(Sample::reports_measurement)
        .ok_or_else(|| {
            rejection(
                RejectionReason::ControlGroupBusy,
                "No fresh feedback from the control group",
            )
        })
}

pub(super) struct StepSnapshot {
    control_groups: BTreeMap<String, Sample>,
}

pub(super) struct StepLoweringContext<'a> {
    control_groups: BTreeMap<&'a str, ControlGroupTarget<'a>>,
}

#[derive(Clone, Copy)]
struct ControlGroupTarget<'a> {
    config: &'a ControllerConfig,
    planner: Option<&'a Planner>,
    gripper: Option<&'a hebbian_rua_controller::config::GripperLimits>,
}

impl<'a> From<&'a LinkHandle> for ControlGroupTarget<'a> {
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
    pub control_group: String,
    pub cause: ActionPreparationError,
}

pub(super) fn capture_step_snapshot<'a>(
    links: &'a BTreeMap<String, LinkHandle>,
    control_groups: impl Iterator<Item = &'a String>,
) -> Result<(StepSnapshot, StepLoweringContext<'a>), StepLoweringError> {
    let mut snapshot = StepSnapshot {
        control_groups: BTreeMap::new(),
    };
    let mut context = StepLoweringContext {
        control_groups: BTreeMap::new(),
    };
    for control_group in control_groups {
        let link = links.get(control_group).ok_or_else(|| StepLoweringError {
            control_group: control_group.clone(),
            cause: rejection(
                RejectionReason::InvalidTarget,
                format!("No control group named {control_group}"),
            )
            .into(),
        })?;
        let sample = fresh_sample(link).map_err(|cause| StepLoweringError {
            control_group: control_group.clone(),
            cause: cause.into(),
        })?;
        snapshot
            .control_groups
            .insert(control_group.clone(), sample);
        context
            .control_groups
            .insert(control_group, ControlGroupTarget::from(link));
    }
    Ok((snapshot, context))
}

#[deny(clippy::disallowed_methods)]
pub(super) fn lower_compiled_step(
    step: &hebbian_contracts::CompiledStep,
    snapshot: &StepSnapshot,
    targets: &StepLoweringContext<'_>,
) -> Result<Vec<PreparedControlGroupAction>, StepLoweringError> {
    use hebbian_contracts::{CompiledStep, CompiledSynchronizedTarget};
    let lower = |control_group: &str| {
        let target = *targets.control_groups.get(control_group).ok_or_else(|| {
            rejection(
                RejectionReason::InvalidTarget,
                format!("No lowering target for {control_group}"),
            )
        })?;
        let sample = snapshot.control_groups.get(control_group).ok_or_else(|| {
            rejection(
                RejectionReason::ControlGroupBusy,
                format!("Missing step feedback for {control_group}"),
            )
        })?;
        match step {
            CompiledStep::SingleControlGroup { op, .. } => {
                prepare_compiled_action(target, sample, control_group, op)
            }
            CompiledStep::SynchronizedGroup { moves, .. } => match &moves[control_group] {
                CompiledSynchronizedTarget::Move {
                    goal,
                    gripper_opening,
                    max_joint_speed,
                } => prepare_compiled_action(
                    target,
                    sample,
                    control_group,
                    &CompiledSingleControlGroupOp::DirectMove {
                        goal: goal.clone(),
                        gripper_opening: *gripper_opening,
                        max_joint_speed: *max_joint_speed,
                        minimum_duration_seconds: None,
                        trajectory_limits: None,
                    },
                ),
                CompiledSynchronizedTarget::Gripper {
                    opening,
                    max_joint_speed,
                } => {
                    HoldingFeedback::try_from(sample)?;
                    let joint_speed =
                        JointSpeed::new(target.config.default_joint_speed).map_err(|error| {
                            rejection(RejectionReason::InvalidTarget, error.to_string())
                        })?;
                    let gripper =
                        prepare_gripper(target, control_group, *opening, *max_joint_speed)?;
                    Ok(PreparedControlGroupAction::movement(
                        control_group.to_owned(),
                        PreparedMovement::Hold { joint_speed },
                        Some(gripper),
                    ))
                }
            },
        }
    };
    step.control_groups()
        .map(|control_group| {
            lower(control_group).map_err(|cause| StepLoweringError {
                control_group: control_group.clone(),
                cause,
            })
        })
        .collect()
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
            (ControlGroupMode::Holding, Some(pose)) => Ok(Self {
                pose,
                gripper_angle: sample.gripper_angle,
            }),
            (ControlGroupMode::Disabled, _) => Err(rejection(
                RejectionReason::NotEnabled,
                "The control group is disabled; send enable, then repeat the command",
            )),
            (ControlGroupMode::Faulted, _) => Err(rejection(
                RejectionReason::Faulted,
                "The control group is faulted; send clear_fault after inspecting it",
            )),
            _ => Err(rejection(
                RejectionReason::ControlGroupBusy,
                "Another command is active; send stop first",
            )),
        }
    }
}

fn jaw_angle(
    target: ControlGroupTarget<'_>,
    control_group: &str,
    opening: hebbian_contracts::GripperOpening,
) -> Result<hebbian_contracts::JawAngle, Rejection> {
    let gripper = target.gripper.ok_or_else(|| {
        rejection(
            RejectionReason::InvalidTarget,
            format!("{control_group} has no gripper"),
        )
    })?;
    hebbian_contracts::JawAngle::try_from(gripper.angle(f64::from(opening)))
        .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))
}

fn planner_or_refuse(planner: Option<&Planner>) -> Result<&Planner, Rejection> {
    planner.ok_or_else(|| {
        rejection(
            RejectionReason::InvalidTarget,
            "This control group has no trajectory planner",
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
}

fn direct_movement(
    goal: &MoveGoal,
    max_joint_speed: Option<JointSpeed>,
    config: &ControllerConfig,
    sample: &Sample,
) -> Result<ServerMovement, Rejection> {
    let invalid = |detail| rejection(RejectionReason::InvalidTarget, detail);
    let (label, target) = match (goal, config.command_space) {
        (MoveGoal::Joints { .. }, None) => ("move_to_joints", waypoint(goal)?),
        (MoveGoal::Pose { .. }, None) => ("move_to_pose", waypoint(goal)?),
        (
            MoveGoal::Planar {
                forward_meters,
                left_meters,
                yaw_radians,
            },
            Some(
                space @ CommandSpace::Planar {
                    meters_per_radian, ..
                },
            ),
        ) => {
            // INVARIANT: Resolve relative travel once from fresh odometry. The chassis can turn during this step.
            let start = space
                .planar_pose(&sample.positions)
                .ok_or_else(|| invalid("Invalid base odometry"))?;
            let end = start.compose(BasePose {
                position_meters: [*forward_meters, *left_meters, 0.0],
                yaw_radians: *yaw_radians,
            });
            let [x, y, _] = end.position_meters;
            (
                "move_planar",
                Waypoint::Joints {
                    joints: vec![
                        x / meters_per_radian,
                        y / meters_per_radian,
                        end.yaw_radians,
                    ],
                },
            )
        }
        (
            MoveGoal::Scalar { scalar },
            Some(CommandSpace::Scalar {
                zero_radians,
                one_radians,
            }),
        ) => {
            let position = (1.0 - scalar) * zero_radians + scalar * one_radians;
            (
                "set_scalar",
                Waypoint::Joints {
                    joints: vec![position],
                },
            )
        }
        (
            MoveGoal::Binary { binary },
            Some(CommandSpace::Binary {
                off_radians,
                on_radians,
            }),
        ) => (
            "set_binary",
            Waypoint::Joints {
                joints: vec![if *binary { on_radians } else { off_radians }],
            },
        ),
        _ => return Err(invalid("Goal does not match the configured command space")),
    };
    if let Some(space) = config.command_space {
        goal.validate_for_space(Some(space)).map_err(invalid)?;
        if let Waypoint::Joints { joints } = &target
            && joints
                .iter()
                .zip(config.joint_limits())
                .any(|(coordinate, [lower, upper])| !(lower..=upper).contains(coordinate))
        {
            return Err(invalid("Command exceeds configured travel"));
        }
    }
    Ok(ServerMovement::Trajectory {
        label,
        waypoints: vec![target],
        max_joint_speed,
    })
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
        ServerMovement::Trajectory {
            label,
            waypoints,
            max_joint_speed,
        } => (label, waypoints, max_joint_speed, None),
        ServerMovement::Rehome => {
            let rest_pose = sample.rest_pose.as_deref().ok_or_else(|| {
                rejection(
                    RejectionReason::NotEnabled,
                    "The control group has no saved home pose; enable it first",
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
    if config.command_space.is_some()
        && let Some(limited) = &motion.path_limited
    {
        return Err(rejection(
            RejectionReason::InvalidTarget,
            format!("Cannot reach commanded endpoint: {}", limited.reason),
        ));
    }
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

fn prepare_gripper(
    target: ControlGroupTarget<'_>,
    control_group: &str,
    opening: GripperOpening,
    max_joint_speed: Option<JointSpeed>,
) -> Result<PreparedGripper, Rejection> {
    Ok(PreparedGripper {
        angle: jaw_angle(target, control_group, opening)?,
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
    target: ControlGroupTarget<'_>,
    sample: &Sample,
    control_group: &str,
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
                .map(|opening| jaw_angle(target, control_group, opening))
                .transpose()?,
        });
    }
    let initial_jaw_goal = gripper_opening
        .map(|opening| jaw_angle(target, control_group, opening))
        .transpose()?
        .map(hebbian_contracts::JawAngle::radians);
    planner_or_refuse(target.planner)?
        .check_continuous_path(plan, target.config, sample.gripper_angle, initial_jaw_goal)
        .map_err(|error| match error.downcast::<StopRequiredWaypoints>() {
            Ok(stops) => ActionPreparationError::StopRequired(stops),
            Err(error) => rejection(RejectionReason::InvalidTarget, format!("{error:#}")).into(),
        })
}

fn waypoint(goal: &MoveGoal) -> Result<Waypoint, Rejection> {
    Ok(match goal {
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
        MoveGoal::Planar { .. } | MoveGoal::Scalar { .. } | MoveGoal::Binary { .. } => {
            return Err(rejection(
                RejectionReason::InvalidTarget,
                "Waypoints require joint or pose goals",
            ));
        }
    })
}

fn continuous_movement(
    waypoints: &[CompiledWaypoint],
    goal: &MoveGoal,
    max_joint_speed: Option<JointSpeed>,
) -> Result<ServerMovement, Rejection> {
    let waypoints = waypoints
        .iter()
        .map(|point| &point.at)
        .chain(std::iter::once(goal))
        .map(waypoint)
        .collect::<Result<_, _>>()?;
    Ok(ServerMovement::Trajectory {
        label: "continuous_move",
        waypoints,
        max_joint_speed,
    })
}

fn prepare_compiled_action(
    target: ControlGroupTarget<'_>,
    sample: &Sample,
    control_group: &str,
    action: &CompiledSingleControlGroupOp,
) -> Result<PreparedControlGroupAction, ActionPreparationError> {
    let plan = |movement| plan_server_movement(movement, target.config, target.planner, sample);
    let direct = |goal, speed| plan(direct_movement(goal, speed, target.config, sample)?);
    let (mut movement, opening, speed, limits, duration, waypoints) = match action {
        CompiledSingleControlGroupOp::Rehome => {
            (plan(ServerMovement::Rehome)?, None, None, None, None, None)
        }
        CompiledSingleControlGroupOp::DirectMove {
            goal,
            minimum_duration_seconds,
            gripper_opening,
            max_joint_speed,
            trajectory_limits,
        } => (
            direct(goal, *max_joint_speed)?,
            *gripper_opening,
            *max_joint_speed,
            *trajectory_limits,
            *minimum_duration_seconds,
            None,
        ),
        CompiledSingleControlGroupOp::ContinuousMove {
            waypoints,
            goal,
            minimum_duration_seconds,
            gripper_opening,
            max_joint_speed,
            trajectory_limits,
        } => {
            let movement = continuous_movement(waypoints.as_slice(), goal, *max_joint_speed)?;
            (
                plan(movement)?,
                *gripper_opening,
                *max_joint_speed,
                *trajectory_limits,
                *minimum_duration_seconds,
                Some(waypoints.as_slice()),
            )
        }
        CompiledSingleControlGroupOp::PolicyReach {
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
        CompiledSingleControlGroupOp::Gripper {
            opening,
            max_joint_speed,
        } => {
            let gripper = prepare_gripper(target, control_group, *opening, *max_joint_speed)?;
            return Ok(PreparedControlGroupAction::gripper(
                control_group.to_owned(),
                gripper,
            ));
        }
    };
    if let PreparedMovement::Trajectory { plan, .. } = &mut movement {
        plan.trajectory_limits = limits;
        if let Some(section) = plan.segments.last_mut() {
            section.minimum_duration_seconds = duration.map(f64::from);
        }
    }
    if let Some(waypoints) = waypoints {
        prepare_waypoint_crossings(
            target,
            sample,
            control_group,
            &mut movement,
            waypoints,
            opening,
        )?;
    }
    let gripper = opening
        .map(|opening| prepare_gripper(target, control_group, opening, speed))
        .transpose()?;
    Ok(PreparedControlGroupAction::movement(
        control_group.to_owned(),
        movement,
        gripper,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_contracts::{
        CompiledStep, CompiledSynchronizedTarget, MinimumSectionDuration, PoseOrientation,
    };

    fn test_config() -> ControllerConfig {
        let mut input: hebbian_rua_controller::config::ControllerConfigInput =
            serde_json::from_str(crate::TEST_CONTROLLER_CONFIG).unwrap();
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
        input.gripper = Some(hebbian_rua_controller::config::GripperLimits {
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

    fn single(control_group: &str, op: CompiledSingleControlGroupOp) -> CompiledStep {
        CompiledStep::SingleControlGroup {
            control_group: control_group.into(),
            controller_group: None,
            op,
        }
    }

    fn direct(goal: MoveGoal) -> CompiledSingleControlGroupOp {
        CompiledSingleControlGroupOp::DirectMove {
            goal,
            minimum_duration_seconds: None,
            gripper_opening: None,
            max_joint_speed: None,
            trajectory_limits: None,
        }
    }

    fn holding_sample(shoulder: f64) -> Sample {
        let mut sample = Sample::blank();
        sample.mode = ControlGroupMode::Holding;
        sample.positions = vec![shoulder, 0.0, 0.0, 0.0, 0.0];
        sample.hold_pose = Some(sample.positions.clone());
        sample.rest_pose = Some(vec![-0.1, 0.0, 0.0, 0.0, 0.0]);
        sample.gripper_angle = Some(0.25);
        sample.rest_gripper_angle = Some(0.4);
        sample
    }

    #[test]
    fn disconnected_reports_remain_visible_to_maintenance_and_cannot_seed_job_steps() {
        use hebbian_rua_controller::control_link::Link;
        use hebbian_rua_controller::motion_authority::MotionAuthority;
        use std::sync::Arc;

        let (link, _endpoint) =
            Link::new(&test_config(), Arc::new(MotionAuthority::new())).unwrap();
        let links = BTreeMap::from([("arm".into(), link.handle())]);
        let mut report = holding_sample(0.25);
        link.publish_sample(report.clone());
        assert!(capture_step_snapshot(&links, links.keys()).is_ok());

        report.mode = ControlGroupMode::Disconnected;
        report.hold_pose = None;
        link.publish_sample(report);
        let status = links["arm"].wait_for_recent_report(FEEDBACK_WAIT).unwrap();
        assert_eq!(status.mode, ControlGroupMode::Disconnected);
        let Err(failure) = capture_step_snapshot(&links, links.keys()) else {
            panic!("Accepted retained joint angles for job preparation");
        };
        assert!(matches!(
            failure.cause,
            ActionPreparationError::Rejected(Rejection {
                reason: RejectionReason::ControlGroupBusy,
                ..
            })
        ));
        link.close();
    }

    fn continuous_move() -> CompiledSingleControlGroupOp {
        CompiledSingleControlGroupOp::ContinuousMove {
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
        }
    }

    #[test]
    fn snapshot_lowers_direct_continuous_rehome_and_grouped_paths() {
        let config = test_config();
        let planner = Planner::for_control_group(&config).unwrap().unwrap();
        let target = ControlGroupTarget {
            config: &config,
            planner: Some(&planner),
            gripper: config.gripper.as_ref(),
        };
        let context = StepLoweringContext {
            control_groups: BTreeMap::from([("left", target), ("right", target)]),
        };
        let snapshot = StepSnapshot {
            control_groups: BTreeMap::from([
                ("left".into(), holding_sample(0.0)),
                ("right".into(), holding_sample(0.1)),
            ]),
        };
        let continuous = continuous_move();
        let group_move = CompiledSynchronizedTarget::Move {
            goal: joint_goal(0.3),
            gripper_opening: None,
            max_joint_speed: None,
        };
        let grouped = CompiledStep::SynchronizedGroup {
            controller_group: None,
            moves: hebbian_contracts::SynchronizedMoves::try_from(BTreeMap::from([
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
                single("left", CompiledSingleControlGroupOp::Rehome),
                vec![("left", 0.0, -0.1, 1)],
            ),
            (grouped, vec![("left", 0.0, 0.3, 1), ("right", 0.1, 0.3, 1)]),
        ] {
            let actions = lower_compiled_step(&step, &snapshot, &context).unwrap();
            assert_eq!(actions.len(), expected.len());
            for (action, (expected_control_group, start, end, sections)) in
                actions.into_iter().zip(expected)
            {
                let (control_group, movement, _) = action.into_parts();
                let Some(PreparedMovement::Trajectory { plan, .. }) = movement else {
                    panic!("expected a planned trajectory");
                };
                assert_eq!(control_group, expected_control_group);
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

        let shared_speed = JointSpeed::new(0.01).unwrap();
        let step = single(
            "left",
            CompiledSingleControlGroupOp::DirectMove {
                goal: joint_goal(0.3),
                minimum_duration_seconds: None,
                gripper_opening: Some(GripperOpening::try_from(0.5).unwrap()),
                max_joint_speed: Some(shared_speed),
                trajectory_limits: None,
            },
        );
        let action = lower_compiled_step(&step, &snapshot, &context)
            .unwrap()
            .remove(0);
        let (_, movement, gripper) = action.into_parts();
        let Some(PreparedMovement::Trajectory { joint_speed, .. }) = movement else {
            panic!("expected a planned trajectory");
        };
        assert_eq!(joint_speed, shared_speed);
        assert_eq!(gripper.unwrap().joint_speed, Some(shared_speed));
    }

    #[test]
    fn snapshot_lowers_policy_reach_and_gripper() {
        let config = test_config();
        let context = StepLoweringContext {
            control_groups: BTreeMap::from([(
                "arm",
                ControlGroupTarget {
                    config: &config,
                    planner: None,
                    gripper: config.gripper.as_ref(),
                },
            )]),
        };
        let snapshot = StepSnapshot {
            control_groups: BTreeMap::from([("arm".into(), holding_sample(0.0))]),
        };
        let position = [0.4, 0.0, 0.2];
        let orientation = PoseOrientation::Quaternion {
            quaternion: [0.0, 0.0, 0.0, 1.0],
        };
        let step = single(
            "arm",
            CompiledSingleControlGroupOp::PolicyReach {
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
            CompiledSingleControlGroupOp::Gripper {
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
