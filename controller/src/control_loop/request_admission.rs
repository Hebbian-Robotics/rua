use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use crate::action_step::{PreparedArmAction, PreparedMovement};
use crate::arm::{
    ArmCore, GripperTarget, MotionScope, MoveDecision, Now, ReachGoal, Rejection, ShortOfTarget,
    SynchronizedMoveMembership,
};
use crate::arm_requests::{CommandReply, GroupRequest, SingleArmRequest, loop_not_running};
use hebbian_contracts::{ArmRecord, Command, RejectionReason, TraceContext};

// INVARIANT: The control loop owns ArmCore mutation and applies requests from the inbox.
pub(super) fn apply_arm_request(request: SingleArmRequest, arm: &mut ArmCore) {
    match request {
        SingleArmRequest::ControlHandoffReadiness { reply } => {
            let _ = reply.send(arm.ready_for_control_handoff());
        }
        SingleArmRequest::CancelCommand { command_id, reply } => {
            arm.cancel_command(&command_id, Now::current());
            let _ = reply.send(Ok(()));
        }
        SingleArmRequest::Submit {
            command,
            fencing_token,
            trace_context,
            now,
            reply,
        } => {
            let fenced_motion = match command.as_ref() {
                Command::Stop | Command::Disable | Command::Shutdown => {
                    arm.highest_fencing_token = arm.highest_fencing_token.max(fencing_token);
                    false
                }
                Command::Enable | Command::ApproveRecovery | Command::ClearFault => false,
                Command::Move { .. }
                | Command::StartLiveMotion { .. }
                | Command::FinishLiveMotion { .. }
                | Command::UpdateLiveMotion { .. }
                | Command::ReachPose { .. }
                | Command::SetGripper { .. } => true,
            };
            if fenced_motion && let Err(refusal) = check_fencing_token(arm, fencing_token) {
                reply.send(Err(refusal));
                return;
            }
            arm.set_trace_context(trace_context);
            let answer = arm.submit(*command, now);
            arm.set_trace_context(None);
            if fenced_motion && answer.is_ok() {
                arm.highest_fencing_token = fencing_token;
            }
            reply.send(answer);
        }
    }
}

type GroupReply = CommandReply<Result<Vec<ArmRecord>, Rejection>>;

struct ClearanceWork {
    actions: Vec<PreparedArmAction>,
    fencing_tokens: BTreeMap<String, u64>,
    members: Vec<ClearanceMember>,
    trace_context: Option<TraceContext>,
    reply: GroupReply,
}

pub(super) struct GroupClearanceWorker {
    work: std::sync::mpsc::SyncSender<ClearanceWork>,
    checked: Receiver<(ClearanceWork, Result<(), Rejection>)>,
    pending_arms: Option<Vec<String>>,
}

impl GroupClearanceWorker {
    pub(super) fn new() -> Self {
        let (work, queued) = std::sync::mpsc::sync_channel::<ClearanceWork>(1);
        let (finished, checked) = channel();
        std::thread::spawn(move || {
            while let Ok(work) = queued.recv() {
                let result = check_group_clearance(&work.members, work.actions.len())
                    .map_err(|error| invalid_step(format!("{error:#}")));
                if finished.send((work, result)).is_err() {
                    break;
                }
            }
        });
        Self {
            work,
            checked,
            pending_arms: None,
        }
    }

    pub(super) fn apply(&mut self, request: GroupRequest, mut cores: BTreeMap<&str, &mut ArmCore>) {
        let GroupRequest::ActionStep {
            actions,
            fencing_tokens,
            trace_context,
            now,
            reply,
        } = request;
        if actions.len() <= 1 {
            if let Some(action) = actions.first() {
                self.invalidate(Some(action.arm()));
            }
            reply.send(admit_action_step(
                cores,
                actions,
                &fencing_tokens,
                now,
                trace_context.as_ref(),
                None,
            ));
            return;
        }
        if self.pending_arms.is_some() {
            reply.send(Err(crate::arm::rejection(
                RejectionReason::ArmBusy,
                "Another grouped clearance check is pending",
            )));
            return;
        }
        let members = match prepare_action_step(&mut cores, actions.clone(), &fencing_tokens)
            .and_then(|actions| {
                let mut members = clearance_members(&actions)
                    .map_err(|error| invalid_step(format!("{error:#}")))?;
                append_stationary_siblings(&mut members, &cores, Now::current());
                Ok(members)
            }) {
            Ok(members) => members,
            Err(error) => {
                reply.send(Err(error));
                return;
            }
        };
        let pending_arms = actions
            .iter()
            .map(|action| action.arm().to_owned())
            .collect();
        match self.work.try_send(ClearanceWork {
            actions,
            fencing_tokens,
            members,
            trace_context,
            reply,
        }) {
            Ok(()) => self.pending_arms = Some(pending_arms),
            Err(
                std::sync::mpsc::TrySendError::Full(work)
                | std::sync::mpsc::TrySendError::Disconnected(work),
            ) => work.reply.send(Err(loop_not_running())),
        }
    }

    pub(super) fn pending_for(&self, arm: &str) -> bool {
        self.pending_arms
            .as_ref()
            .is_some_and(|arms| arms.iter().any(|member| member == arm))
    }

    // INVARIANT: A later command can overtake a check on the worker.
    pub(super) fn invalidate(&mut self, arm: Option<&str>) {
        if let Some(arms) = &mut self.pending_arms
            && arm.is_none_or(|arm| arms.iter().any(|member| member == arm))
        {
            arms.clear();
        }
    }

    pub(super) fn finish<'a>(
        &mut self,
        cores: impl FnOnce() -> BTreeMap<&'a str, &'a mut ArmCore>,
    ) {
        let Ok((work, checked)) = self.checked.try_recv() else {
            return;
        };
        self.commit(work, checked, cores);
    }

    fn commit<'a>(
        &mut self,
        work: ClearanceWork,
        checked: Result<(), Rejection>,
        cores: impl FnOnce() -> BTreeMap<&'a str, &'a mut ArmCore>,
    ) {
        let valid = self
            .pending_arms
            .take()
            .is_some_and(|arms| !arms.is_empty());
        let result = if valid {
            checked.and_then(|()| {
                admit_action_step(
                    cores(),
                    work.actions,
                    &work.fencing_tokens,
                    Now::current(),
                    work.trace_context.as_ref(),
                    Some(&work.members),
                )
            })
        } else {
            Err(crate::arm::rejection(
                RejectionReason::ArmBusy,
                "Grouped admission was superseded",
            ))
        };
        work.reply.send(result);
    }
}

