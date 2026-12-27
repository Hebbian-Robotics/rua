use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use crate::action_step::{PreparedControlGroupAction, PreparedMovement};
use crate::control_group::{
    ControlGroupCore, GripperTarget, MotionScope, MoveDecision, Now, ReachGoal, Rejection,
    ShortOfTarget, SynchronizedMoveMembership,
};
use crate::control_group_requests::{
    CommandReply, GroupRequest, SingleControlGroupRequest, loop_not_running,
};
use hebbian_contracts::{Command, ControlGroupRecord, RejectionReason, TraceContext};

// INVARIANT: The control loop owns ControlGroupCore mutation and applies requests from the inbox.
pub(super) fn apply_control_group_request(
    request: SingleControlGroupRequest,
    control_group: &mut ControlGroupCore,
) {
    match request {
        SingleControlGroupRequest::ControlHandoffReadiness { reply } => {
            let _ = reply.send(control_group.ready_for_control_handoff());
        }
        SingleControlGroupRequest::CancelCommand { command_id, reply } => {
            control_group.cancel_command(&command_id, Now::current());
            let _ = reply.send(Ok(()));
        }
        SingleControlGroupRequest::Submit {
            command,
            fencing_token,
            trace_context,
            now,
            reply,
        } => {
            let fenced_motion = match command.as_ref() {
                Command::Stop | Command::Disable | Command::Shutdown => {
                    control_group.highest_fencing_token =
                        control_group.highest_fencing_token.max(fencing_token);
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
            if fenced_motion && let Err(refusal) = check_fencing_token(control_group, fencing_token)
            {
                reply.send(Err(refusal));
                return;
            }
            control_group.set_trace_context(trace_context);
            let answer = control_group.submit(*command, now);
            control_group.set_trace_context(None);
            if fenced_motion && answer.is_ok() {
                control_group.highest_fencing_token = fencing_token;
            }
            reply.send(answer);
        }
    }
}

type GroupReply = CommandReply<Result<Vec<ControlGroupRecord>, Rejection>>;

struct ClearanceWork {
    actions: Vec<PreparedControlGroupAction>,
    fencing_tokens: BTreeMap<String, u64>,
    members: Vec<ClearanceMember>,
    trace_context: Option<TraceContext>,
    reply: GroupReply,
}

pub(super) struct GroupClearanceWorker {
    work: std::sync::mpsc::SyncSender<ClearanceWork>,
    checked: Receiver<(ClearanceWork, Result<(), Rejection>)>,
    pending_control_groups: Option<Vec<String>>,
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
            pending_control_groups: None,
        }
    }

    pub(super) fn apply(
        &mut self,
        request: GroupRequest,
        mut cores: BTreeMap<&str, &mut ControlGroupCore>,
    ) {
        let GroupRequest::ActionStep {
            actions,
            fencing_tokens,
            trace_context,
            now,
            reply,
        } = request;
        if actions.len() <= 1 {
            if let Some(action) = actions.first() {
                self.invalidate(Some(action.control_group()));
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
        if self.pending_control_groups.is_some() {
            reply.send(Err(crate::control_group::rejection(
                RejectionReason::ControlGroupBusy,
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
        let pending_control_groups = actions
            .iter()
            .map(|action| action.control_group().to_owned())
            .collect();
        match self.work.try_send(ClearanceWork {
            actions,
            fencing_tokens,
            members,
            trace_context,
            reply,
        }) {
            Ok(()) => self.pending_control_groups = Some(pending_control_groups),
            Err(
                std::sync::mpsc::TrySendError::Full(work)
                | std::sync::mpsc::TrySendError::Disconnected(work),
            ) => work.reply.send(Err(loop_not_running())),
        }
    }

    pub(super) fn pending_for(&self, control_group: &str) -> bool {
        self.pending_control_groups
            .as_ref()
            .is_some_and(|control_groups| {
                control_groups.iter().any(|member| member == control_group)
            })
    }

    // INVARIANT: A later command can overtake a check on the worker.
    pub(super) fn invalidate(&mut self, control_group: Option<&str>) {
        if let Some(control_groups) = &mut self.pending_control_groups
            && control_group.is_none_or(|control_group| {
                control_groups.iter().any(|member| member == control_group)
            })
        {
            control_groups.clear();
        }
    }

    pub(super) fn finish<'a>(
        &mut self,
        cores: impl FnOnce() -> BTreeMap<&'a str, &'a mut ControlGroupCore>,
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
        cores: impl FnOnce() -> BTreeMap<&'a str, &'a mut ControlGroupCore>,
    ) {
        let valid = self
            .pending_control_groups
            .take()
            .is_some_and(|control_groups| !control_groups.is_empty());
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
            Err(crate::control_group::rejection(
                RejectionReason::ControlGroupBusy,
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

struct AdmittedControlGroupAction<'control_group> {
    control_group: String,
    core: &'control_group mut ControlGroupCore,
    fencing_token: u64,
    movement: Option<AdmittedMovement>,
    gripper: Option<GripperTarget>,
}

fn check_fencing_token(core: &ControlGroupCore, fencing_token: u64) -> Result<(), Rejection> {
    if fencing_token < core.highest_fencing_token {
        return Err(crate::control_group::rejection(
            RejectionReason::ControlGroupBusy,
            "Motion was superseded by an earlier controller fence",
        ));
    }
    Ok(())
}

// INVARIANT: Decide the whole control group action without changing records, targets or events.
fn prepare_control_group_action(
    core: &mut ControlGroupCore,
    action: PreparedControlGroupAction,
    fencing_token: u64,
    motion_scope: MotionScope,
) -> Result<AdmittedControlGroupAction<'_>, Rejection> {
    check_fencing_token(core, fencing_token)?;
    let (control_group, movement, gripper) = action.into_parts();
    let movement = movement
        .map(|movement| -> Result<_, Rejection> {
            Ok(match movement {
                PreparedMovement::Hold { joint_speed } => {
                    if !matches!(motion_scope, MotionScope::Grouped) || gripper.is_none() {
                        return Err(invalid_step(
                            "A synchronized hold needs a grouped gripper target".into(),
                        ));
                    }
                    AdmittedMovement::Trajectory {
                        label: "hold".into(),
                        decision: core.prepare_group_hold(joint_speed)?,
                        short: ShortOfTarget::default(),
                    }
                }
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
    Ok(AdmittedControlGroupAction {
        control_group,
        core,
        fencing_token,
        movement,
        gripper,
    })
}

struct ClearanceMember {
    control_group: String,
    geometry: crate::self_collision::CollisionParticipant,
    start: Vec<f64>,
    end: Vec<f64>,
    independent_jaw: bool,
}

fn clearance_members(
    actions: &[AdmittedControlGroupAction<'_>],
) -> anyhow::Result<Vec<ClearanceMember>> {
    let mut members = Vec::with_capacity(actions.len());
    for action in actions {
        let core = &*action.core;
        let geometry = core.group_collision.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "Control group {} needs a base pose and collision geometry for grouped motion",
                action.control_group
            )
        })?;
        anyhow::ensure!(
            !core.gripper_command_pending(),
            "Wait for the gripper on {} before starting grouped motion",
            action.control_group
        );
        let (initial, target) = match &action.movement {
            Some(AdmittedMovement::Trajectory { decision, .. }) => {
                let corners = &decision.plan.segments[0].corners;
                (corners[0].as_slice(), corners[1].as_slice())
            }
            Some(AdmittedMovement::PolicyPose { .. }) => {
                anyhow::bail!(
                    "Grouped clearance cannot check policy motion on {}",
                    action.control_group
                );
            }
            None => anyhow::bail!(
                "Control group {} needs a synchronized hold for grouped gripper motion",
                action.control_group
            ),
        };
        let has_jaw = geometry.has_gripper(initial.len());
        anyhow::ensure!(
            action.gripper.is_none() || has_jaw,
            "Control group {} needs jaw collision geometry for grouped gripper motion",
            action.control_group
        );
        anyhow::ensure!(
            !has_jaw || geometry.gripper_angle.is_some_and(f64::is_finite),
            "Arm {} needs jaw feedback for grouped motion",
            action.control_group
        );
        let target_jaw = action
            .gripper
            .map(|target| target.angle.radians())
            .or(geometry.gripper_angle);
        let initial = geometry.joints_with_gripper(initial, geometry.gripper_angle);
        let target = geometry.joints_with_gripper(target, target_jaw);
        members.push(ClearanceMember {
            control_group: action.control_group.clone(),
            geometry: geometry.clone(),
            start: initial,
            end: target,
            independent_jaw: has_jaw,
        });
    }
    Ok(members)
}

fn append_stationary_siblings(
    members: &mut Vec<ClearanceMember>,
    nonparticipants: &BTreeMap<&str, &mut ControlGroupCore>,
    now: Now,
) {
    for (&control_group, core) in nonparticipants {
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
            control_group: control_group.to_owned(),
            geometry: geometry.clone(),
            start: joints.clone(),
            end: joints,
            independent_jaw: false,
        });
    }
}

fn check_group_clearance(
    members: &[ClearanceMember],
    participant_count: usize,
) -> anyhow::Result<()> {
    use crate::self_collision::INTER_GROUP_PENETRATION_METERS;
    use hebbian_robot_geometry::self_collision::{SweptBody, grouped_clearance};

    let bodies = members
        .iter()
        .map(|member| SweptBody {
            start: member.geometry.body(&member.start),
            end: &member.end,
            independent_jaw: member.independent_jaw,
            surface_floor: member.geometry.guard.surface_floor,
        })
        .collect::<Vec<_>>();
    if let Some(hit) =
        grouped_clearance(&bodies, participant_count, INTER_GROUP_PENETRATION_METERS)?
    {
        let [first, second] = hit.bodies;
        let [first_link, second_link] = hit.links;
        let stationary = if second >= participant_count {
            "stationary "
        } else {
            ""
        };
        anyhow::bail!(
            "Grouped motion cannot verify allowed penetration between {}:{first_link} and {stationary}{}:{second_link}",
            members[first].control_group,
            members[second].control_group
        );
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
    cores: &mut BTreeMap<&str, &'a mut ControlGroupCore>,
    actions: Vec<PreparedControlGroupAction>,
    fencing_tokens: &BTreeMap<String, u64>,
) -> Result<Vec<AdmittedControlGroupAction<'a>>, Rejection> {
    if actions.is_empty() {
        return Err(invalid_step(
            "An action step needs at least one control group".into(),
        ));
    }
    let mut names = actions
        .iter()
        .map(PreparedControlGroupAction::control_group)
        .collect::<Vec<_>>();
    names.sort_unstable();
    if let Some([duplicate, _]) = names.windows(2).find(|pair| pair[0] == pair[1]) {
        return Err(invalid_step(format!(
            "Control group {duplicate} appears twice"
        )));
    }
    if fencing_tokens.len() != actions.len() {
        return Err(invalid_step(
            "An action step needs one fencing token per control group".into(),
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
            let core = cores.remove(action.control_group()).ok_or_else(|| {
                invalid_step(format!("No control group {}", action.control_group()))
            })?;
            let control_group = action.control_group().to_owned();
            let fencing_token = *fencing_tokens.get(&control_group).ok_or_else(|| {
                invalid_step(format!(
                    "No fencing token for control group {control_group}"
                ))
            })?;
            prepare_control_group_action(core, action, fencing_token, scope).map_err(|refused| {
                Rejection {
                    reason: refused.reason,
                    detail: format!("{control_group}: {}", refused.detail),
                }
            })
        })
        .collect::<Result<Vec<_>, Rejection>>()?;
    Ok(actions)
}

fn admit_action_step(
    mut cores: BTreeMap<&str, &mut ControlGroupCore>,
    actions: Vec<PreparedControlGroupAction>,
    fencing_tokens: &BTreeMap<String, u64>,
    now: Now,
    trace_context: Option<&TraceContext>,
    checked: Option<&[ClearanceMember]>,
) -> Result<Vec<ControlGroupRecord>, Rejection> {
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
        id: crate::control_group::new_identifier().into(),
        control_groups: actions
            .iter()
            .map(|action| action.control_group.clone())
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
    cores: &BTreeMap<&str, &mut ControlGroupCore>,
    now: Now,
) -> Result<(), Rejection> {
    // WHY: Allow one nominal 12-bit encoder tick without accepting a stale or moving sibling.
    const MAX_SIBLING_JOINT_DRIFT: f64 = std::f64::consts::TAU / 4096.0;
    for sibling in checked {
        let still_matches = cores
            .get(sibling.control_group.as_str())
            .is_some_and(|core| {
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
                        .all(|(current, checked)| {
                            (current - checked).abs() <= MAX_SIBLING_JOINT_DRIFT
                        })
            });
        if !still_matches {
            return Err(invalid_step(format!(
                "Stationary control group {} moved or lost feedback during clearance preparation",
                sibling.control_group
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
                before.control_group == current.control_group
                    && before.independent_jaw == current.independent_jaw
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

impl AdmittedControlGroupAction<'_> {
    fn commit(
        self,
        group: Option<&SynchronizedMoveMembership>,
        now: Now,
        trace_context: Option<&TraceContext>,
        records: &mut Vec<ControlGroupRecord>,
    ) {
        let Self {
            control_group,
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
                    if has_waypoint_jaw || group.is_some() {
                        jaw_motion_owner = Some(record.command_id.clone());
                    }
                    record
                }
                AdmittedMovement::PolicyPose { label, goal } => core.apply_reach(&label, goal, now),
            };
            records.push(ControlGroupRecord {
                control_group: control_group.clone(),
                record,
            });
        }
        if let Some(target) = gripper {
            records.push(ControlGroupRecord {
                control_group,
                record: core.apply_gripper(target, jaw_motion_owner, now),
            });
        }
        core.set_trace_context(None);
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
pub(crate) fn apply_single_request(
    request: crate::control_group_requests::ControlGroupRequest,
    control_group: &mut ControlGroupCore,
) {
    let crate::control_group_requests::ControlGroupRequest::Single(request) = request else {
        panic!("Expected a single-group request");
    };
    apply_control_group_request(request, control_group);
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;

    use crate::control_group::Limits;
    use crate::control_group_requests::control_group_channel;
    use hebbian_contracts::{CommandRecord, ControlGroupMove, CornerPlan, Segment};

    fn admit_test_action_step(
        cores: BTreeMap<&str, &mut ControlGroupCore>,
        actions: Vec<PreparedControlGroupAction>,
        now: Now,
    ) -> Result<Vec<ControlGroupRecord>, Rejection> {
        let fencing_tokens = actions
            .iter()
            .map(|action| (action.control_group().to_owned(), 0))
            .collect();
        admit_fenced_test_step(cores, actions, fencing_tokens, now)
    }

    fn admit_fenced_test_step(
        mut cores: BTreeMap<&str, &mut ControlGroupCore>,
        actions: Vec<PreparedControlGroupAction>,
        fencing_tokens: BTreeMap<String, u64>,
        now: Now,
    ) -> Result<Vec<ControlGroupRecord>, Rejection> {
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
        if worker.pending_control_groups.is_some() {
            let (work, result) = worker
                .checked
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            worker.commit(work, result, || cores);
        }
        answer.recv().unwrap()
    }

    fn admit_group(
        cores: BTreeMap<&str, &mut ControlGroupCore>,
        label: &str,
        moves: Vec<ControlGroupMove>,
        now: Now,
    ) -> Result<Vec<CommandRecord>, Rejection> {
        admit_test_action_step(
            cores,
            moves
                .into_iter()
                .map(|part| PreparedControlGroupAction::from_group_move(label, part))
                .collect(),
            now,
        )
        .map(|records| records.into_iter().map(|record| record.record).collect())
    }

    fn core() -> ControlGroupCore {
        ControlGroupCore::new(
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
                jaw_closing_axis: Some(hebbian_contracts::JawClosingAxis::X),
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

    fn holding_core() -> ControlGroupCore {
        let mut core = core();
        core.enabled(&[0.0, 0.0], None, Now::current());
        core
    }

    fn part(control_group: &str, target: [f64; 2]) -> ControlGroupMove {
        ControlGroupMove {
            control_group: control_group.to_owned(),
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
        let (handle, inbox) = control_group_channel();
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
        let (handle, inbox) = control_group_channel();
        let answer = handle.submit_unawaited(Command::Disable, 0, None).unwrap();
        let mut owned = core();
        apply_single_request(inbox.next().unwrap(), &mut owned);
        let refused = answer.recv().unwrap().unwrap_err();
        assert_eq!(refused.reason, RejectionReason::NotEnabled);
    }

    #[test]
    fn a_reader_is_refused_not_stranded_when_the_loop_is_gone() {
        let (handle, inbox) = control_group_channel();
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
        let (handle, inbox) = control_group_channel();
        let first = handle.submit_unawaited(Command::Enable, 0, None).unwrap();
        let second = handle.submit_unawaited(Command::Enable, 0, None).unwrap();
        let mut owned = core();
        while let Some(request) = inbox.next() {
            apply_single_request(request, &mut owned);
        }
        assert!(first.recv().unwrap().is_ok());
        assert_eq!(
            second.recv().unwrap().unwrap_err().reason,
            RejectionReason::ControlGroupBusy,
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
            "the control group that could take its part was left alone"
        );
    }

    #[test]
    fn a_group_is_refused_when_either_arm_lacks_collision_geometry() {
        use crate::self_collision::CollisionParticipant;
        use nalgebra::Isometry3;

        for (left_geometry, right_geometry, missing_control_group) in [
            (true, true, None),
            (false, true, Some("left")),
            (true, false, Some("right")),
        ] {
            let mut left = holding_core();
            let mut right = holding_core();
            if left_geometry {
                left.group_collision = Some(CollisionParticipant {
                    guard: synthetic_sibling_guard(),
                    base: Isometry3::identity(),
                    gripper_angle: None,
                });
            }
            if right_geometry {
                right.group_collision = Some(CollisionParticipant {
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
            if let Some(missing_control_group) = missing_control_group {
                let refusal = outcome.unwrap_err();
                assert!(
                    refusal.detail.contains(&format!(
                        "Control group {missing_control_group} needs a base pose and collision geometry"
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
    fn clearance_catches_jaws_crossing_only_at_different_progress() {
        let guard = synthetic_sibling_guard();
        let jaw = |name: &str, offset| ClearanceMember {
            control_group: name.into(),
            geometry: crate::self_collision::CollisionParticipant {
                guard: guard.clone(),
                base: nalgebra::Isometry3::translation(0.0, offset, 0.0),
                gripper_angle: Some(-1.0),
            },
            start: vec![0.0, -1.0],
            end: vec![0.0, 1.0],
            independent_jaw: true,
        };
        // WHY: Equal jaw angles always keep the tips 30 cm apart. At +π/6
        // and -π/6 the tips meet midway between the mounts.
        let mut members = [jaw("left", 0.0), jaw("right", 0.3)];
        assert!(check_group_clearance(&members, 2).is_err());
        for member in &mut members {
            member.independent_jaw = false;
        }
        check_group_clearance(&members, 2).unwrap();
    }

    #[test]
    fn group_admission_considers_a_measured_stationary_nonparticipant() {
        use crate::self_collision::CollisionParticipant;
        use hebbian_robot_geometry::self_collision::CollisionWorkspace;
        use nalgebra::Isometry3;

        let guard = synthetic_sibling_guard();
        let model = |base| CollisionParticipant {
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
                            crate::self_collision::INTER_GROUP_PENETRATION_METERS,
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
        use crate::self_collision::CollisionParticipant;
        use nalgebra::Isometry3;

        let guard = synthetic_sibling_guard();
        for delta in [Some(0.001), Some(0.1), None] {
            let mut left = holding_core();
            let mut right = holding_core();
            let mut sibling = core();
            // WHY: Keep the checked geometry clear to isolate snapshot revalidation.
            for (control_group, x) in [(&mut left, 0.0), (&mut right, 2.0), (&mut sibling, 4.0)] {
                control_group.group_collision = Some(CollisionParticipant {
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
                        .map(|part| {
                            PreparedControlGroupAction::from_group_move("changing sibling", part)
                        })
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
                        .contains("Stationary control group sibling")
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

    fn so101_member(
        guard: std::sync::Arc<crate::self_collision::SelfCollisionGuard>,
        direction: f64,
        start: f64,
        jaw: f64,
    ) -> ControlGroupCore {
        let mut control_group = ControlGroupCore::new(
            Limits {
                live_timeout: std::time::Duration::from_millis(500),
                joint_bounds: hebbian_robot_geometry::joint_limits::JointRecoveryLimits::new(
                    &[-1.5; 5], &[1.5; 5], 0.035,
                )
                .unwrap(),
                gripper: Some((0.0, 1.5)),
                pose_goals: Some(crate::control_group::PoseGoalSettings {
                    position_tolerance_meters: 0.01,
                    orientation_tolerance_radians: 0.1,
                }),
                jaw_closing_axis: Some(hebbian_contracts::JawClosingAxis::X),
                default_joint_speed: 1.0,
                max_joint_speed: 2.0,
                trajectory_limits: hebbian_contracts::TrajectoryLimits {
                    acceleration_limit: 20.0,
                    jerk_limit: 200.0,
                },
            },
            |_| {},
        );
        control_group.group_collision = Some(crate::self_collision::CollisionParticipant {
            guard,
            base: nalgebra::Isometry3::translation(0.0, direction * 0.190_574_745, 0.0),
            gripper_angle: Some(jaw),
        });
        let now = Now::current();
        let joints = so101_joints(direction * start);
        control_group.observe(now, &joints, None, None);
        control_group.enabled(&joints, None, now);
        control_group
    }

    fn so101_group_move(name: &str, direction: f64, start: f64, target: f64) -> ControlGroupMove {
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
            let mut left = so101_member(guard.clone(), 1.0, start, jaw);
            let mut right = so101_member(guard.clone(), -1.0, start, jaw);
            let cores = BTreeMap::from([("left", &mut left), ("right", &mut right)]);
            let actions: Vec<_> = [
                so101_group_move("right", -1.0, start, target),
                so101_group_move("left", 1.0, start, target),
            ]
            .into_iter()
            .map(|movement| PreparedControlGroupAction::from_group_move("crossing", movement))
            .collect();
            let outcome = admit_test_action_step(cores, actions, Now::current());
            if accepted {
                let records = outcome.unwrap();
                assert_eq!(records.len(), 2);
                assert_eq!(records[0].control_group, "right");
                assert_eq!(records[1].control_group, "left");
                assert_eq!(
                    records[0].record.synchronized_move_id(),
                    records[1].record.synchronized_move_id()
                );
                assert!(records[0].record.synchronized_move_id().is_some());
            } else {
                assert!(outcome.unwrap_err().detail.contains("allowed penetration"));
            }
            assert_eq!(left.next_job().is_some(), accepted);
            assert_eq!(right.next_job().is_some(), accepted);
        }
    }

    #[test]
    fn synchronized_jaws_are_owned_by_their_moving_or_holding_arm() {
        let guard = so101_collision_guard();
        let mut left = so101_member(guard.clone(), 1.0, 0.5, 0.0);
        let mut right = so101_member(guard, -1.0, 0.5, 0.0);
        let movement = so101_group_move("left", 1.0, 0.5, 0.6);
        let hold = PreparedMovement::Hold {
            joint_speed: movement.joint_speed,
        };
        let (_, trajectory, _) =
            PreparedControlGroupAction::from_group_move("move", movement).into_parts();
        let paired = |name: &str, motion| {
            PreparedControlGroupAction::movement(
                name.into(),
                motion,
                Some(crate::action_step::PreparedGripper {
                    angle: hebbian_contracts::JawAngle::try_from(0.2).unwrap(),
                    joint_speed: None,
                }),
            )
        };
        let now = Now::current();
        let records = admit_test_action_step(
            BTreeMap::from([("left", &mut left), ("right", &mut right)]),
            vec![paired("left", trajectory.unwrap()), paired("right", hold)],
            now,
        )
        .unwrap();
        assert_eq!(records.len(), 4);
        assert_eq!(
            records[2].record.destination_joints().unwrap(),
            so101_joints(-0.5)
        );
        assert_eq!(
            records[0].record.synchronized_move_id(),
            records[2].record.synchronized_move_id()
        );
        for (core, pair) in [&mut left, &mut right]
            .into_iter()
            .zip(records.as_chunks::<2>().0)
        {
            let hebbian_contracts::RecordedCommand::Gripper {
                stream_command_id, ..
            } = &pair[1].record.command
            else {
                panic!("expected a jaw receipt");
            };
            assert_eq!(stream_command_id.as_ref(), Some(&pair[0].record.command_id));
            assert!(
                core.check_gripper_target(
                    hebbian_contracts::JawAngle::try_from(0.9).unwrap(),
                    None
                )
                .is_err()
            );
        }
        left.cancel_command(&records[0].record.command_id, now);
        right.cancel_command(&records[3].record.command_id, now);
        for core in [&mut left, &mut right] {
            assert!(core.next_job().is_none());
            assert!(!core.gripper_command_pending());
        }
    }

    #[test]
    fn grouped_admission_refuses_a_path_when_the_checked_jaw_pose_changes() {
        let guard = so101_collision_guard();
        let mut left = so101_member(guard.clone(), 1.0, 0.5, 0.0);
        let mut right = so101_member(guard, -1.0, 0.5, 0.0);
        let actions: Vec<_> = [
            so101_group_move("left", 1.0, 0.5, 0.8),
            so101_group_move("right", -1.0, 0.5, 0.8),
        ]
        .into_iter()
        .map(|movement| PreparedControlGroupAction::from_group_move("together", movement))
        .collect();
        let (reply, answer) = channel();
        let mut worker = GroupClearanceWorker::new();
        worker.apply(
            GroupRequest::ActionStep {
                fencing_tokens: actions
                    .iter()
                    .map(|action| (action.control_group().to_owned(), 0))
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
    fn a_refused_jaw_target_leaves_its_paired_movement_unstarted() {
        let mut core = holding_core();
        let movement = PreparedControlGroupAction::from_group_move("move", part("arm", [0.1, 0.0]));
        let (_, motion, _) = movement.clone().into_parts();
        let paired = PreparedControlGroupAction::movement(
            "arm".into(),
            motion.unwrap(),
            Some(crate::action_step::PreparedGripper {
                angle: hebbian_contracts::JawAngle::try_from(0.2).unwrap(),
                joint_speed: None,
            }),
        );
        let admit = |core: &mut ControlGroupCore, action| {
            admit_fenced_test_step(
                BTreeMap::from([("arm", core)]),
                vec![action],
                BTreeMap::from([("arm".into(), 1)]),
                Now::current(),
            )
        };
        assert!(
            admit(&mut core, paired)
                .unwrap_err()
                .detail
                .contains("no gripper")
        );
        assert!(core.next_job().is_none());
        assert_eq!(core.highest_fencing_token, 0);
        assert_eq!(admit(&mut core, movement).unwrap().len(), 1);
    }

    #[test]
    fn grouped_motion_refuses_unowned_jaw_or_policy_motion_before_either_arm_starts() {
        let guard = so101_collision_guard();
        for (right_action, reason) in [
            (
                PreparedControlGroupAction::movement(
                    "right".into(),
                    PreparedMovement::PolicyPose {
                        label: "move_to_pose".into(),
                        position: [0.2, 0.0, 0.2],
                        orientation: hebbian_contracts::PoseOrientation::Quaternion {
                            quaternion: [0.0, 0.0, 0.0, 1.0],
                        },
                    },
                    None,
                ),
                "cannot check policy motion",
            ),
            (
                PreparedControlGroupAction::gripper(
                    "right".into(),
                    crate::action_step::PreparedGripper {
                        angle: hebbian_contracts::JawAngle::try_from(0.2).unwrap(),
                        joint_speed: None,
                    },
                ),
                "needs a synchronized hold",
            ),
        ] {
            let mut left = so101_member(guard.clone(), 1.0, 0.5, 0.0);
            let mut right = so101_member(guard.clone(), -1.0, 0.5, 0.0);
            let cores = BTreeMap::from([("left", &mut left), ("right", &mut right)]);
            let movement = so101_group_move("left", 1.0, 0.5, 0.8);
            let left_action =
                PreparedControlGroupAction::from_group_move("move_to_joints", movement);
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
        assert!(detail(vec![]).contains("at least one control group"));
        assert_eq!(
            detail(vec![part("only", [0.1, 0.0]), part("only", [0.1, 0.0])]),
            "Control group only appears twice"
        );
        assert_eq!(
            detail(vec![part("gone", [0.1, 0.0])]),
            "No control group gone"
        );
    }

    fn accept_stop_fence(core: &mut ControlGroupCore, token: u64) -> CommandRecord {
        let (handle, inbox) = control_group_channel();
        let stop = handle.submit_unawaited(Command::Stop, token, None).unwrap();
        apply_single_request(inbox.next().unwrap(), core);
        stop.recv().unwrap().unwrap()
    }

    #[test]
    fn stop_fences_a_delayed_direct_motion_submission() {
        let mut core = holding_core();
        let stop = accept_stop_fence(&mut core, 2);
        let (handle, inbox) = control_group_channel();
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
            RejectionReason::ControlGroupBusy
        );
        assert_eq!(core.last_finished(), Some(&stop));
        assert!(core.next_job().is_none());
    }

    #[test]
    fn stop_fences_a_delayed_single_arm_step() {
        let mut core = holding_core();
        let now = Now::current();
        let stop = accept_stop_fence(&mut core, 2);
        let action = PreparedControlGroupAction::from_group_move("move", part("arm", [0.1, 0.0]));
        let refused = admit_fenced_test_step(
            BTreeMap::from([("arm", &mut core)]),
            vec![action.clone()],
            BTreeMap::from([("arm".into(), 1)]),
            now,
        )
        .unwrap_err();
        assert_eq!(refused.reason, RejectionReason::ControlGroupBusy);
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
        let (handle, inbox) = control_group_channel();
        let disable = handle.submit_unawaited(Command::Disable, 2, None).unwrap();
        apply_single_request(inbox.next().unwrap(), &mut core);
        let release = disable.recv().unwrap().unwrap();

        let refused = admit_fenced_test_step(
            BTreeMap::from([("arm", &mut core)]),
            vec![PreparedControlGroupAction::from_group_move(
                "move",
                part("arm", [0.1, 0.0]),
            )],
            BTreeMap::from([("arm".into(), 1)]),
            Now::current(),
        )
        .unwrap_err();
        assert_eq!(refused.reason, RejectionReason::ControlGroupBusy);
        assert!(
            matches!(core.next_job(), Some(crate::control_group::ControlGroupTask::Release { command_id }) if command_id == release.command_id)
        );
    }

    #[test]
    fn stop_fences_all_control_groups_of_a_delayed_group_step() {
        let guard = so101_collision_guard();
        let mut left = so101_member(guard.clone(), 1.0, 0.5, 0.0);
        let mut right = so101_member(guard, -1.0, 0.5, 0.0);
        let stop = accept_stop_fence(&mut right, 2);
        let actions = [
            so101_group_move("left", 1.0, 0.5, 0.8),
            so101_group_move("right", -1.0, 0.5, 0.8),
        ]
        .into_iter()
        .map(|movement| PreparedControlGroupAction::from_group_move("group", movement))
        .collect::<Vec<_>>();
        let refused = admit_fenced_test_step(
            BTreeMap::from([("left", &mut left), ("right", &mut right)]),
            actions.clone(),
            BTreeMap::from([("left".into(), 1), ("right".into(), 1)]),
            Now::current(),
        )
        .unwrap_err();
        assert_eq!(refused.reason, RejectionReason::ControlGroupBusy);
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
    fn an_out_of_bounds_group_preserves_both_control_groups_and_their_previous_records() {
        let guard = so101_collision_guard();
        let mut left = so101_member(guard.clone(), 1.0, 0.5, 0.0);
        let mut right = so101_member(guard, -1.0, 0.5, 0.0);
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
        assert_eq!(
            left.poses().map(|poses| poses.hold.as_slice()),
            Some(so101_joints(0.5).as_slice())
        );
        assert_eq!(
            right.poses().map(|poses| poses.hold.as_slice()),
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
