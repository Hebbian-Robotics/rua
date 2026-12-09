// INVARIANT: Only the control loop mutates ArmCore. Readers send requests through per-arm channels; each cycle drains a bounded number without waiting on readers.

use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use crate::action_step::{PreparedArmAction, PreparedMovement};
use crate::arm::{
    ArmCore, GripperTarget, GroupMembership, MotionScope, MoveDecision, Now, ReachGoal, Rejection,
    ShortOfTarget,
};
use crate::sync::LockUnpoisoned;
#[cfg(test)]
#[cfg(feature = "host")]
use hebbian_contracts::ArmMove;
use hebbian_contracts::{ArmRecord, Command, CommandRecord, RejectionReason, TraceContext};

// CONSTRAINT: Bound per-arm admissions per cycle so a request flood cannot stretch the control deadline.
pub(crate) const MAXIMUM_REQUESTS_PER_CYCLE: usize = 64;

pub(crate) enum CommandReply<T> {
    Blocking(Sender<T>),
    #[cfg(feature = "host")]
    Async(tokio::sync::oneshot::Sender<T>),
}

impl<T> CommandReply<T> {
    pub(crate) fn send(self, value: T) {
        match self {
            Self::Blocking(sender) => {
                let _ = sender.send(value);
            }
            #[cfg(feature = "host")]
            Self::Async(sender) => {
                let _ = sender.send(value);
            }
        }
    }
}

pub(crate) enum ArmRequest {
    Single(SingleArmRequest),
    Group(GroupRequest),
}

pub(crate) enum SingleArmRequest {
    ControlHandoffReadiness {
        reply: Sender<Result<bool, Rejection>>,
    },
    CancelCommand {
        command_id: hebbian_contracts::CommandId,
        reply: Sender<Result<(), Rejection>>,
    },
    Submit {
        command: Box<Command>,
        trace_context: Option<TraceContext>,
        now: Now,
        reply: CommandReply<Result<CommandRecord, Rejection>>,
    },
}

pub(crate) enum GroupRequest {
    ActionStep {
        actions: Vec<PreparedArmAction>,
        trace_context: Option<TraceContext>,
        now: Now,
        reply: CommandReply<Result<Vec<ArmRecord>, Rejection>>,
    },
}

#[derive(Clone)]
pub(crate) struct ArmHandle {
    requests: Sender<ArmRequest>,
    available: Arc<Mutex<bool>>,
}

pub(crate) struct ArmInbox {
    requests: Receiver<ArmRequest>,
    available: Arc<Mutex<bool>>,
}

#[must_use]
pub(crate) fn arm_channel() -> (ArmHandle, ArmInbox) {
    let (requests, received) = channel();
    let available = Arc::new(Mutex::new(true));
    (
        ArmHandle {
            requests,
            available: Arc::clone(&available),
        },
        ArmInbox {
            requests: received,
            available,
        },
    )
}

pub(crate) fn loop_not_running() -> Rejection {
    Rejection {
        reason: RejectionReason::NotEnabled,
        detail: "The control loop is not running".into(),
    }
}

impl ArmHandle {
    fn enqueue(&self, request: ArmRequest) -> Result<(), Rejection> {
        let available = self.available.lock_unpoisoned();
        if !*available {
            return Err(loop_not_running());
        }
        self.requests.send(request).map_err(|_| loop_not_running())
    }

    pub(crate) fn control_handoff_readiness(
        &self,
    ) -> Result<Receiver<Result<bool, Rejection>>, Rejection> {
        let (reply, answer) = channel();
        self.enqueue(ArmRequest::Single(
            SingleArmRequest::ControlHandoffReadiness { reply },
        ))?;
        Ok(answer)
    }

    pub(crate) fn cancel_command(
        &self,
        command_id: hebbian_contracts::CommandId,
    ) -> Result<Receiver<Result<(), Rejection>>, Rejection> {
        let (reply, answer) = channel();
        self.enqueue(ArmRequest::Single(SingleArmRequest::CancelCommand {
            command_id,
            reply,
        }))?;
        Ok(answer)
    }

    pub(crate) fn submit_unawaited(
        &self,
        command: Command,
        trace_context: Option<TraceContext>,
    ) -> Result<Receiver<Result<CommandRecord, Rejection>>, Rejection> {
        let (reply, answer) = channel();
        self.enqueue(ArmRequest::Single(SingleArmRequest::Submit {
            command: Box::new(command),
            trace_context,
            now: Now::current(),
            reply: CommandReply::Blocking(reply),
        }))?;
        Ok(answer)
    }