enum AdmittedMovement {
    Trajectory {
        label: String,
        decision: MoveDecision,
        short: ShortOfTarget,
    },
    PolicyPose {
        label: String,
        goal: ReachGoal,
    },
}

struct AdmittedArmAction<'arm> {
    arm: String,
    core: &'arm mut ArmCore,
    fencing_token: u64,
    movement: Option<AdmittedMovement>,
    gripper: Option<GripperTarget>,
}

fn check_fencing_token(core: &ArmCore, fencing_token: u64) -> Result<(), Rejection> {
    if fencing_token < core.highest_fencing_token {
        return Err(crate::arm::rejection(
            RejectionReason::ArmBusy,
            "Motion was superseded by an earlier controller fence",
        ));
    }
    Ok(())
}

// INVARIANT: Decide the whole arm action without changing records, targets or events.
fn prepare_arm_action(
    core: &mut ArmCore,
    action: PreparedArmAction,
    fencing_token: u64,
    motion_scope: MotionScope,
) -> Result<AdmittedArmAction<'_>, Rejection> {
    check_fencing_token(core, fencing_token)?;
    let (arm, movement, gripper) = action.into_parts();
    let movement = movement
        .map(|movement| -> Result<_, Rejection> {
            Ok(match movement {
                PreparedMovement::Trajectory {
                    label,
                    plan,
                    joint_speed,
                    path_limited,
                    pose_limited,
                } => AdmittedMovement::Trajectory {
                    label,
                    decision: core.prepare_move(plan, joint_speed, motion_scope)?,
                    short: ShortOfTarget {
                        path_limited,
                        pose_limited,
                    },
                },
                PreparedMovement::PolicyPose {
                    label,
                    position,
                    orientation,
                } => AdmittedMovement::PolicyPose {
                    label,
                    goal: core.check_reach(position, orientation)?,
                },
            })
        })
        .transpose()?;
    let gripper = gripper
        .map(|gripper| core.check_gripper_target(gripper.angle, gripper.joint_speed))
        .transpose()?;
    Ok(AdmittedArmAction {
        arm,
        core,
        fencing_token,
        movement,
        gripper,
    })
}

struct ClearanceMember {
    arm: String,
    geometry: crate::self_collision::GroupCollisionArm,
    start: Vec<f64>,
    end: Vec<f64>,
}

fn clearance_members(actions: &[AdmittedArmAction<'_>]) -> anyhow::Result<Vec<ClearanceMember>> {
    let mut members = Vec::with_capacity(actions.len());
    let mut moving_arms = 0;
    let mut moving_jaws = 0;
    for action in actions {
        let core = &*action.core;
        let geometry = core.group_collision.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "Arm {} needs a base pose and collision geometry for grouped motion",
                action.arm
            )
        })?;
        anyhow::ensure!(
            !core.gripper_command_pending(),
            "Wait for the gripper on {} before starting grouped motion",
            action.arm
        );
        let (initial, target) = match &action.movement {
            Some(AdmittedMovement::Trajectory { decision, .. }) => {
                moving_arms += 1;
                let corners = &decision.plan.segments[0].corners;
                (corners[0].as_slice(), corners[1].as_slice())
            }
            Some(AdmittedMovement::PolicyPose { .. }) => {
                anyhow::bail!(
                    "Grouped clearance cannot check policy motion on {}",
                    action.arm
                );
            }
            None => {
                let joints = core.serverary_joints().ok_or_else(|| {
                    anyhow::anyhow!(
                        "Arm {} must be holding with joint feedback for grouped gripper motion",
                        action.arm
                    )
                })?;
                (joints, joints)
            }
        };
        anyhow::ensure!(
            !geometry.has_gripper(initial.len()) || geometry.gripper_angle.is_some(),
            "Arm {} needs jaw feedback for grouped motion",
            action.arm
        );
        let target_jaw = action
            .gripper
            .map(|target| target.angle.radians())
            .or(geometry.gripper_angle);
        if target_jaw != geometry.gripper_angle {
            moving_jaws += 1;
        }
        let initial = geometry.joints_with_gripper(initial, geometry.gripper_angle);
        let target = geometry.joints_with_gripper(target, target_jaw);
        members.push(ClearanceMember {
            arm: action.arm.clone(),
            geometry: geometry.clone(),
            start: initial,
            end: target,
        });
    }
    // ROBOT-SAFETY: A jaw advances independently from the grouped joint trajectory and
    // other jaws. Only sweep one independent motion at a time.
    anyhow::ensure!(
        moving_jaws == 0 || (moving_jaws == 1 && moving_arms == 0),
        "Use separate steps for grouped arm motion and each jaw movement"
    );
    Ok(members)
}

fn append_stationary_siblings(
    members: &mut Vec<ClearanceMember>,
    nonparticipants: &BTreeMap<&str, &mut ArmCore>,
    now: Now,
) {
    for (&arm, core) in nonparticipants {
        let Some(geometry) = &core.group_collision else {
            continue;
        };
        let Some(joints) = core.stationary_clearance_joints(now) else {
            continue;
        };
        if geometry.has_gripper(joints.len()) && !geometry.gripper_angle.is_some_and(f64::is_finite)
        {
            continue;
        }
        let joints = geometry.joints_with_gripper(joints, geometry.gripper_angle);
        members.push(ClearanceMember {
            arm: arm.to_owned(),
            geometry: geometry.clone(),
            start: joints.clone(),
            end: joints,
        });
    }
}

fn check_group_clearance(
    members: &[ClearanceMember],
    participant_count: usize,
) -> anyhow::Result<()> {
    use hebbian_robot_geometry::self_collision::{CollisionWorkspace, InterBodyCheck};

    use crate::self_collision::INTER_ARM_PENETRATION_METERS;
    let start = members
        .iter()
        .flat_map(|member| member.start.iter().copied())
        .collect::<Vec<_>>();
    let end = members
        .iter()
        .flat_map(|member| member.end.iter().copied())
        .collect::<Vec<_>>();
    let mut joints = members
        .iter()
        .map(|member| member.start.clone())
        .collect::<Vec<_>>();
    let mut workspace = CollisionWorkspace::default();
    for fraction in std::iter::once(0.0).chain(crate::robot::path_sample_fractions(&start, &end)) {
        for (member, arm_joints) in members.iter().zip(&mut joints) {
            crate::robot::interpolate_path_sample(&member.start, &member.end, fraction, arm_joints);
        }
        let bodies = members
            .iter()
            .zip(&joints)
            .map(|(member, joints)| member.geometry.body(joints))
            .collect::<Vec<_>>();
        let (participants, stationary) = bodies.split_at(participant_count);
        if let Some(hit) = workspace.scene_collision(participants, INTER_ARM_PENETRATION_METERS)? {
            let [first, second] = hit.bodies;
            let [first_link, second_link] = hit.links;
            anyhow::bail!(
                "Grouped motion would exceed allowed penetration between {}:{first_link} and {}:{second_link}",
                members[first].arm,
                members[second].arm
            );
        }
        for (index, moving) in participants.iter().enumerate() {
            for (outside, still) in stationary.iter().enumerate() {
                let pair = [
                    members[index].geometry.body(moving.joints),
                    members[participant_count + outside]
                        .geometry
                        .body(still.joints),
                ];
                if let InterBodyCheck::Overlap([moving_link, still_link]) =
                    workspace.inter_body_overlap(&pair, INTER_ARM_PENETRATION_METERS, || false)?
                {
                    anyhow::bail!(
                        "Grouped motion would exceed allowed penetration between {}:{moving_link} and stationary {}:{still_link}",
                        members[index].arm,
                        members[participant_count + outside].arm
                    );
                }
            }
        }
    }
    Ok(())
}

fn invalid_step(detail: String) -> Rejection {
    Rejection {
        reason: RejectionReason::InvalidTarget,
        detail,
    }
}

// INVARIANT: Validate every resource before admitting the entire step in one control-loop cycle.
fn prepare_action_step<'a>(
    cores: &mut BTreeMap<&str, &'a mut ArmCore>,
    actions: Vec<PreparedArmAction>,
    fencing_tokens: &BTreeMap<String, u64>,
) -> Result<Vec<AdmittedArmAction<'a>>, Rejection> {
    if actions.is_empty() {
        return Err(invalid_step("An action step needs at least one arm".into()));
    }
    let mut names = actions
        .iter()
        .map(PreparedArmAction::arm)
        .collect::<Vec<_>>();
    names.sort_unstable();
    if let Some([duplicate, _]) = names.windows(2).find(|pair| pair[0] == pair[1]) {
        return Err(invalid_step(format!("Arm {duplicate} appears twice")));
    }
    if fencing_tokens.len() != actions.len() {
        return Err(invalid_step(
            "An action step needs one fencing token per arm".into(),
        ));
    }
    let scope = if actions.len() == 1 {
        MotionScope::Individual
    } else {
        MotionScope::Grouped
    };
    let actions = actions
        .into_iter()
        .map(|action| {
            let core = cores
                .remove(action.arm())
                .ok_or_else(|| invalid_step(format!("No arm {}", action.arm())))?;
            let arm = action.arm().to_owned();
            let fencing_token = *fencing_tokens
                .get(&arm)
                .ok_or_else(|| invalid_step(format!("No fencing token for arm {arm}")))?;
            prepare_arm_action(core, action, fencing_token, scope).map_err(|refused| Rejection {
                reason: refused.reason,
                detail: format!("{arm}: {}", refused.detail),
            })
        })
        .collect::<Result<Vec<_>, Rejection>>()?;
    Ok(actions)
}

fn admit_action_step(
    mut cores: BTreeMap<&str, &mut ArmCore>,
    actions: Vec<PreparedArmAction>,
    fencing_tokens: &BTreeMap<String, u64>,
    now: Now,
    trace_context: Option<&TraceContext>,
    checked: Option<&[ClearanceMember]>,
) -> Result<Vec<ArmRecord>, Rejection> {
    let actions = prepare_action_step(&mut cores, actions, fencing_tokens)?;
    let grouped = actions.len() > 1;
    if grouped {
        let members =
            clearance_members(&actions).map_err(|error| invalid_step(format!("{error:#}")))?;
        let checked_paths = checked.and_then(|members| members.get(..actions.len()));
        check_prepared_clearance(&members, checked_paths)?;
        if let Some(checked_siblings) = checked.and_then(|members| members.get(actions.len()..)) {
            check_stationary_siblings(checked_siblings, &cores, now)?;
        }
    }
    let group = grouped.then(|| SynchronizedMoveMembership {
        id: crate::arm::new_identifier().into(),
        arms: actions
            .iter()
            .filter(|action| matches!(action.movement, Some(AdmittedMovement::Trajectory { .. })))
            .map(|action| action.arm.clone())
            .collect(),
    });
    let mut records = Vec::new();
    for action in actions {
        action.commit(group.as_ref(), now, trace_context, &mut records);
    }
    Ok(records)
}

fn check_stationary_siblings(
    checked: &[ClearanceMember],
    cores: &BTreeMap<&str, &mut ArmCore>,
    now: Now,
) -> Result<(), Rejection> {
    // WHY: Allow one nominal 12-bit encoder tick without accepting a stale or moving sibling.
    const MAX_SIBLING_JOINT_DRIFT: f64 = std::f64::consts::TAU / 4096.0;
    for sibling in checked {
        let still_matches = cores.get(sibling.arm.as_str()).is_some_and(|core| {
            let Some(joints) = core.stationary_clearance_joints(now) else {
                return false;
            };
            let Some(geometry) = &core.group_collision else {
                return false;
            };
            if geometry.has_gripper(joints.len())
                && !geometry.gripper_angle.is_some_and(f64::is_finite)
            {
                return false;
            }
            let measured = geometry.joints_with_gripper(joints, geometry.gripper_angle);
            geometry.base == sibling.geometry.base
                && Arc::ptr_eq(&geometry.guard, &sibling.geometry.guard)
                && measured.len() == sibling.start.len()
                && measured
                    .iter()
                    .zip(&sibling.start)
                    .all(|(current, checked)| (current - checked).abs() <= MAX_SIBLING_JOINT_DRIFT)
        });
        if !still_matches {
            return Err(invalid_step(format!(
                "Stationary arm {} moved or lost feedback during clearance preparation",
                sibling.arm
            )));
        }
    }
    Ok(())
}