    #[cfg(feature = "host")]
    pub(crate) fn submit_async(
        &self,
        command: Command,
        trace_context: Option<TraceContext>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<CommandRecord, Rejection>>, Rejection> {
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.enqueue(ArmRequest::Single(SingleArmRequest::Submit {
            command: Box::new(command),
            trace_context,
            now: Now::current(),
            reply: CommandReply::Async(reply),
        }))?;
        Ok(answer)
    }

    #[cfg(feature = "host")]
    pub(crate) fn action_step_async(
        &self,
        actions: Vec<PreparedArmAction>,
        trace_context: Option<TraceContext>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<Vec<ArmRecord>, Rejection>>, Rejection> {
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.enqueue(ArmRequest::Group(GroupRequest::ActionStep {
            actions,
            trace_context,
            now: Now::current(),
            reply: CommandReply::Async(reply),
        }))?;
        Ok(answer)
    }

    pub(crate) fn action_step_unawaited(
        &self,
        actions: Vec<PreparedArmAction>,
        trace_context: Option<TraceContext>,
    ) -> Result<Receiver<Result<Vec<ArmRecord>, Rejection>>, Rejection> {
        let (reply, answer) = channel();
        self.enqueue(ArmRequest::Group(GroupRequest::ActionStep {
            actions,
            trace_context,
            now: Now::current(),
            reply: CommandReply::Blocking(reply),
        }))?;
        Ok(answer)
    }
}

impl ArmInbox {
    // INVARIANT: Fence new requests before draining a disconnected controller's queue.
    pub(crate) fn set_available(&self, available: bool) {
        *self.available.lock_unpoisoned() = available;
    }

    pub(crate) fn next(&self) -> Option<ArmRequest> {
        self.requests.try_recv().ok()
    }
}

impl SingleArmRequest {
    pub(crate) fn apply(self, arm: &mut ArmCore) {
        match self {
            Self::ControlHandoffReadiness { reply } => {
                let _ = reply.send(arm.ready_for_control_handoff());
            }
            Self::CancelCommand { command_id, reply } => {
                arm.cancel_command(&command_id, Now::current());
                let _ = reply.send(Ok(()));
            }
            Self::Submit {
                command,
                trace_context,
                now,
                reply,
            } => {
                arm.set_trace_context(trace_context);
                let answer = arm.submit(*command, now);
                arm.set_trace_context(None);
                reply.send(answer);
            }
        }
    }
}

type GroupReply = CommandReply<Result<Vec<ArmRecord>, Rejection>>;

struct ClearanceWork {
    actions: Vec<PreparedArmAction>,
    members: Vec<ClearanceMember>,
    trace_context: Option<TraceContext>,
    reply: GroupReply,
}

pub(crate) struct GroupClearanceWorker {
    work: std::sync::mpsc::SyncSender<ClearanceWork>,
    checked: Receiver<(ClearanceWork, Result<(), Rejection>)>,
    pending_arms: Option<Vec<String>>,
}

impl GroupClearanceWorker {
    pub(crate) fn new() -> Self {
        let (work, queued) = std::sync::mpsc::sync_channel::<ClearanceWork>(1);
        let (finished, checked) = channel();
        std::thread::spawn(move || {
            while let Ok(work) = queued.recv() {
                let result = check_group_clearance(&work.members)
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

    pub(crate) fn apply(&mut self, request: GroupRequest, mut cores: BTreeMap<&str, &mut ArmCore>) {
        let GroupRequest::ActionStep {
            actions,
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
        let members = match prepare_action_step(&mut cores, actions.clone()).and_then(|actions| {
            clearance_members(&actions).map_err(|error| invalid_step(format!("{error:#}")))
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

    pub(crate) fn pending_for(&self, arm: &str) -> bool {
        self.pending_arms
            .as_ref()
            .is_some_and(|arms| arms.iter().any(|member| member == arm))
    }

    // INVARIANT: A later command can overtake a check on the worker.
    pub(crate) fn invalidate(&mut self, arm: Option<&str>) {
        if let Some(arms) = &mut self.pending_arms
            && arm.is_none_or(|arm| arms.iter().any(|member| member == arm))
        {
            arms.clear();
        }
    }

    pub(crate) fn finish<'a>(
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

#[cfg(test)]
#[cfg(feature = "host")]
fn admit_test_action_step(
    mut cores: BTreeMap<&str, &mut ArmCore>,
    actions: Vec<PreparedArmAction>,
    now: Now,
) -> Result<Vec<ArmRecord>, Rejection> {
    let mut worker = GroupClearanceWorker::new();
    let (reply, answer) = channel();
    worker.apply(
        GroupRequest::ActionStep {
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

#[cfg(test)]
#[cfg(feature = "host")]
pub(crate) fn admit_group(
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
    movement: Option<AdmittedMovement>,
    gripper: Option<GripperTarget>,
}

// INVARIANT: Decide the whole arm action without changing records, targets or events.
fn prepare_arm_action(
    core: &mut ArmCore,
    action: PreparedArmAction,
    motion_scope: MotionScope,
) -> Result<AdmittedArmAction<'_>, Rejection> {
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

fn check_group_clearance(members: &[ClearanceMember]) -> anyhow::Result<()> {
    use hebbian_robot_geometry::self_collision::CollisionWorkspace;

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
        if let Some(hit) = workspace.scene_collision(&bodies, INTER_ARM_PENETRATION_METERS)? {
            let [first, second] = hit.bodies;
            let [first_link, second_link] = hit.links;
            anyhow::bail!(
                "Grouped motion would exceed allowed penetration between {}:{first_link} and {}:{second_link}",
                members[first].arm,
                members[second].arm
            );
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
            prepare_arm_action(core, action, scope).map_err(|refused| Rejection {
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
    now: Now,
    trace_context: Option<&TraceContext>,
    checked: Option<&[ClearanceMember]>,
) -> Result<Vec<ArmRecord>, Rejection> {
    let actions = prepare_action_step(&mut cores, actions)?;
    let grouped = actions.len() > 1;
    if grouped {
        let members =
            clearance_members(&actions).map_err(|error| invalid_step(format!("{error:#}")))?;
        check_prepared_clearance(&members, checked)?;
    }
    let group = grouped.then(|| GroupMembership {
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
        group: Option<&GroupMembership>,
        now: Now,
        trace_context: Option<&TraceContext>,
        records: &mut Vec<ArmRecord>,
    ) {
        let Self {
            arm,
            core,
            movement,
            gripper,
        } = self;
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
pub(crate) fn apply_single_request(request: ArmRequest, arm: &mut ArmCore) {
    let ArmRequest::Single(request) = request else {
        panic!("Expected a single-arm request");
    };
    request.apply(arm);
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use portable_atomic::AtomicU64;
    use std::time::{Duration, Instant};

    use crate::arm::Limits;
    use crate::lease::{AcquireMode, GenerationTicket, Lease, LeaseAdmission, SharedInterlocks};
    use hebbian_contracts::{
        CommandOutcome, CornerPlan, LeaseHolder, LeaseRequest, OnInterruption, Segment,
    };

    fn core() -> ArmCore {
        ArmCore::new(
            Limits {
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

    fn start_test_movement(moving: &mut ArmCore) {
        let movement = part("moving", [0.5, 0.0]);
        moving
            .submit(
                Command::Move {
                    label: "move_to_joints".into(),
                    plan: movement.plan,
                    joint_speed: movement.joint_speed,
                    path_limited: None,
                    pose_limited: None,
                },
                Now::current(),
            )
            .unwrap();
        moving.next_job().unwrap();
        moving.begin_moving();
    }

    #[test]
    fn an_expired_manual_lease_allows_enable_only_after_every_arm_has_stopped() {
        let lease = Lease::new(Duration::from_secs(1));
        let request = LeaseRequest {
            holder: LeaseHolder::Manual,
            label: "viewer".into(),
            required_cameras: vec![],
            on_interruption: OnInterruption::WaitForApproval,
        };
        let mode = AcquireMode::WaitOrFail;
        let grant = lease.acquire_stopping_arms(request.clone(), mode).unwrap();
        let expired = Instant::now() + Duration::from_secs(2);
        let unleased = crate::lease::MotionClaim::Unleased;
        let (disabled_handle, disabled_inbox) = arm_channel();
        let (moving_handle, moving_inbox) = arm_channel();
        let moving_generation = Arc::new(AtomicU64::new(0));
        lease.register_arm(
            disabled_handle,
            Arc::new(AtomicU64::new(0)),
            SharedInterlocks::default(),
        );
        lease.register_arm(
            moving_handle,
            Arc::clone(&moving_generation),
            SharedInterlocks::default(),
        );
        let prepared_before_expiry = [GenerationTicket::capture(&moving_generation)];
        let mut disabled = core();
        let mut moving = holding_core();
        start_test_movement(&mut moving);
        let mut cores = BTreeMap::from([("disabled", &mut disabled), ("moving", &mut moving)]);

        assert!(lease.status(expired).is_some());
        assert!(
            moving_inbox.next().is_none(),
            "reading status may not stop motion"
        );
        lease.tick(expired);
        assert!(lease.status(expired).is_some());
        assert!(
            lease
                .admit_generation(
                    unleased,
                    || expired,
                    &[],
                    &[],
                    LeaseAdmission::Normal,
                    || ()
                )
                .is_err()
        );
        for (name, inbox) in [("disabled", &disabled_inbox), ("moving", &moving_inbox)] {
            while let Some(request) = inbox.next() {
                apply_single_request(request, cores.get_mut(name).unwrap());
            }
        }
        // WHY: The stop was accepted, but the active movement has not ended yet.
        lease.tick(expired);
        assert!(lease.status(expired).is_some());
        cores.get_mut("moving").unwrap().motion_ended(
            CommandOutcome::Stopped,
            None,
            &[0.2, 0.0],
            Now::current(),
        );
        while let Some(request) = moving_inbox.next() {
            apply_single_request(request, cores.get_mut("moving").unwrap());
        }
        lease.tick(expired);
        assert!(lease.status(expired).is_none());
        assert!(!lease.retain(Some(&grant.lease_token), expired));
        let enable = || {
            cores
                .get_mut("disabled")
                .unwrap()
                .submit(Command::Enable, Now::current())
        };
        let enabled = lease
            .admit_generation(
                unleased,
                || expired,
                &[],
                &[],
                LeaseAdmission::Normal,
                enable,
            )
            .unwrap()
            .unwrap();
        assert_eq!(enabled.label, "enable");
        let fresh = lease.acquire_stopping_arms(request, mode).unwrap();
        assert_ne!(fresh.lease_token, grant.lease_token);
        let late_plan = lease.admit_generation(
            crate::lease::MotionClaim::Token(&grant.lease_token),
            || expired,
            &[],
            &prepared_before_expiry,
            LeaseAdmission::Normal,
            || (),
        );
        assert!(matches!(late_plan, Err(error) if error.reason == RejectionReason::ArmBusy));
    }

    #[test]
    fn an_empty_inbox_returns_at_once_and_a_request_waits_for_the_loop_to_answer() {
        let (handle, inbox) = arm_channel();
        assert!(inbox.next().is_none(), "an empty inbox does not wait");

        let answer = handle.submit_unawaited(Command::Enable, None).unwrap();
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
        let answer = handle.submit_unawaited(Command::Disable, None).unwrap();
        let mut owned = core();
        apply_single_request(inbox.next().unwrap(), &mut owned);
        let refused = answer.recv().unwrap().unwrap_err();
        assert_eq!(refused.reason, RejectionReason::NotEnabled);
    }

    #[test]
    fn a_reader_is_refused_not_stranded_when_the_loop_is_gone() {
        let (handle, inbox) = arm_channel();
        let waiting = handle.submit_unawaited(Command::Enable, None).unwrap();
        drop(inbox);
        assert!(waiting.recv().is_err(), "the unanswered request is dropped");
        assert_eq!(
            handle
                .submit_unawaited(Command::Enable, None)
                .unwrap_err()
                .detail,
            "The control loop is not running"
        );
    }

    #[test]
    fn requests_are_applied_in_the_order_they_were_sent() {
        let (handle, inbox) = arm_channel();
        let first = handle.submit_unawaited(Command::Enable, None).unwrap();
        let second = handle.submit_unawaited(Command::Enable, None).unwrap();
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
        let mut left = holding_core();
        let mut right = holding_core();
        let cores = BTreeMap::from([("left", &mut left), ("right", &mut right)]);
        let refusal = admit_group(
            cores,
            "together",
            vec![part("left", [0.5, 0.0]), part("right", [0.0, 0.5])],
            Now::current(),
        )
        .unwrap_err();
        assert!(
            refusal
                .detail
                .contains("needs a base pose and collision geometry")
        );
        assert!(left.next_job().is_none() && right.next_job().is_none());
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
            let actions = [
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
        let actions = [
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