fn check_prepared_clearance(
    members: &[ClearanceMember],
    checked: Option<&[ClearanceMember]>,
) -> Result<(), Rejection> {
    if checked.is_some_and(|checked| {
        checked.len() == members.len()
            && checked.iter().zip(members).all(|(before, current)| {
                before.arm == current.arm
                    && before.geometry.base == current.geometry.base
                    && Arc::ptr_eq(&before.geometry.guard, &current.geometry.guard)
                    && before
                        .start
                        .iter()
                        .map(|joint| joint.to_bits())
                        .eq(current.start.iter().map(|joint| joint.to_bits()))
                    && before
                        .end
                        .iter()
                        .map(|joint| joint.to_bits())
                        .eq(current.end.iter().map(|joint| joint.to_bits()))
            })
    }) {
        Ok(())
    } else {
        Err(invalid_step(
            "The grouped path changed during clearance preparation".into(),
        ))
    }
}

impl AdmittedArmAction<'_> {
    fn commit(
        self,
        group: Option<&SynchronizedMoveMembership>,
        now: Now,
        trace_context: Option<&TraceContext>,
        records: &mut Vec<ArmRecord>,
    ) {
        let Self {
            arm,
            core,
            fencing_token,
            movement,
            gripper,
        } = self;
        core.highest_fencing_token = core.highest_fencing_token.max(fencing_token);
        core.set_trace_context(trace_context.cloned());
        let mut jaw_motion_owner = None;
        if let Some(movement) = movement {
            let record = match movement {
                AdmittedMovement::Trajectory {
                    label,
                    decision,
                    short,
                } => {
                    let has_waypoint_jaw = decision.plan.segments.iter().any(|section| {
                        section
                            .pass_through
                            .is_some_and(|point| point.gripper_angle.is_some())
                    });
                    let record = core.apply_move(&label, decision, short, group.cloned(), now);
                    if has_waypoint_jaw {
                        jaw_motion_owner = Some(record.command_id.clone());
                    }
                    record
                }
                AdmittedMovement::PolicyPose { label, goal } => core.apply_reach(&label, goal, now),
            };
            records.push(ArmRecord {
                arm: arm.clone(),
                record,
            });
        }
        if let Some(target) = gripper {
            records.push(ArmRecord {
                arm,
                record: core.apply_gripper(target, jaw_motion_owner, now),
            });
        }
        core.set_trace_context(None);
    }
}

#[cfg(test)]
pub(crate) fn apply_single_request(request: crate::arm_requests::ArmRequest, arm: &mut ArmCore) {
    let crate::arm_requests::ArmRequest::Single(request) = request else {
        panic!("Expected a single-arm request");
    };
    apply_arm_request(request, arm);
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;

    use crate::arm::Limits;
    use crate::arm_requests::arm_channel;
    use hebbian_contracts::{ArmMove, CommandRecord, CornerPlan, Segment};

    fn admit_test_action_step(
        cores: BTreeMap<&str, &mut ArmCore>,
        actions: Vec<PreparedArmAction>,
        now: Now,
    ) -> Result<Vec<ArmRecord>, Rejection> {
        let fencing_tokens = actions
            .iter()
            .map(|action| (action.arm().to_owned(), 0))
            .collect();
        admit_fenced_test_step(cores, actions, fencing_tokens, now)
    }

    fn admit_fenced_test_step(
        mut cores: BTreeMap<&str, &mut ArmCore>,
        actions: Vec<PreparedArmAction>,
        fencing_tokens: BTreeMap<String, u64>,
        now: Now,
    ) -> Result<Vec<ArmRecord>, Rejection> {
        let mut worker = GroupClearanceWorker::new();
        let (reply, answer) = channel();
        worker.apply(
            GroupRequest::ActionStep {
                fencing_tokens,
                actions,
                trace_context: None,
                now,
                reply: CommandReply::Blocking(reply),
            },
            cores
                .iter_mut()
                .map(|(name, core)| (*name, &mut **core))
                .collect(),
        );
        if worker.pending_arms.is_some() {
            let (work, result) = worker
                .checked
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            worker.commit(work, result, || cores);
        }
        answer.recv().unwrap()
    }

    fn admit_group(
        cores: BTreeMap<&str, &mut ArmCore>,
        label: &str,
        moves: Vec<ArmMove>,
        now: Now,
    ) -> Result<Vec<CommandRecord>, Rejection> {
        admit_test_action_step(
            cores,
            moves
                .into_iter()
                .map(|part| PreparedArmAction::from_group_move(label, part))
                .collect(),
            now,
        )
        .map(|records| records.into_iter().map(|record| record.record).collect())
    }

    fn core() -> ArmCore {
        ArmCore::new(
            Limits {
                live_timeout: std::time::Duration::from_millis(500),
                joint_bounds: hebbian_robot_geometry::joint_limits::JointRecoveryLimits::new(
                    &[-2.0, -2.0],
                    &[2.0, 2.0],
                    0.035,
                )
                .unwrap(),
                gripper: None,
                pose_goals: None,
                jaw_closing_axis: hebbian_contracts::JawClosingAxis::X,
                default_joint_speed: 1.0,
                max_joint_speed: 2.0,
                trajectory_limits: hebbian_contracts::TrajectoryLimits {
                    acceleration_limit: 20.0,
                    jerk_limit: 200.0,
                },
            },
            |_| {},
        )
    }

    fn holding_core() -> ArmCore {
        let mut core = core();
        core.enabled(&[0.0, 0.0], None, Now::current());
        core
    }

    fn part(arm: &str, target: [f64; 2]) -> ArmMove {
        ArmMove {
            arm: arm.to_owned(),
            plan: CornerPlan {
                segments: vec![Segment {
                    initial_gripper_angle: None,
                    final_gripper_angle: None,
                    pass_through: None,
                    label: "go".into(),
                    corners: vec![vec![0.0, 0.0], target.to_vec()],
                    minimum_duration_seconds: None,
                    destination_position: None,
                    destination_quaternion: None,
                }],
                peak_speed: 1.0,
                trajectory_limits: None,
            },
            joint_speed: hebbian_contracts::JointSpeed::new(1.0).unwrap(),
            path_limited: None,
            pose_limited: None,
        }
    }

    #[test]
    fn an_empty_inbox_returns_at_once_and_a_request_waits_for_the_loop_to_answer() {
        let (handle, inbox) = arm_channel();
        assert!(inbox.next().is_none(), "an empty inbox does not wait");

        let answer = handle.submit_unawaited(Command::Enable, 0, None).unwrap();
        assert!(answer.try_recv().is_err());
        let request = loop {
            if let Some(request) = inbox.next() {
                break request;
            }
            std::thread::yield_now();
        };
        let mut owned = core();
        apply_single_request(request, &mut owned);
        let record = answer.recv().unwrap().unwrap();
        assert_eq!(record.label, "enable");
        assert_eq!(
            owned.record(&record.command_id).map(|held| &held.label),
            Some(&record.label),
            "the loop's core holds the record the reader was given"
        );
    }

    #[test]
    fn a_refusal_reaches_the_reader_as_it_came_from_the_core() {
        let (handle, inbox) = arm_channel();
        let answer = handle.submit_unawaited(Command::Disable, 0, None).unwrap();
        let mut owned = core();
        apply_single_request(inbox.next().unwrap(), &mut owned);
        let refused = answer.recv().unwrap().unwrap_err();
        assert_eq!(refused.reason, RejectionReason::NotEnabled);
    }

    #[test]
    fn a_reader_is_refused_not_stranded_when_the_loop_is_gone() {
        let (handle, inbox) = arm_channel();
        let waiting = handle.submit_unawaited(Command::Enable, 0, None).unwrap();
        drop(inbox);
        assert!(waiting.recv().is_err(), "the unanswered request is dropped");
        assert_eq!(
            handle
                .submit_unawaited(Command::Enable, 0, None)
                .unwrap_err()
                .detail,
            "The control loop is not running"
        );
    }

    #[test]
    fn requests_are_applied_in_the_order_they_were_sent() {
        let (handle, inbox) = arm_channel();
        let first = handle.submit_unawaited(Command::Enable, 0, None).unwrap();
        let second = handle.submit_unawaited(Command::Enable, 0, None).unwrap();
        let mut owned = core();
        while let Some(request) = inbox.next() {
            apply_single_request(request, &mut owned);
        }
        assert!(first.recv().unwrap().is_ok());
        assert_eq!(
            second.recv().unwrap().unwrap_err().reason,
            RejectionReason::ArmBusy,
            "the second enable found the first queued"
        );
    }

    #[test]
    fn a_group_with_one_arm_that_refuses_is_queued_in_none() {
        let mut left = holding_core();
        let mut right = core();
        let cores = BTreeMap::from([("left", &mut left), ("right", &mut right)]);
        let refused = admit_group(
            cores,
            "together",
            vec![part("left", [0.5, 0.0]), part("right", [0.5, 0.0])],
            Now::current(),
        )
        .unwrap_err();
        assert!(refused.detail.starts_with("right: "), "{}", refused.detail);
        assert!(
            left.next_job().is_none(),
            "the arm that could take its part was left alone"
        );
    }

    #[test]
    fn a_group_is_refused_when_either_arm_lacks_collision_geometry() {
        use crate::self_collision::GroupCollisionArm;
        use nalgebra::Isometry3;

        for (left_geometry, right_geometry, missing_arm) in [
            (true, true, None),
            (false, true, Some("left")),
            (true, false, Some("right")),
        ] {
            let mut left = holding_core();
            let mut right = holding_core();
            if left_geometry {
                left.group_collision = Some(GroupCollisionArm {
                    guard: synthetic_sibling_guard(),
                    base: Isometry3::identity(),
                    gripper_angle: None,
                });
            }
            if right_geometry {
                right.group_collision = Some(GroupCollisionArm {
                    guard: synthetic_sibling_guard(),
                    base: Isometry3::translation(4.0, 0.0, 0.0),
                    gripper_angle: None,
                });
            }
            let cores = BTreeMap::from([("left", &mut left), ("right", &mut right)]);
            let outcome = admit_group(
                cores,
                "together",
                vec![part("left", [0.5, 0.0]), part("right", [0.0, 0.5])],
                Now::current(),
            );
            if let Some(missing_arm) = missing_arm {
                let refusal = outcome.unwrap_err();
                assert!(
                    refusal.detail.contains(&format!(
                        "Arm {missing_arm} needs a base pose and collision geometry"
                    )),
                    "{}",
                    refusal.detail
                );
                assert!(left.next_job().is_none() && right.next_job().is_none());
            } else {
                assert!(outcome.is_ok());
                assert!(left.next_job().is_some() && right.next_job().is_some());
            }
        }
    }

    fn synthetic_sibling_guard() -> Arc<crate::self_collision::SelfCollisionGuard> {
        use crate::self_collision::SelfCollisionGuard;

        let urdf = r#"<robot name="test">
            <link name="base"/><link name="arm"/>
            <link name="tip"><collision><origin xyz="0.3 0 0"/><geometry><box size="0.08 0.08 0.08"/></geometry></collision></link>
            <joint name="a" type="revolute"><parent link="base"/><child link="arm"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
            <joint name="b" type="revolute"><parent link="arm"/><child link="tip"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
        </robot>"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sibling.urdf");
        std::fs::write(&path, urdf).unwrap();
        let robot = Arc::new(crate::robot::Robot::load(&path, &["a".into(), "b".into()]).unwrap());
        Arc::new(SelfCollisionGuard::new(robot, 0.003, &[]).unwrap())
    }

    #[test]
    fn group_admission_considers_a_measured_stationary_nonparticipant() {
        use crate::self_collision::GroupCollisionArm;
        use hebbian_robot_geometry::self_collision::CollisionWorkspace;
        use nalgebra::Isometry3;

        let guard = synthetic_sibling_guard();
        let model = |base| GroupCollisionArm {
            guard: guard.clone(),
            base,
            gripper_angle: None,
        };
        let target = [0.55, 0.0];
        for blocked in [false, true] {
            let mut left = holding_core();
            let mut right = holding_core();
            let mut sibling = core();
            let now = Now::current();
            sibling.observe(now, &[0.0, 0.0], None, None);
            let left_geometry = model(Isometry3::identity());
            let sibling_base = if blocked {
                Isometry3::translation(-0.091, 0.215, 0.0)
            } else {
                Isometry3::translation(4.0, 0.0, 0.0)
            };
            let sibling_geometry = model(sibling_base);
            let mut workspace = CollisionWorkspace::default();
            for (joints, expected) in [([0.0, 0.0], false), (target, blocked)] {
                assert_eq!(
                    workspace
                        .scene_collision(
                            &[
                                left_geometry.body(&joints),
                                sibling_geometry.body(&[0.0, 0.0])
                            ],
                            crate::self_collision::INTER_ARM_PENETRATION_METERS,
                        )
                        .unwrap()
                        .is_some(),
                    expected
                );
            }
            left.group_collision = Some(left_geometry);
            right.group_collision = Some(model(Isometry3::translation(2.0, 0.0, 0.0)));
            sibling.group_collision = Some(sibling_geometry);
            let outcome = admit_group(
                BTreeMap::from([
                    ("left", &mut left),
                    ("right", &mut right),
                    ("sibling", &mut sibling),
                ]),
                "stationary sibling",
                vec![part("left", target), part("right", target)],
                now,
            );
            assert!(sibling.next_job().is_none());
            if blocked {
                let refusal = outcome.expect_err("a stationary sibling blocks the path");
                assert_eq!(refusal.reason, RejectionReason::InvalidTarget);
                assert!(refusal.detail.contains("left") && refusal.detail.contains("sibling"));
                assert!(left.next_job().is_none() && right.next_job().is_none());
            } else {
                assert_eq!(outcome.unwrap().len(), 2);
            }
        }
    }

    #[test]
    fn group_admission_tolerates_encoder_jitter_but_rejects_a_changed_sibling() {
        use crate::self_collision::GroupCollisionArm;
        use nalgebra::Isometry3;

        let guard = synthetic_sibling_guard();
        for delta in [Some(0.001), Some(0.1), None] {
            let mut left = holding_core();
            let mut right = holding_core();
            let mut sibling = core();
            // WHY: Keep the checked geometry clear to isolate snapshot revalidation.
            for (arm, x) in [(&mut left, 0.0), (&mut right, 2.0), (&mut sibling, 4.0)] {
                arm.group_collision = Some(GroupCollisionArm {
                    guard: guard.clone(),
                    base: Isometry3::translation(x, 0.0, 0.0),
                    gripper_angle: None,
                });
            }
            let now = Now::current();
            sibling.observe(now, &[0.0, 0.0], None, None);
            let mut worker = GroupClearanceWorker::new();
            let (reply, answer) = channel();
            worker.apply(
                GroupRequest::ActionStep {
                    fencing_tokens: BTreeMap::from([("left".into(), 0), ("right".into(), 0)]),
                    actions: [part("left", [0.8, 0.0]), part("right", [0.8, 0.0])]
                        .into_iter()
                        .map(|part| PreparedArmAction::from_group_move("changing sibling", part))
                        .collect(),
                    trace_context: None,
                    now,
                    reply: CommandReply::Blocking(reply),
                },
                BTreeMap::from([
                    ("left", &mut left),
                    ("right", &mut right),
                    ("sibling", &mut sibling),
                ]),
            );
            let (work, result) = worker
                .checked
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(
                work.members.len(),
                3,
                "the initial sibling sample was checked"
            );
            if let Some(delta) = delta {
                sibling.observe(Now::current(), &[0.0, delta], None, None);
            } else {
                let mut old = Now::current();
                old.instant -= std::time::Duration::from_secs(1);
                sibling.observe(old, &[0.0, 0.0], None, None);
            }
            worker.commit(work, result, || {
                BTreeMap::from([
                    ("left", &mut left),
                    ("right", &mut right),
                    ("sibling", &mut sibling),
                ])
            });
            let outcome = answer.recv().unwrap();
            if delta == Some(0.001) {
                assert_eq!(outcome.unwrap().len(), 2);
                assert!(left.next_job().is_some() && right.next_job().is_some());
            } else {
                assert!(
                    outcome
                        .unwrap_err()
                        .detail
                        .contains("Stationary arm sibling")
                );
                assert!(left.next_job().is_none() && right.next_job().is_none());
            }
            assert!(sibling.next_job().is_none());
        }
    }

    fn so101_collision_guard() -> std::sync::Arc<crate::self_collision::SelfCollisionGuard> {
        use crate::robot::Robot;
        use crate::self_collision::SelfCollisionGuard;
        use std::sync::Arc;

        let names = [
            "shoulder_pan",
            "shoulder_lift",
            "elbow_flex",
            "wrist_flex",
            "wrist_roll",
            "gripper",
        ]
        .map(str::to_owned);
        let urdf = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../robots/so101/model/robot-soft-gripper-camera.urdf");
        let robot = Arc::new(Robot::load(&urdf, &names).unwrap());
        Arc::new(SelfCollisionGuard::new(robot, 0.01, &[]).unwrap())
    }

    fn so101_joints(pan: f64) -> Vec<f64> {
        vec![pan, -1.0, 1.0, 0.5, 0.0]
    }

    fn so101_group_arm(
        guard: std::sync::Arc<crate::self_collision::SelfCollisionGuard>,
        direction: f64,
        start: f64,
        jaw: f64,
    ) -> ArmCore {
        let mut arm = ArmCore::new(
            Limits {
                live_timeout: std::time::Duration::from_millis(500),
                joint_bounds: hebbian_robot_geometry::joint_limits::JointRecoveryLimits::new(
                    &[-1.5; 5], &[1.5; 5], 0.035,
                )
                .unwrap(),
                gripper: Some((0.0, 1.5)),
                pose_goals: Some(crate::arm::PoseGoalSettings {
                    position_tolerance_meters: 0.01,
                    orientation_tolerance_radians: 0.1,
                }),
                jaw_closing_axis: hebbian_contracts::JawClosingAxis::X,
                default_joint_speed: 1.0,
                max_joint_speed: 2.0,
                trajectory_limits: hebbian_contracts::TrajectoryLimits {
                    acceleration_limit: 20.0,
                    jerk_limit: 200.0,
                },
            },
            |_| {},
        );
        arm.group_collision = Some(crate::self_collision::GroupCollisionArm {
            guard,
            base: nalgebra::Isometry3::translation(0.0, direction * 0.190_574_745, 0.0),
            gripper_angle: Some(jaw),
        });
        let now = Now::current();
        let joints = so101_joints(direction * start);
        arm.observe(now, &joints, None, None);
        arm.enabled(&joints, None, now);
        arm
    }

    fn so101_group_move(name: &str, direction: f64, start: f64, target: f64) -> ArmMove {
        let mut movement = part(name, [0.0, 0.0]);
        movement.plan.segments[0].corners = vec![
            so101_joints(direction * start),
            so101_joints(direction * target),
        ];
        movement
    }

    #[test]
    fn group_admission_allows_a_close_pass_and_light_contact_but_refuses_a_crossing() {
        let guard = so101_collision_guard();
        for (start, target, jaw, accepted) in [
            (0.5, 0.8, 0.0, true),
            (0.8, 0.92, 0.0, true),
            (0.8, 1.05, 0.0, false),
            (0.8, 1.05, 1.5, false),
        ] {
            let mut left = so101_group_arm(guard.clone(), 1.0, start, jaw);
            let mut right = so101_group_arm(guard.clone(), -1.0, start, jaw);
            let cores = BTreeMap::from([("left", &mut left), ("right", &mut right)]);
            let actions: Vec<_> = [
                so101_group_move("right", -1.0, start, target),
                so101_group_move("left", 1.0, start, target),
            ]
            .into_iter()
            .map(|movement| PreparedArmAction::from_group_move("crossing", movement))
            .collect();
            let outcome = admit_test_action_step(cores, actions, Now::current());
            if accepted {
                let records = outcome.unwrap();
                assert_eq!(records.len(), 2);
                assert_eq!(records[0].arm, "right");
                assert_eq!(records[1].arm, "left");
                assert_eq!(records[0].record.group_id(), records[1].record.group_id());
                assert!(records[0].record.group_id().is_some());
            } else {
                assert!(outcome.unwrap_err().detail.contains("allowed penetration"));
            }
            assert_eq!(left.next_job().is_some(), accepted);
            assert_eq!(right.next_job().is_some(), accepted);
        }
    }

    #[test]
    fn grouped_admission_refuses_a_path_when_the_checked_jaw_pose_changes() {
        let guard = so101_collision_guard();
        let mut left = so101_group_arm(guard.clone(), 1.0, 0.5, 0.0);
        let mut right = so101_group_arm(guard, -1.0, 0.5, 0.0);
        let actions: Vec<_> = [
            so101_group_move("left", 1.0, 0.5, 0.8),
            so101_group_move("right", -1.0, 0.5, 0.8),
        ]
        .into_iter()
        .map(|movement| PreparedArmAction::from_group_move("together", movement))
        .collect();
        let (reply, answer) = channel();
        let mut worker = GroupClearanceWorker::new();
        worker.apply(
            GroupRequest::ActionStep {
                fencing_tokens: actions
                    .iter()
                    .map(|action| (action.arm().to_owned(), 0))
                    .collect(),
                actions,
                trace_context: None,
                now: Now::current(),
                reply: CommandReply::Blocking(reply),
            },
            BTreeMap::from([("left", &mut left), ("right", &mut right)]),
        );
        let (work, result) = worker
            .checked
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(result.is_ok());
        right.group_collision.as_mut().unwrap().gripper_angle = Some(0.2);
        worker.commit(work, result, || {
            BTreeMap::from([("left", &mut left), ("right", &mut right)])
        });
        assert!(
            answer
                .recv()
                .unwrap()
                .unwrap_err()
                .detail
                .contains("changed during clearance preparation")
        );
        assert!(left.next_job().is_none() && right.next_job().is_none());
    }

    #[test]
    fn grouped_motion_refuses_independent_jaw_or_policy_motion_before_either_arm_starts() {
        let guard = so101_collision_guard();
        for (right_action, reason) in [
            (
                PreparedArmAction::movement(
                    "right".into(),
                    PreparedMovement::PolicyPose {
                        label: "move_to_pose".into(),
                        position: [0.2, 0.0, 0.2],
                        orientation: hebbian_contracts::PoseOrientation::Quaternion {
                            quaternion: [0.0, 0.0, 0.0, 1.0],
                        },
                    },
                ),
                "cannot check policy motion",
            ),
            (
                PreparedArmAction::gripper(
                    "right".into(),
                    crate::action_step::PreparedGripper {
                        angle: hebbian_contracts::JawAngle::try_from(0.2).unwrap(),
                        joint_speed: None,
                    },
                ),
                "separate steps",
            ),
        ] {
            let mut left = so101_group_arm(guard.clone(), 1.0, 0.5, 0.0);
            let mut right = so101_group_arm(guard.clone(), -1.0, 0.5, 0.0);
            let cores = BTreeMap::from([("left", &mut left), ("right", &mut right)]);
            let movement = so101_group_move("left", 1.0, 0.5, 0.8);
            let left_action = PreparedArmAction::from_group_move("move_to_joints", movement);
            let error =
                admit_test_action_step(cores, vec![left_action, right_action], Now::current())
                    .unwrap_err();
            assert!(error.detail.contains(reason), "{error:?}");
            assert!(left.next_job().is_none());
            assert!(right.next_job().is_none());
            assert!(!right.gripper_command_pending());
        }
    }

    #[test]
    fn a_group_is_refused_for_an_unknown_or_repeated_arm_or_no_arm() {
        let mut only = holding_core();
        let mut detail = |moves| {
            admit_group(
                BTreeMap::from([("only", &mut only)]),
                "x",
                moves,
                Now::current(),
            )
            .unwrap_err()
            .detail
        };
        assert!(detail(vec![]).contains("at least one arm"));
        assert_eq!(
            detail(vec![part("only", [0.1, 0.0]), part("only", [0.1, 0.0])]),
            "Arm only appears twice"
        );
        assert_eq!(detail(vec![part("gone", [0.1, 0.0])]), "No arm gone");
    }

    fn accept_stop_fence(core: &mut ArmCore, token: u64) -> CommandRecord {
        let (handle, inbox) = arm_channel();
        let stop = handle.submit_unawaited(Command::Stop, token, None).unwrap();
        apply_single_request(inbox.next().unwrap(), core);
        stop.recv().unwrap().unwrap()
    }

    #[test]
    fn stop_fences_a_delayed_direct_motion_submission() {
        let mut core = holding_core();
        let stop = accept_stop_fence(&mut core, 2);
        let (handle, inbox) = arm_channel();
        let delayed = handle
            .submit_unawaited(
                Command::StartLiveMotion {
                    target: hebbian_contracts::LiveTarget::Joints {
                        positions: vec![0.1, 0.0],
                        gripper_angle: None,
                    },
                    joint_speed: None,
                },
                1,
                None,
            )
            .unwrap();
        apply_single_request(inbox.next().unwrap(), &mut core);
        assert_eq!(
            delayed.recv().unwrap().unwrap_err().reason,
            RejectionReason::ArmBusy
        );
        assert_eq!(core.last_finished(), Some(&stop));
        assert!(core.next_job().is_none());
    }

    #[test]
    fn stop_fences_a_delayed_single_arm_step() {
        let mut core = holding_core();
        let now = Now::current();
        let stop = accept_stop_fence(&mut core, 2);
        let action = PreparedArmAction::from_group_move("move", part("arm", [0.1, 0.0]));
        let refused = admit_fenced_test_step(
            BTreeMap::from([("arm", &mut core)]),
            vec![action.clone()],
            BTreeMap::from([("arm".into(), 1)]),
            now,
        )
        .unwrap_err();
        assert_eq!(refused.reason, RejectionReason::ArmBusy);
        assert_eq!(core.last_finished(), Some(&stop));
        assert!(core.next_job().is_none());
        let admitted = admit_fenced_test_step(
            BTreeMap::from([("arm", &mut core)]),
            vec![action],
            BTreeMap::from([("arm".into(), 3)]),
            now,
        )
        .unwrap();
        assert_eq!(admitted.len(), 1);
        assert_eq!(core.highest_fencing_token, 3);
    }

    #[test]
    fn disable_fences_a_delayed_step_before_release_runs() {
        let mut core = holding_core();
        let (handle, inbox) = arm_channel();
        let disable = handle.submit_unawaited(Command::Disable, 2, None).unwrap();
        apply_single_request(inbox.next().unwrap(), &mut core);
        let release = disable.recv().unwrap().unwrap();

        let refused = admit_fenced_test_step(
            BTreeMap::from([("arm", &mut core)]),
            vec![PreparedArmAction::from_group_move(
                "move",
                part("arm", [0.1, 0.0]),
            )],
            BTreeMap::from([("arm".into(), 1)]),
            Now::current(),
        )
        .unwrap_err();
        assert_eq!(refused.reason, RejectionReason::ArmBusy);
        assert!(
            matches!(core.next_job(), Some(crate::arm::ArmTask::Release { command_id }) if command_id == release.command_id)
        );
    }

    #[test]
    fn stop_fences_all_arms_of_a_delayed_group_step() {
        let guard = so101_collision_guard();
        let mut left = so101_group_arm(guard.clone(), 1.0, 0.5, 0.0);
        let mut right = so101_group_arm(guard, -1.0, 0.5, 0.0);
        let stop = accept_stop_fence(&mut right, 2);
        let actions = [
            so101_group_move("left", 1.0, 0.5, 0.8),
            so101_group_move("right", -1.0, 0.5, 0.8),
        ]
        .into_iter()
        .map(|movement| PreparedArmAction::from_group_move("group", movement))
        .collect::<Vec<_>>();
        let refused = admit_fenced_test_step(
            BTreeMap::from([("left", &mut left), ("right", &mut right)]),
            actions.clone(),
            BTreeMap::from([("left".into(), 1), ("right".into(), 1)]),
            Now::current(),
        )
        .unwrap_err();
        assert_eq!(refused.reason, RejectionReason::ArmBusy);
        assert!(refused.detail.starts_with("right:"));
        assert_eq!(left.highest_fencing_token, 0);
        assert_eq!(right.last_finished(), Some(&stop));
        assert!(left.next_job().is_none() && right.next_job().is_none());
        let admitted = admit_fenced_test_step(
            BTreeMap::from([("left", &mut left), ("right", &mut right)]),
            actions,
            BTreeMap::from([("left".into(), 3), ("right".into(), 3)]),
            Now::current(),
        )
        .unwrap();
        assert_eq!(admitted.len(), 2);
        assert_eq!(left.highest_fencing_token, 3);
        assert_eq!(right.highest_fencing_token, 3);
    }

    #[test]
    fn an_out_of_bounds_group_preserves_both_arms_and_their_previous_records() {
        let guard = so101_collision_guard();
        let mut left = so101_group_arm(guard.clone(), 1.0, 0.5, 0.0);
        let mut right = so101_group_arm(guard, -1.0, 0.5, 0.0);
        let now = Now::current();
        let left_previous = left.submit(Command::Stop, now).unwrap();
        let right_previous = right.submit(Command::Stop, now).unwrap();
        let moves = |right_target| {
            vec![
                so101_group_move("left", 1.0, 0.5, 0.8),
                so101_group_move("right", -1.0, 0.5, right_target),
            ]
        };
        let refusal = admit_group(
            BTreeMap::from([("left", &mut left), ("right", &mut right)]),
            "joint limits",
            moves(1.6),
            now,
        )
        .unwrap_err();
        assert_eq!(refusal.reason, RejectionReason::InvalidTarget);
        assert!(refusal.detail.starts_with("right: "), "{}", refusal.detail);
        assert_eq!(left.serverary_joints(), Some(so101_joints(0.5).as_slice()));
        assert_eq!(
            right.serverary_joints(),
            Some(so101_joints(-0.5).as_slice())
        );
        assert_eq!(left.last_finished(), Some(&left_previous));
        assert_eq!(right.last_finished(), Some(&right_previous));
        assert!(left.next_job().is_none() && right.next_job().is_none());

        let accepted = admit_group(
            BTreeMap::from([("left", &mut left), ("right", &mut right)]),
            "joint limits",
            moves(0.8),
            now,
        )
        .unwrap();
        assert_eq!(accepted.len(), 2);
    }
}
