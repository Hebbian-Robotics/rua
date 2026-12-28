use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use crate::action_step::{PreparedControlGroupAction, PreparedMovement};
use crate::control_group::{
    AdmittedPlan, ControlGroupCore, GripperTarget, MotionScope, MoveDecision, Now, ReachGoal,
    Rejection, ShortOfTarget, SynchronizedMoveMembership,
};
use crate::control_group_requests::{
    CommandReply, GroupRequest, SingleControlGroupRequest, loop_not_running,
};
use hebbian_contracts::{
    Command, CommandRecord, ControlGroupRecord, CornerPlan, JawAngle, JointSpeed, RejectionReason,
    TraceContext,
};
use hebbian_robot_geometry::self_collision::StationaryDrift;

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
type SingleReply = CommandReply<Result<CommandRecord, Rejection>>;

enum ClearancePayload {
    ActionStep {
        actions: Vec<PreparedControlGroupAction>,
        fencing_tokens: BTreeMap<String, u64>,
        grouped: bool,
        reply: GroupReply,
    },
    DirectMove {
        control_group: String,
        label: String,
        plan: CornerPlan,
        joint_speed: JointSpeed,
        short: ShortOfTarget,
        fencing_token: u64,
        reply: SingleReply,
    },
}

struct ContinuousCheck {
    plan: AdmittedPlan,
    settings: Option<(crate::config::MotionLimits, f64)>,
}

impl ContinuousCheck {
    fn for_plan(core: &ControlGroupCore, plan: AdmittedPlan) -> Option<Self> {
        plan.is_continuous().then(|| Self {
            plan,
            settings: core.continuous_settings.clone(),
        })
    }
}

struct ClearanceWork {
    continuous: Option<ContinuousCheck>,
    payload: ClearancePayload,
    participant_count: usize,
    members: Vec<ClearanceMember>,
    trace_context: Option<TraceContext>,
}

#[derive(Clone, Copy)]
struct CheckedClearance<'a> {
    drift: StationaryDrift,
    members: &'a [ClearanceMember],
    participant_count: usize,
}

pub(super) struct GroupClearanceWorker {
    work: std::sync::mpsc::SyncSender<ClearanceWork>,
    checked: Receiver<(ClearanceWork, Result<StationaryDrift, Rejection>)>,
    pending_control_groups: Option<Vec<String>>,
}

impl GroupClearanceWorker {
    pub(super) fn new() -> Self {
        let (work, queued) = std::sync::mpsc::sync_channel::<ClearanceWork>(1);
        let (finished, checked) = channel();
        std::thread::spawn(move || {
            while let Ok(work) = queued.recv() {
                let result = match &work.payload {
                    ClearancePayload::ActionStep { grouped: true, .. } => {
                        check_group_clearance(&work.members, work.participant_count)
                    }
                    ClearancePayload::ActionStep { grouped: false, .. }
                    | ClearancePayload::DirectMove { .. } => check_single_arm_clearance(
                        &work.members,
                        work.participant_count,
                        work.continuous.as_ref(),
                    ),
                }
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
            self.apply_single_action_step(
                actions,
                fencing_tokens,
                trace_context,
                now,
                reply,
                cores,
            );
            return;
        }
        if self.pending_control_groups.is_some() {
            reply.send(Err(crate::control_group::rejection(
                RejectionReason::ControlGroupBusy,
                "Another grouped clearance check is pending",
            )));
            return;
        }
        let participant_count = actions.len();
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
        self.enqueue_work(
            ClearanceWork {
                continuous: None,
                payload: ClearancePayload::ActionStep {
                    actions,
                    fencing_tokens,
                    grouped: true,
                    reply,
                },
                participant_count,
                members,
                trace_context,
            },
            pending_control_groups,
        );
    }

    fn apply_single_action_step(
        &mut self,
        actions: Vec<PreparedControlGroupAction>,
        fencing_tokens: BTreeMap<String, u64>,
        trace_context: Option<TraceContext>,
        now: Now,
        reply: GroupReply,
        mut cores: BTreeMap<&str, &mut ControlGroupCore>,
    ) {
        let admitted = match prepare_action_step(&mut cores, actions.clone(), &fencing_tokens) {
            Ok(admitted) => admitted,
            Err(error) => {
                reply.send(Err(error));
                return;
            }
        };
        let clearance = single_arm_action_clearance(&admitted[0], &cores, Now::current());
        let clearance = match clearance {
            Ok(clearance) => clearance,
            Err(refusal) => {
                reply.send(Err(refusal));
                return;
            }
        };
        let Some((participant_count, members)) = clearance else {
            let mut records = Vec::new();
            for action in admitted {
                self.invalidate(Some(&action.control_group));
                action.commit(None, now, trace_context.as_ref(), &mut records);
            }
            reply.send(Ok(records));
            return;
        };
        let continuous = admitted
            .into_iter()
            .next()
            .and_then(|action| match action.movement {
                Some(AdmittedMovement::Trajectory { decision, .. }) => {
                    ContinuousCheck::for_plan(action.core, decision.plan)
                }
                _ => None,
            });
        if self.pending_control_groups.is_some() {
            reply.send(Err(crate::control_group::rejection(
                RejectionReason::ControlGroupBusy,
                "Another clearance check is pending",
            )));
            return;
        }
        let pending_control_groups = vec![actions[0].control_group().to_owned()];
        self.enqueue_work(
            ClearanceWork {
                continuous,
                payload: ClearancePayload::ActionStep {
                    actions,
                    fencing_tokens,
                    grouped: false,
                    reply,
                },
                participant_count,
                members,
                trace_context,
            },
            pending_control_groups,
        );
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Keep the direct move submission fields and control-group cores explicit."
    )]
    pub(super) fn apply_direct_move(
        &mut self,
        control_group: String,
        command: Command,
        fencing_token: u64,
        trace_context: Option<TraceContext>,
        now: Now,
        reply: SingleReply,
        mut cores: BTreeMap<&str, &mut ControlGroupCore>,
    ) {
        let Command::Move {
            label,
            plan,
            joint_speed,
            path_limited,
            pose_limited,
        } = command
        else {
            reply.send(Err(invalid_step("Expected a direct move command".into())));
            return;
        };
        let Some(core) = cores.remove(control_group.as_str()) else {
            reply.send(Err(invalid_step(format!(
                "No control group {control_group}"
            ))));
            return;
        };
        if let Err(refusal) = check_fencing_token(core, fencing_token) {
            reply.send(Err(refusal));
            return;
        }
        let decision = match core.prepare_move(plan.clone(), joint_speed, MotionScope::Individual) {
            Ok(decision) => decision,
            Err(refusal) => {
                reply.send(Err(refusal));
                return;
            }
        };
        let short = ShortOfTarget {
            path_limited,
            pose_limited,
        };
        let clearance = single_arm_plan_clearance(
            &control_group,
            core,
            &decision.plan,
            None,
            &cores,
            Now::current(),
        );
        let clearance = match clearance {
            Ok(clearance) => clearance,
            Err(refusal) => {
                reply.send(Err(refusal));
                return;
            }
        };
        let Some((participant_count, members)) = clearance else {
            self.invalidate(Some(&control_group));
            core.highest_fencing_token = core.highest_fencing_token.max(fencing_token);
            core.set_trace_context(trace_context);
            let record = core.apply_move(&label, decision, short, None, now);
            core.set_trace_context(None);
            reply.send(Ok(record));
            return;
        };
        if self.pending_control_groups.is_some() {
            reply.send(Err(crate::control_group::rejection(
                RejectionReason::ControlGroupBusy,
                "Another clearance check is pending",
            )));
            return;
        }
        let pending_control_groups = vec![control_group.clone()];
        self.enqueue_work(
            ClearanceWork {
                continuous: ContinuousCheck::for_plan(core, decision.plan),
                payload: ClearancePayload::DirectMove {
                    control_group,
                    label,
                    plan,
                    joint_speed,
                    short,
                    fencing_token,
                    reply,
                },
                participant_count,
                members,
                trace_context,
            },
            pending_control_groups,
        );
    }

    fn enqueue_work(&mut self, work: ClearanceWork, pending_control_groups: Vec<String>) {
        match self.work.try_send(work) {
            Ok(()) => self.pending_control_groups = Some(pending_control_groups),
            Err(
                std::sync::mpsc::TrySendError::Full(work)
                | std::sync::mpsc::TrySendError::Disconnected(work),
            ) => match work.payload {
                ClearancePayload::ActionStep { reply, .. } => reply.send(Err(loop_not_running())),
                ClearancePayload::DirectMove { reply, .. } => reply.send(Err(loop_not_running())),
            },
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
        checked: Result<StationaryDrift, Rejection>,
        cores: impl FnOnce() -> BTreeMap<&'a str, &'a mut ControlGroupCore>,
    ) {
        let valid = self
            .pending_control_groups
            .take()
            .is_some_and(|control_groups| !control_groups.is_empty());
        let now = Now::current();
        match work.payload {
            ClearancePayload::ActionStep {
                actions,
                fencing_tokens,
                grouped,
                reply,
            } => {
                let result = if valid {
                    checked.and_then(|drift| {
                        admit_action_step(
                            cores(),
                            actions,
                            &fencing_tokens,
                            now,
                            work.trace_context.as_ref(),
                            Some(CheckedClearance {
                                drift,
                                members: &work.members,
                                participant_count: work.participant_count,
                            }),
                        )
                    })
                } else {
                    let detail = if grouped {
                        "Grouped admission was superseded"
                    } else {
                        "Motion admission was superseded"
                    };
                    Err(crate::control_group::rejection(
                        RejectionReason::ControlGroupBusy,
                        detail,
                    ))
                };
                reply.send(result);
            }
            ClearancePayload::DirectMove {
                control_group,
                label,
                plan,
                joint_speed,
                short,
                fencing_token,
                reply,
            } => {
                let result = if valid {
                    checked.and_then(|drift| {
                        admit_checked_direct_move(
                            cores(),
                            &control_group,
                            &label,
                            plan,
                            joint_speed,
                            short,
                            fencing_token,
                            now,
                            work.trace_context.as_ref(),
                            CheckedClearance {
                                drift,
                                members: &work.members,
                                participant_count: work.participant_count,
                            },
                        )
                    })
                } else {
                    Err(crate::control_group::rejection(
                        RejectionReason::ControlGroupBusy,
                        "Motion admission was superseded",
                    ))
                };
                reply.send(result);
            }
        }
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

type SingleClearance = Result<Option<(usize, Vec<ClearanceMember>)>, Rejection>;

fn single_arm_action_clearance(
    action: &AdmittedControlGroupAction<'_>,
    nonparticipants: &BTreeMap<&str, &mut ControlGroupCore>,
    now: Now,
) -> SingleClearance {
    let Some(AdmittedMovement::Trajectory { decision, .. }) = &action.movement else {
        return Ok(None);
    };
    single_arm_plan_clearance(
        &action.control_group,
        action.core,
        &decision.plan,
        action.gripper,
        nonparticipants,
        now,
    )
}

fn single_arm_plan_clearance(
    control_group: &str,
    core: &ControlGroupCore,
    plan: &AdmittedPlan,
    step_gripper: Option<GripperTarget>,
    nonparticipants: &BTreeMap<&str, &mut ControlGroupCore>,
    now: Now,
) -> SingleClearance {
    if core.group_collision.is_none() {
        return Ok(None);
    }
    let mut members =
        single_arm_clearance_sections(control_group, core, plan, step_gripper).unwrap_or_default();
    let section_count = members.len();
    append_stationary_siblings(&mut members, nonparticipants, now);
    if members.len() == section_count {
        return Ok(None);
    }
    // ROBOT-SAFETY: A modeled moving jaw without feedback leaves no
    // verifiable sections. It does not remove the stationary obstacles.
    if section_count == 0 {
        return Err(invalid_step(format!(
            "Arm {control_group} needs jaw feedback to check stationary sibling {}",
            members[0].control_group
        )));
    }
    Ok(Some((section_count, members)))
}

fn single_arm_clearance_sections(
    control_group: &str,
    core: &ControlGroupCore,
    plan: &AdmittedPlan,
    step_gripper: Option<GripperTarget>,
) -> Option<Vec<ClearanceMember>> {
    let geometry = core.group_collision.as_ref()?;
    let joint_count = plan.initial_corner().len();
    let has_jaw = geometry.has_gripper(joint_count);
    let measured_jaw = geometry.gripper_angle.filter(|angle| angle.is_finite());
    if has_jaw && core.has_gripper() && measured_jaw.is_none() {
        return None;
    }
    let mut sections = Vec::new();
    let mut push_section = |start_joints: &[f64],
                            end_joints: &[f64],
                            start_jaw: Option<f64>,
                            end_jaw: Option<f64>,
                            independent_jaw: bool| {
        let start = geometry.joints_with_gripper(start_joints, start_jaw);
        let end = geometry.joints_with_gripper(end_joints, end_jaw);
        sections.push(ClearanceMember {
            control_group: control_group.to_owned(),
            geometry: geometry.clone(),
            start,
            end,
            independent_jaw: independent_jaw && has_jaw,
        });
    };
    let mut jaw_range = measured_jaw.map(|angle| (angle, angle));
    if has_jaw && let Some(pending_jaw) = core.pending_gripper_target_angle() {
        // ROBOT-SAFETY: An active SetGripper runs concurrently with a new move.
        jaw_range = Some(match jaw_range {
            Some((min, max)) => (min.min(pending_jaw), max.max(pending_jaw)),
            None => (pending_jaw, pending_jaw),
        });
    }
    if let Some(initial_jaw) = plan.segments[0]
        .initial_gripper_angle
        .map(JawAngle::radians)
    {
        if let Some(start_jaw) = measured_jaw
            && (start_jaw - initial_jaw).abs() > 0.0
        {
            let initial = plan.initial_corner();
            push_section(initial, initial, Some(start_jaw), Some(initial_jaw), true);
        }
        // ROBOT-SAFETY: Rehome may start travel after the release stops short.
        jaw_range = Some(match jaw_range {
            Some((min, max)) => (min.min(initial_jaw), max.max(initial_jaw)),
            None => (initial_jaw, initial_jaw),
        });
    }
    if let Some(target) = step_gripper.map(|target| target.angle.radians()) {
        jaw_range = Some(match jaw_range {
            Some((min, max)) => (min.min(target), max.max(target)),
            None => (target, target),
        });
    }
    for (segment_index, segment) in plan.segments.iter().enumerate() {
        if segment_index > 0
            && let Some(pass_jaw) = plan.segments[segment_index - 1]
                .pass_through
                .and_then(|point| point.gripper_angle)
                .map(JawAngle::radians)
        {
            jaw_range = Some(match jaw_range {
                Some((min, max)) => (min.min(pass_jaw), max.max(pass_jaw)),
                None => (pass_jaw, pass_jaw),
            });
        }
        let (start_jaw, end_jaw, independent_jaw) = match jaw_range {
            Some((min, max)) if max > min => (Some(min), Some(max), true),
            Some((angle, _)) => (Some(angle), Some(angle), false),
            None => (None, None, false),
        };
        for corners in segment.corners.windows(2) {
            push_section(
                &corners[0],
                &corners[1],
                start_jaw,
                end_jaw,
                independent_jaw,
            );
        }
    }
    if let Some(final_jaw) = plan
        .final_segment()
        .final_gripper_angle
        .map(JawAngle::radians)
    {
        let from_jaw = jaw_range.map(|(min, _)| min).or(measured_jaw);
        if from_jaw.is_none_or(|from| (from - final_jaw).abs() > 0.0) {
            let final_corner = plan.final_corner();
            push_section(
                final_corner,
                final_corner,
                from_jaw.or(Some(final_jaw)),
                Some(final_jaw),
                true,
            );
        }
    }
    (!sections.is_empty()).then_some(sections)
}

// WHY: One nominal 12-bit encoder tick. The worker can narrow this
// allowance to a total across joints or require an unchanged snapshot.
const SIBLING_DRIFT: StationaryDrift = StationaryDrift::PerJoint(std::f64::consts::TAU / 4096.0);

fn check_single_arm_clearance(
    members: &[ClearanceMember],
    section_count: usize,
    continuous: Option<&ContinuousCheck>,
) -> anyhow::Result<StationaryDrift> {
    use crate::self_collision::INTER_GROUP_PENETRATION_METERS;
    use hebbian_robot_geometry::self_collision::{
        SweptBody, swept_inter_body_clearance_with_drift,
    };

    let mut drift = SIBLING_DRIFT;
    let (sections, siblings) = members.split_at(section_count);
    let obstacles = siblings
        .iter()
        .map(|member| SweptBody {
            start: member.geometry.body(&member.start),
            end: &member.end,
            independent_jaw: member.independent_jaw,
            surface_floor: member.geometry.guard.surface_floor,
        })
        .collect::<Vec<_>>();
    // INVARIANT: Continuous plans have exactly one corner pair per segment
    // and no separate initial or final gripper sections.
    let mut curve = continuous
        .map(|check| -> anyhow::Result<_> {
            let Some((limits, step)) = &check.settings else {
                anyhow::bail!("Missing continuous motion settings")
            };
            anyhow::ensure!(
                check.plan.segments.len() == section_count,
                "Invalid continuous section count"
            );
            let path = crate::corner_path::ContinuousPath::new(&check.plan, limits, *step)?;
            let reference =
                crate::reference_filter::Reference::at_rest(check.plan.initial_corner(), None);
            Ok((path, reference))
        })
        .transpose()?;
    for (index, section) in sections.iter().enumerate() {
        let moving = SweptBody {
            start: section.geometry.body(&section.start),
            end: &section.end,
            independent_jaw: section.independent_jaw,
            surface_floor: section.geometry.guard.surface_floor,
        };
        let hit = if let Some((path, reference)) = &mut curve {
            let (start, end) = path.section_bounds(index);
            let bounds = path.section_joint_travel_bounds(index)?;
            hebbian_robot_geometry::self_collision::sampled_stationary_clearance_with_drift(
                &moving,
                &obstacles,
                INTER_GROUP_PENETRATION_METERS,
                &bounds,
                |fraction, joints| {
                    path.sample(start + fraction * (end - start), reference);
                    joints.copy_from_slice(&reference.positions);
                },
                &mut drift,
            )?
        } else {
            swept_inter_body_clearance_with_drift(
                &moving,
                &obstacles,
                INTER_GROUP_PENETRATION_METERS,
                &mut drift,
            )?
        };
        if let Some(hit) = hit {
            let [first_link, second_link] = hit.links;
            let sibling = &siblings[hit.bodies[1] - 1];
            anyhow::bail!(
                "Planned motion cannot verify allowed penetration between {}:{first_link} and stationary {}:{second_link}",
                section.control_group,
                sibling.control_group
            );
        }
    }
    Ok(drift)
}

fn check_group_clearance(
    members: &[ClearanceMember],
    participant_count: usize,
) -> anyhow::Result<StationaryDrift> {
    use crate::self_collision::INTER_GROUP_PENETRATION_METERS;
    use hebbian_robot_geometry::self_collision::{SweptBody, grouped_clearance_with_drift};

    let mut drift = SIBLING_DRIFT;
    let bodies = members
        .iter()
        .map(|member| SweptBody {
            start: member.geometry.body(&member.start),
            end: &member.end,
            independent_jaw: member.independent_jaw,
            surface_floor: member.geometry.guard.surface_floor,
        })
        .collect::<Vec<_>>();
    if let Some(hit) = grouped_clearance_with_drift(
        &bodies,
        participant_count,
        INTER_GROUP_PENETRATION_METERS,
        &mut drift,
    )? {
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
    Ok(drift)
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
    checked: Option<CheckedClearance<'_>>,
) -> Result<Vec<ControlGroupRecord>, Rejection> {
    let actions = prepare_action_step(&mut cores, actions, fencing_tokens)?;
    let grouped = actions.len() > 1;
    if grouped {
        let mut members =
            clearance_members(&actions).map_err(|error| invalid_step(format!("{error:#}")))?;
        // ROBOT-SAFETY: A sibling can regain feedback or finish moving while the
        // worker runs. Its pose must also be part of the checked sweep.
        append_stationary_siblings(&mut members, &cores, now);
        check_prepared_clearance(&members, checked, actions.len(), true)?;
    } else if let Some(checked) = checked {
        let Some(AdmittedMovement::Trajectory { decision, .. }) = &actions[0].movement else {
            return Err(invalid_step(
                "The planned path changed during clearance preparation".into(),
            ));
        };
        let mut members = single_arm_clearance_sections(
            &actions[0].control_group,
            actions[0].core,
            &decision.plan,
            actions[0].gripper,
        )
        .filter(|sections| sections.len() == checked.participant_count)
        .ok_or_else(|| {
            invalid_step("The planned path changed during clearance preparation".into())
        })?;
        // ROBOT-SAFETY: A sibling can regain feedback or finish moving while the
        // worker runs. Its pose must also be part of the checked sweep.
        append_stationary_siblings(&mut members, &cores, now);
        check_prepared_clearance(&members, Some(checked), checked.participant_count, false)?;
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

#[allow(
    clippy::too_many_arguments,
    reason = "Keep direct move revalidation and commit inputs explicit."
)]
fn admit_checked_direct_move(
    mut cores: BTreeMap<&str, &mut ControlGroupCore>,
    control_group: &str,
    label: &str,
    plan: CornerPlan,
    joint_speed: JointSpeed,
    short: ShortOfTarget,
    fencing_token: u64,
    now: Now,
    trace_context: Option<&TraceContext>,
    checked: CheckedClearance<'_>,
) -> Result<CommandRecord, Rejection> {
    let core = cores
        .remove(control_group)
        .ok_or_else(|| invalid_step(format!("No control group {control_group}")))?;
    check_fencing_token(core, fencing_token)?;
    let decision = core.prepare_move(plan, joint_speed, MotionScope::Individual)?;
    let mut members = single_arm_clearance_sections(control_group, core, &decision.plan, None)
        .filter(|sections| sections.len() == checked.participant_count)
        .ok_or_else(|| {
            invalid_step("The planned path changed during clearance preparation".into())
        })?;
    // ROBOT-SAFETY: A sibling can regain feedback or finish moving while the
    // worker runs. Its pose must also be part of the checked sweep.
    append_stationary_siblings(&mut members, &cores, now);
    check_prepared_clearance(&members, Some(checked), checked.participant_count, false)?;
    core.highest_fencing_token = core.highest_fencing_token.max(fencing_token);
    core.set_trace_context(trace_context.cloned());
    let record = core.apply_move(label, decision, short, None, now);
    core.set_trace_context(None);
    Ok(record)
}

fn check_prepared_clearance(
    members: &[ClearanceMember],
    checked: Option<CheckedClearance<'_>>,
    participant_count: usize,
    grouped: bool,
) -> Result<(), Rejection> {
    let checked = checked
        .filter(|checked| {
            checked.participant_count == participant_count
                && checked.members.len() >= participant_count
        })
        .ok_or_else(|| invalid_step("Missing grouped clearance result".into()))?;
    for (index, before) in checked.members.iter().enumerate() {
        let same_joints = |previous: &[f64], measured: &[f64]| {
            if index < participant_count {
                previous.len() == measured.len()
                    && previous
                        .iter()
                        .zip(measured)
                        .all(|(a, b)| a.to_bits() == b.to_bits())
            } else {
                checked.drift.covers(previous, measured)
            }
        };
        let matches = members.get(index).is_some_and(|current| {
            before.control_group == current.control_group
                && before.independent_jaw == current.independent_jaw
                && before.geometry.base == current.geometry.base
                && Arc::ptr_eq(&before.geometry.guard, &current.geometry.guard)
                && same_joints(&before.start, &current.start)
                && same_joints(&before.end, &current.end)
        });
        if !matches {
            let detail = if index < participant_count {
                if grouped {
                    "The grouped path changed during clearance preparation".into()
                } else {
                    "The planned path changed during clearance preparation".into()
                }
            } else {
                format!(
                    "Stationary control group {} moved or lost feedback during clearance preparation",
                    before.control_group
                )
            };
            return Err(invalid_step(detail));
        }
    }
    if let Some(new) = members.get(checked.members.len()) {
        return Err(invalid_step(format!(
            "Stationary control group {} was not checked during clearance preparation",
            new.control_group
        )));
    }
    Ok(())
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
        test_core_with_joints::<2>()
    }

    fn test_core_with_joints<const N: usize>() -> ControlGroupCore {
        ControlGroupCore::new(
            Limits {
                live_timeout: std::time::Duration::from_millis(500),
                joint_bounds: hebbian_robot_geometry::joint_limits::JointRecoveryLimits::new(
                    &[-2.0; N], &[2.0; N], 0.035,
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
        for (observed_at_start, delta) in [
            (true, Some(0.001)),
            (true, Some(0.1)),
            (true, None),
            (false, Some(0.0)),
        ] {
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
            if observed_at_start {
                sibling.observe(now, &[0.0, 0.0], None, None);
            }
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
            assert_eq!(work.members.len(), 2 + usize::from(observed_at_start));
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

    fn admit_direct_move_test(
        cores: BTreeMap<&str, &mut ControlGroupCore>,
        control_group: &str,
        plan: CornerPlan,
        joint_speed: JointSpeed,
        fencing_token: u64,
        now: Now,
    ) -> Result<CommandRecord, Rejection> {
        admit_direct_move_with_feedback(
            cores,
            control_group,
            plan,
            joint_speed,
            fencing_token,
            now,
            |_| {},
        )
    }

    fn admit_direct_move_with_feedback(
        mut cores: BTreeMap<&str, &mut ControlGroupCore>,
        control_group: &str,
        plan: CornerPlan,
        joint_speed: JointSpeed,
        fencing_token: u64,
        now: Now,
        before_commit: impl FnOnce(&mut BTreeMap<&str, &mut ControlGroupCore>),
    ) -> Result<CommandRecord, Rejection> {
        let mut worker = GroupClearanceWorker::new();
        let (reply, answer) = channel();
        worker.apply_direct_move(
            control_group.to_owned(),
            Command::Move {
                label: "direct_move".into(),
                plan,
                joint_speed,
                path_limited: None,
                pose_limited: None,
            },
            fencing_token,
            None,
            now,
            CommandReply::Blocking(reply),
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
            before_commit(&mut cores);
            worker.commit(work, result, || cores);
        }
        answer.recv().unwrap()
    }

    fn synthetic_jaw_guard() -> Arc<crate::self_collision::SelfCollisionGuard> {
        use crate::self_collision::SelfCollisionGuard;

        let urdf = r#"<robot name="test_jaw">
            <link name="base"/><link name="arm"/>
            <link name="tip"><collision><origin xyz="0.3 0 0"/><geometry><box size="0.08 0.08 0.08"/></geometry></collision></link>
            <link name="jaw"><collision><origin xyz="0.16 0 0"/><geometry><box size="0.06 0.06 0.06"/></geometry></collision></link>
            <joint name="a" type="revolute"><parent link="base"/><child link="arm"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
            <joint name="b" type="revolute"><parent link="arm"/><child link="tip"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
            <joint name="jaw_joint" type="revolute"><parent link="tip"/><child link="jaw"/><origin xyz="0.3 0 0"/><axis xyz="0 0 1"/><limit lower="-1.6" upper="1.6" effort="10" velocity="3"/></joint>
        </robot>"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jaw_sibling.urdf");
        std::fs::write(&path, urdf).unwrap();
        let robot = Arc::new(
            crate::robot::Robot::load(&path, &["a".into(), "b".into(), "jaw_joint".into()])
                .unwrap(),
        );
        Arc::new(SelfCollisionGuard::new(robot, 0.003, &[]).unwrap())
    }

    fn gripper_core() -> ControlGroupCore {
        ControlGroupCore::new(
            Limits {
                live_timeout: std::time::Duration::from_millis(500),
                joint_bounds: hebbian_robot_geometry::joint_limits::JointRecoveryLimits::new(
                    &[-2.0, -2.0],
                    &[2.0, 2.0],
                    0.035,
                )
                .unwrap(),
                gripper: Some((-1.6, 1.6)),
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

    #[test]
    fn direct_move_and_single_arm_step_check_stationary_enabled_and_disabled_siblings() {
        use crate::self_collision::CollisionParticipant;
        use nalgebra::Isometry3;

        let guard = synthetic_sibling_guard();
        let model = |base| CollisionParticipant {
            guard: guard.clone(),
            base,
            gripper_angle: None,
        };
        let target = [0.55, 0.0];
        let speed = JointSpeed::new(1.0).unwrap();
        for (sibling_enabled, blocked, use_direct_move) in [
            (true, false, true),
            (true, true, true),
            (false, false, true),
            (false, true, true),
            (true, false, false),
            (true, true, false),
            (false, false, false),
            (false, true, false),
        ] {
            let mut left = holding_core();
            let mut sibling = if sibling_enabled {
                holding_core()
            } else {
                core()
            };
            let now = Now::current();
            sibling.observe(now, &[0.0, 0.0], None, None);
            let sibling_base = if blocked {
                Isometry3::translation(-0.091, 0.215, 0.0)
            } else {
                Isometry3::translation(4.0, 0.0, 0.0)
            };
            left.group_collision = Some(model(Isometry3::identity()));
            sibling.group_collision = Some(model(sibling_base));
            let movement = part("left", target);
            let refused_or_ok = if use_direct_move {
                admit_direct_move_test(
                    BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]),
                    "left",
                    movement.plan,
                    speed,
                    0,
                    now,
                )
                .map(|_| ())
            } else {
                admit_test_action_step(
                    BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]),
                    vec![PreparedControlGroupAction::from_group_move(
                        "single_step",
                        movement,
                    )],
                    now,
                )
                .map(|records| assert_eq!(records.len(), 1))
            };
            assert!(sibling.next_job().is_none());
            if blocked {
                let refusal = refused_or_ok.expect_err("a stationary sibling blocks the path");
                assert_eq!(refusal.reason, RejectionReason::InvalidTarget);
                assert!(
                    refusal.detail.contains("left") && refusal.detail.contains("sibling"),
                    "{}",
                    refusal.detail
                );
                assert!(left.next_job().is_none());
            } else {
                refused_or_ok.expect("clear layout must queue");
                assert!(left.next_job().is_some());
            }
        }
    }

    #[test]
    fn direct_move_checks_every_section_of_a_multi_segment_path_against_stationary_siblings() {
        use crate::self_collision::CollisionParticipant;
        use nalgebra::Isometry3;

        let guard = synthetic_sibling_guard();
        let mut left = holding_core();
        let mut sibling = core();
        let now = Now::current();
        sibling.observe(now, &[0.0, 0.0], None, None);
        left.group_collision = Some(CollisionParticipant {
            guard: guard.clone(),
            base: Isometry3::identity(),
            gripper_angle: None,
        });
        sibling.group_collision = Some(CollisionParticipant {
            guard,
            base: Isometry3::translation(-0.091, 0.215, 0.0),
            gripper_angle: None,
        });
        let multi_segment = CornerPlan {
            segments: vec![
                Segment {
                    initial_gripper_angle: None,
                    final_gripper_angle: None,
                    pass_through: None,
                    label: "clear_first".into(),
                    corners: vec![vec![0.0, 0.0], vec![0.15, 0.0]],
                    minimum_duration_seconds: None,
                    destination_position: None,
                    destination_quaternion: None,
                },
                Segment {
                    initial_gripper_angle: None,
                    final_gripper_angle: None,
                    pass_through: None,
                    label: "blocked_second".into(),
                    corners: vec![vec![0.15, 0.0], vec![0.55, 0.0]],
                    minimum_duration_seconds: None,
                    destination_position: None,
                    destination_quaternion: None,
                },
            ],
            peak_speed: 1.0,
            trajectory_limits: None,
        };
        let refusal = admit_direct_move_test(
            BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]),
            "left",
            multi_segment,
            JointSpeed::new(1.0).unwrap(),
            0,
            now,
        )
        .expect_err("second segment collides with stationary sibling");
        assert_eq!(refusal.reason, RejectionReason::InvalidTarget);
        assert!(refusal.detail.contains("left") && refusal.detail.contains("sibling"));
        assert!(left.next_job().is_none());
    }

    #[test]
    fn direct_move_and_single_arm_step_skip_moving_stale_or_unmeasured_siblings() {
        use crate::self_collision::CollisionParticipant;
        use nalgebra::Isometry3;

        #[derive(Clone, Copy, Debug)]
        enum SkipScenario {
            MissingFeedback,
            StaleFeedback,
            MovingSibling,
        }

        let guard = synthetic_sibling_guard();
        let speed = JointSpeed::new(1.0).unwrap();
        let target = [0.55, 0.0];
        for scenario in [
            SkipScenario::MissingFeedback,
            SkipScenario::StaleFeedback,
            SkipScenario::MovingSibling,
        ] {
            for use_direct_move in [true, false] {
                let mut left = holding_core();
                let mut sibling = if matches!(scenario, SkipScenario::MovingSibling) {
                    holding_core()
                } else {
                    core()
                };
                let now = Now::current();
                match scenario {
                    SkipScenario::MissingFeedback => {}
                    SkipScenario::StaleFeedback => {
                        let mut old = now;
                        old.instant -= std::time::Duration::from_secs(1);
                        sibling.observe(old, &[0.0, 0.0], None, None);
                    }
                    SkipScenario::MovingSibling => {
                        sibling.observe(now, &[0.0, 0.0], None, None);
                        sibling
                            .submit(
                                Command::Move {
                                    label: "busy".into(),
                                    plan: part("sibling", [0.1, 0.0]).plan,
                                    joint_speed: speed,
                                    path_limited: None,
                                    pose_limited: None,
                                },
                                now,
                            )
                            .unwrap();
                    }
                }
                left.group_collision = Some(CollisionParticipant {
                    guard: guard.clone(),
                    base: Isometry3::identity(),
                    gripper_angle: None,
                });
                sibling.group_collision = Some(CollisionParticipant {
                    guard: guard.clone(),
                    base: Isometry3::translation(-0.091, 0.215, 0.0),
                    gripper_angle: None,
                });
                let movement = part("left", target);
                let result = if use_direct_move {
                    admit_direct_move_test(
                        BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]),
                        "left",
                        movement.plan,
                        speed,
                        0,
                        now,
                    )
                    .map(|_| ())
                } else {
                    admit_test_action_step(
                        BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]),
                        vec![PreparedControlGroupAction::from_group_move(
                            "single_step",
                            movement,
                        )],
                        now,
                    )
                    .map(|_| ())
                };
                result.unwrap_or_else(|error| {
                    panic!(
                        "{scenario:?} (direct={use_direct_move}) should be skipped, got: {}",
                        error.detail
                    )
                });
                assert!(left.next_job().is_some());
            }
        }
    }

    #[test]
    fn direct_move_respects_measured_jaw_angle_on_stationary_siblings() {
        use crate::self_collision::CollisionParticipant;
        use hebbian_robot_geometry::self_collision::CollisionWorkspace;
        use nalgebra::Isometry3;

        let guard = synthetic_jaw_guard();
        let left_geometry = CollisionParticipant {
            guard: guard.clone(),
            base: Isometry3::identity(),
            gripper_angle: Some(0.0),
        };
        let sibling_base = Isometry3::translation(0.0, 0.32, 0.0);
        let mut workspace = CollisionWorkspace::default();
        for (sibling_jaw, expected_collision) in
            [(0.0, false), (-std::f64::consts::FRAC_PI_2, true)]
        {
            let sibling_geometry = CollisionParticipant {
                guard: guard.clone(),
                base: sibling_base,
                gripper_angle: Some(sibling_jaw),
            };
            let left_end = left_geometry.joints_with_gripper(&[0.5, 0.0], Some(0.0));
            let sibling_pose = sibling_geometry.joints_with_gripper(&[0.0, 0.0], Some(sibling_jaw));
            assert_eq!(
                workspace
                    .scene_collision(
                        &[
                            left_geometry.body(&left_end),
                            sibling_geometry.body(&sibling_pose)
                        ],
                        crate::self_collision::INTER_GROUP_PENETRATION_METERS,
                    )
                    .unwrap()
                    .is_some(),
                expected_collision
            );
        }

        for (sibling_jaw, should_block) in [
            (Some(0.0), false),
            (Some(-std::f64::consts::FRAC_PI_2), true),
            (None, false),
            (Some(f64::NAN), false),
        ] {
            let mut left = gripper_core();
            let now = Now::current();
            left.enabled(&[0.0, 0.0], None, now);
            let mut sibling = gripper_core();
            sibling.observe(now, &[0.0, 0.0], None, None);
            left.group_collision = Some(left_geometry.clone());
            sibling.group_collision = Some(CollisionParticipant {
                guard: guard.clone(),
                base: sibling_base,
                gripper_angle: sibling_jaw,
            });
            let outcome = admit_direct_move_test(
                BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]),
                "left",
                part("left", [0.5, 0.0]).plan,
                JointSpeed::new(1.0).unwrap(),
                0,
                now,
            );
            if should_block {
                let refusal = outcome.expect_err("open jaw on stationary sibling must block");
                assert_eq!(refusal.reason, RejectionReason::InvalidTarget);
                assert!(refusal.detail.contains("left") && refusal.detail.contains("sibling"));
                assert!(left.next_job().is_none());
            } else {
                outcome.expect("closed jaw or missing jaw feedback must not block");
                assert!(left.next_job().is_some());
            }
        }
    }

    #[test]
    fn direct_move_tolerates_encoder_jitter_but_rejects_a_changed_or_stale_sibling() {
        use crate::self_collision::CollisionParticipant;
        use nalgebra::Isometry3;

        let guard = synthetic_sibling_guard();
        let speed = JointSpeed::new(1.0).unwrap();
        for (observed_at_start, delta) in [
            (true, Some(0.001)),
            (true, Some(0.1)),
            (true, None),
            (false, Some(0.0)),
        ] {
            let mut left = holding_core();
            let mut sibling = core();
            // WHY: Keep geometry clear to isolate snapshot revalidation before commit.
            left.group_collision = Some(CollisionParticipant {
                guard: guard.clone(),
                base: Isometry3::identity(),
                gripper_angle: None,
            });
            sibling.group_collision = Some(CollisionParticipant {
                guard: guard.clone(),
                base: Isometry3::translation(4.0, 0.0, 0.0),
                gripper_angle: None,
            });
            let mut second_sibling = core();
            second_sibling.group_collision = Some(CollisionParticipant {
                guard: guard.clone(),
                base: Isometry3::translation(6.0, 0.0, 0.0),
                gripper_angle: None,
            });
            let now = Now::current();
            // WHY: Keep one stationary sibling observed so the worker runs even when `sibling` starts unobserved.
            second_sibling.observe(now, &[0.0, 0.0], None, None);
            if observed_at_start {
                sibling.observe(now, &[0.0, 0.0], None, None);
            }
            let mut worker = GroupClearanceWorker::new();
            let (reply, answer) = channel();
            worker.apply_direct_move(
                "left".into(),
                Command::Move {
                    label: "direct_move".into(),
                    plan: part("left", [0.8, 0.0]).plan,
                    joint_speed: speed,
                    path_limited: None,
                    pose_limited: None,
                },
                0,
                None,
                now,
                CommandReply::Blocking(reply),
                BTreeMap::from([
                    ("left", &mut left),
                    ("second", &mut second_sibling),
                    ("sibling", &mut sibling),
                ]),
            );
            let (work, result) = worker
                .checked
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(work.members.len(), 2 + usize::from(observed_at_start));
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
                    ("second", &mut second_sibling),
                    ("sibling", &mut sibling),
                ])
            });
            let outcome = answer.recv().unwrap();
            if delta == Some(0.001) {
                assert!(outcome.is_ok());
                assert!(left.next_job().is_some());
            } else {
                assert!(
                    outcome
                        .unwrap_err()
                        .detail
                        .contains("Stationary control group sibling")
                );
                assert!(left.next_job().is_none());
            }
            assert!(sibling.next_job().is_none());
        }
    }

    #[test]
    fn direct_move_sweeps_an_active_pending_gripper_command_on_the_moving_arm() {
        use crate::self_collision::CollisionParticipant;
        use nalgebra::Isometry3;

        let guard = synthetic_jaw_guard();
        let speed = JointSpeed::new(1.0).unwrap();
        let open_jaw = JawAngle::try_from(std::f64::consts::FRAC_PI_2).unwrap();
        let closed_jaw = JawAngle::try_from(0.0).unwrap();
        for (already_taken, target_jaw, sibling_y, should_block) in [
            (false, closed_jaw, 0.24, false),
            (false, open_jaw, 0.24, true),
            (true, open_jaw, 0.24, true),
            (true, open_jaw, 4.0, false),
        ] {
            let mut left = gripper_core();
            let now = Now::current();
            left.enabled(&[0.0, 0.0], None, now);
            left.submit(
                Command::SetGripper {
                    angle: target_jaw,
                    joint_speed: None,
                },
                now,
            )
            .unwrap();
            if already_taken {
                assert!(left.take_gripper_target().is_some());
            }
            let mut sibling = gripper_core();
            sibling.observe(now, &[0.0, 0.0], None, None);
            left.group_collision = Some(CollisionParticipant {
                guard: guard.clone(),
                base: Isometry3::identity(),
                gripper_angle: Some(0.0),
            });
            sibling.group_collision = Some(CollisionParticipant {
                guard: guard.clone(),
                base: Isometry3::translation(0.0, sibling_y, 0.0),
                gripper_angle: Some(0.0),
            });
            let outcome = admit_direct_move_test(
                BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]),
                "left",
                part("left", [0.1, 0.0]).plan,
                speed,
                0,
                now,
            );
            if should_block {
                let refusal = outcome.expect_err("sweeping pending jaw must block");
                assert_eq!(refusal.reason, RejectionReason::InvalidTarget);
                assert!(refusal.detail.contains("left") && refusal.detail.contains("sibling"));
                assert!(left.next_job().is_none());
            } else {
                outcome.expect("clear pending jaw sweep must succeed");
                assert!(left.next_job().is_some());
            }
        }
    }

    fn curve_limits() -> crate::config::MotionLimits {
        let mut limits = crate::config::ControllerConfig::parse(crate::config::TEST_CONFIG)
            .unwrap()
            .into_input()
            .motion;
        limits.acceleration_limit = 20.0;
        limits.jerk_limit = 200.0;
        limits
    }

    fn assert_stationary_hit(joints: &[f64], offset: [f64; 2], link: &str) {
        use crate::self_collision::{CollisionParticipant, INTER_GROUP_PENETRATION_METERS};
        use nalgebra::Isometry3;
        let moving = CollisionParticipant {
            guard: if joints.len() == 3 {
                synthetic_jaw_guard()
            } else {
                synthetic_sibling_guard()
            },
            base: Isometry3::identity(),
            gripper_angle: None,
        };
        let sibling = CollisionParticipant {
            guard: synthetic_sibling_guard(),
            base: Isometry3::translation(offset[0], offset[1], 0.0),
            gripper_angle: None,
        };
        let hit = hebbian_robot_geometry::self_collision::scene_collision(
            &[moving.body(joints), sibling.body(&[0.0, 0.0])],
            INTER_GROUP_PENETRATION_METERS,
        )
        .unwrap()
        .expect("sample must penetrate the sibling beyond tolerance");
        assert_eq!(hit.links, [link, "tip"]);
    }

    #[derive(Clone, Copy)]
    enum MovingJaw {
        Absent,
        Modeled(Option<f64>),
    }

    fn stationary_case(
        plan: &CornerPlan,
        jaw: MovingJaw,
        offset: [f64; 2],
        direct: bool,
        blocked: bool,
    ) {
        use crate::self_collision::CollisionParticipant;
        use nalgebra::Isometry3;
        let movement = ControlGroupMove {
            plan: plan.clone(),
            ..part("left", [0.0, 0.0])
        };
        let (mut left, guard, gripper_angle) = match jaw {
            MovingJaw::Absent => (core(), synthetic_sibling_guard(), None),
            MovingJaw::Modeled(angle) => (gripper_core(), synthetic_jaw_guard(), angle),
        };
        left.enabled(&[0.0, 0.0], None, Now::current());
        left.continuous_settings = Some((curve_limits(), 0.04));
        left.group_collision = Some(CollisionParticipant {
            guard,
            base: Isometry3::identity(),
            gripper_angle,
        });
        let mut sibling = core();
        sibling.group_collision = Some(CollisionParticipant {
            guard: synthetic_sibling_guard(),
            base: Isometry3::translation(offset[0], offset[1], 0.0),
            gripper_angle: None,
        });
        let now = Now::current();
        sibling.observe(now, &[0.0, 0.0], None, None);
        let cores = BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]);
        let result = if direct {
            admit_direct_move_test(cores, "left", movement.plan, movement.joint_speed, 0, now)
                .map(|_| ())
        } else {
            admit_group(cores, "single", vec![movement], now).map(|_| ())
        };
        if blocked {
            let refusal = result.expect_err("stationary obstacle must prevent travel");
            assert_eq!(refusal.reason, RejectionReason::InvalidTarget);
            assert!(
                refusal.detail.contains("left") && refusal.detail.contains("sibling"),
                "{}",
                refusal.detail
            );
            assert!(left.next_job().is_none());
        } else {
            result.unwrap();
            assert!(left.next_job().is_some());
        }
        assert!(sibling.next_job().is_none());
    }

    #[test]
    fn stationary_curve_only_collision() {
        let mut movement = part("left", [1.0, -1.0]);
        let mut second = part("left", [1.9, 0.0]).plan.segments.remove(0);
        second.corners[0] = vec![1.0, -1.0];
        movement.plan.segments.push(second);
        let obstacle = [0.0, -0.09];
        stationary_case(&movement.plan, MovingJaw::Absent, obstacle, true, false);
        movement.plan.segments[0].pass_through = Some(hebbian_contracts::PassThrough {
            gripper_angle: None,
        });
        let limits = curve_limits();
        let mut path =
            crate::corner_path::ContinuousPath::new(&movement.plan, &limits, 0.04).unwrap();
        let mut reference = crate::reference_filter::Reference::at_rest(&[0.0, 0.0], None);
        path.sample(path.section_bounds(0).1 * 0.9, &mut reference);
        // WHY: The coaxial joints cancel along the first chord. On the
        // curve the tip turns toward the obstacle before joint b reverses.
        assert!(reference.positions.iter().sum::<f64>() < -0.07);
        assert_stationary_hit(&reference.positions, obstacle, "tip");
        assert!(reference.positions[1] < -0.8);
        path.sample(path.section_bounds(1).1, &mut reference);
        assert!(reference.positions[1].abs() < 1e-8);
        for direct in [true, false] {
            stationary_case(
                &movement.plan,
                MovingJaw::Absent,
                [0.0, -0.115],
                direct,
                false,
            );
            stationary_case(&movement.plan, MovingJaw::Absent, obstacle, direct, true);
        }
    }

    #[test]
    fn stationary_partial_release_collision() {
        let mut movement = part("left", [1.1, 0.0]);
        let obstacle = [-0.241, 0.446];
        assert_stationary_hit(&[1.1, 0.0, 1.0], obstacle, "jaw");
        for (angle, blocked) in [(0.0, false), (1.57, false), (1.0, true)] {
            stationary_case(
                &movement.plan,
                MovingJaw::Modeled(Some(angle)),
                obstacle,
                false,
                blocked,
            );
        }
        movement.plan.segments[0].initial_gripper_angle = Some(JawAngle::try_from(1.57).unwrap());
        stationary_case(
            &movement.plan,
            MovingJaw::Modeled(Some(0.0)),
            [-0.241, 0.53],
            false,
            false,
        );
        stationary_case(
            &movement.plan,
            MovingJaw::Modeled(Some(0.0)),
            obstacle,
            false,
            true,
        );
    }

    #[test]
    fn stationary_missing_moving_jaw() {
        let movement = part("left", [0.55, 0.0]);
        let obstacle = [-0.091, 0.215];
        assert_stationary_hit(&[0.55, 0.0, 0.0], obstacle, "tip");
        for direct in [true, false] {
            stationary_case(
                &movement.plan,
                MovingJaw::Modeled(Some(0.0)),
                [-0.091, 0.27],
                direct,
                false,
            );
            for angle in [Some(0.0), None, Some(f64::NAN), Some(f64::INFINITY)] {
                stationary_case(
                    &movement.plan,
                    MovingJaw::Modeled(angle),
                    obstacle,
                    direct,
                    true,
                );
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Route {
        Direct,
        Continuous,
        Step,
        Group,
    }

    #[derive(Clone, Copy, Debug)]
    enum Update {
        Pose,
        Stale,
        LostJaw,
        Cancel,
    }

    fn drift_fixture(
        route: Route,
        offset: f64,
        jaw: bool,
    ) -> (
        ControlGroupCore,
        ControlGroupCore,
        ControlGroupCore,
        ControlGroupMove,
    ) {
        use crate::self_collision::CollisionParticipant;
        use nalgebra::{Isometry3, Vector3};
        let target = 0.8 * offset.signum();
        let geometry = |base| CollisionParticipant {
            guard: synthetic_sibling_guard(),
            base,
            gripper_angle: None,
        };
        let mut left = holding_core();
        left.continuous_settings = Some((curve_limits(), 0.04));
        left.group_collision = Some(geometry(Isometry3::identity()));
        let mut right = holding_core();
        let mut sibling = if jaw { gripper_core() } else { core() };
        // WHY: Align the tip (or jaw) with the moving tip at the end of
        // travel. Mirroring the layout reverses the dangerous drift sign.
        sibling.group_collision = Some(CollisionParticipant {
            guard: if jaw {
                synthetic_jaw_guard()
            } else {
                synthetic_sibling_guard()
            },
            gripper_angle: jaw.then_some(0.0),
            base: Isometry3::rotation(Vector3::z() * target)
                * Isometry3::translation(if jaw { -0.16 } else { 0.0 }, offset, 0.0),
        });
        if matches!(route, Route::Group) {
            right.group_collision = Some(geometry(Isometry3::translation(3.0, 0.0, 0.0)));
        }
        let mut movement = part("left", [target, 0.0]);
        if matches!(route, Route::Continuous) {
            let mut first = part("left", [target * 0.5, 0.0]).plan.segments.remove(0);
            first.pass_through = Some(hebbian_contracts::PassThrough {
                gripper_angle: None,
            });
            movement.plan.segments[0].corners[0] = first.corners[1].clone();
            movement.plan.segments.insert(0, first);
        }
        (left, right, sibling, movement)
    }

    fn drift_case(
        route: Route,
        offset: f64,
        ticks: &[f64],
        update: Update,
        collision: bool,
        accepted: bool,
    ) {
        let (mut left, mut right, mut sibling, movement) =
            drift_fixture(route, offset, ticks.len() == 3);
        let now = Now::current();
        sibling.observe(now, &[0.0, 0.0], None, None);
        let mut worker = GroupClearanceWorker::new();
        let (reply, answer) = channel();
        let (group_reply, group_answer) = channel();
        let mut cores = BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]);
        let grouped = matches!(route, Route::Group);
        let direct = matches!(route, Route::Direct | Route::Continuous);
        if direct {
            worker.apply_direct_move(
                "left".into(),
                Command::Move {
                    label: "direct".into(),
                    plan: movement.plan,
                    joint_speed: movement.joint_speed,
                    path_limited: None,
                    pose_limited: None,
                },
                0,
                None,
                now,
                CommandReply::Blocking(reply),
                cores,
            );
        } else {
            let mut actions = vec![PreparedControlGroupAction::from_group_move("go", movement)];
            if grouped {
                cores.insert("right", &mut right);
                actions.push(PreparedControlGroupAction::from_group_move(
                    "go",
                    part("right", [0.4, 0.0]),
                ));
            }
            worker.apply(
                GroupRequest::ActionStep {
                    fencing_tokens: actions
                        .iter()
                        .map(|a| (a.control_group().to_owned(), 0))
                        .collect(),
                    actions,
                    trace_context: None,
                    now,
                    reply: CommandReply::Blocking(group_reply),
                },
                cores,
            );
        }
        let (mut work, result) = worker
            .checked
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(result.is_ok(), "{route:?} {offset} {result:?}");
        let pose: Vec<_> = ticks
            .iter()
            .map(|ticks| ticks * std::f64::consts::TAU / 4096.0)
            .collect();
        verify_drift_geometry(&mut work, &pose, grouped, collision);
        let mut sampled = Now::current();
        sibling.group_collision.as_mut().unwrap().gripper_angle = pose.get(2).copied();
        match update {
            Update::Pose => {}
            Update::LostJaw => sibling.group_collision.as_mut().unwrap().gripper_angle = None,
            Update::Stale => sampled.instant -= std::time::Duration::from_secs(1),
            Update::Cancel => worker.invalidate(Some("left")),
        }
        sibling.observe(sampled, &pose[..2], None, None);
        worker.commit(work, result, || {
            BTreeMap::from([
                ("left", &mut left),
                ("right", &mut right),
                ("sibling", &mut sibling),
            ])
        });
        let outcome = if direct {
            answer.recv().unwrap().map(|_| ())
        } else {
            group_answer.recv().unwrap().map(|_| ())
        };
        assert_eq!(
            outcome.is_ok(),
            accepted,
            "{route:?} {offset} {ticks:?} {update:?} {outcome:?}"
        );
        if let Err(error) = outcome {
            if matches!(update, Update::Cancel) {
                assert_eq!(error.reason, RejectionReason::ControlGroupBusy);
            } else {
                assert_eq!(error.reason, RejectionReason::InvalidTarget);
                assert!(error.detail.contains("sibling"));
            }
        }
        assert_eq!(left.next_job().is_some(), accepted);
        assert_eq!(right.next_job().is_some(), accepted && grouped);
        assert!(sibling.next_job().is_none());
    }

    fn verify_drift_geometry(
        work: &mut ClearanceWork,
        pose: &[f64],
        grouped: bool,
        collision: bool,
    ) {
        let count = work.participant_count;
        let end = if grouped { 0 } else { count - 1 };
        let original = work.members[count].start.clone();
        // WHY: Independently check the actual endpoint and re-run the
        // sweep on the new reading, then commit the original snapshot.
        for (joints, hit) in [(pose, collision), (original.as_slice(), false)] {
            let members = &mut work.members;
            members[count].start.copy_from_slice(joints);
            members[count].end.copy_from_slice(joints);
            let scene = [
                members[end].geometry.body(&members[end].end),
                members[count].geometry.body(joints),
            ];
            assert_eq!(
                hebbian_robot_geometry::self_collision::scene_collision(&scene, 0.003)
                    .unwrap()
                    .is_some(),
                hit,
                "{joints:?}"
            );
            let sweep = if grouped {
                check_group_clearance(members, count)
            } else {
                check_single_arm_clearance(members, count, work.continuous.as_ref())
            };
            assert_eq!(sweep.is_err(), hit, "{joints:?} {sweep:?}");
        }
    }

    #[test]
    fn tick_crosses_clearance_boundary() {
        for route in [Route::Direct, Route::Continuous, Route::Step, Route::Group] {
            for sign in [1.0, -1.0] {
                drift_case(
                    route,
                    sign * 0.078,
                    &[0.0, -sign],
                    Update::Pose,
                    false,
                    true,
                );
                drift_case(
                    route,
                    sign * 0.0772,
                    &[0.0, -sign],
                    Update::Pose,
                    true,
                    false,
                );
                drift_case(route, sign * 0.0772, &[0.0, 0.0], Update::Pose, false, true);
            }
        }
    }

    #[test]
    fn tick_drift_includes_all_joints_and_the_jaw() {
        for route in [Route::Direct, Route::Continuous, Route::Step, Route::Group] {
            // WHY: A single tick is clear here, but two ticks together are not.
            drift_case(route, 0.0777, &[-0.5, -0.5], Update::Pose, false, true);
            drift_case(route, 0.0777, &[-1.0, 0.0], Update::Pose, false, true);
            drift_case(route, 0.0777, &[-1.0, -1.0], Update::Pose, true, false);
            drift_case(route, 0.0671, &[0.0, 0.0, -1.0], Update::Pose, true, false);
            drift_case(
                route,
                0.06855,
                &[-1.0, -1.0, -1.0],
                Update::Pose,
                true,
                false,
            );
            drift_case(route, 0.5, &[-1.0, 1.0, -1.0], Update::Pose, false, true);
            drift_case(route, 0.5, &[0.0, 0.0, 1.01], Update::Pose, false, false);
        }
    }

    #[test]
    fn tick_allowance_does_not_override_stale_feedback_or_cancellation() {
        for route in [Route::Direct, Route::Continuous, Route::Step, Route::Group] {
            for update in [Update::Stale, Update::LostJaw, Update::Cancel] {
                drift_case(route, 0.5, &[0.0, -1.0, 0.0], update, false, false);
            }
        }
    }

    fn coaxial_guard(
        count: usize,
        cubes: &[(usize, f64)],
    ) -> Arc<crate::self_collision::SelfCollisionGuard> {
        use std::fmt::Write;
        let mut urdf = String::from(r#"<robot name="coaxial">"#);
        for &(link, x) in cubes {
            write!(urdf, r#"<link name="link{link}"><collision><origin xyz="{x} 0 0"/><geometry><box size="0.08 0.08 0.08"/></geometry></collision></link>"#).unwrap();
        }
        for link in 0..=count {
            if !cubes.iter().any(|&(index, _)| index == link) {
                write!(urdf, r#"<link name="link{link}"/>"#).unwrap();
            }
        }
        let names: Vec<_> = (1..=count).map(|i| format!("axis{i}")).collect();
        for (i, name) in names.iter().enumerate() {
            let next = i + 1;
            write!(
                urdf,
                r#"<joint name="{name}" type="revolute"><parent link="link{i}"/><child link="link{next}"/>
                <axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>"#
            ).unwrap();
        }
        urdf.push_str("</robot>");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coaxial.urdf");
        std::fs::write(&path, urdf).unwrap();
        let robot = Arc::new(crate::robot::Robot::load(&path, &names).unwrap());
        Arc::new(crate::self_collision::SelfCollisionGuard::new(robot, 0.003, &[]).unwrap())
    }

    fn six_axis_sibling(y: f64) -> ControlGroupCore {
        let mut sibling = test_core_with_joints::<6>();
        sibling.group_collision = Some(crate::self_collision::CollisionParticipant {
            guard: coaxial_guard(6, &[(6, 0.3)]),
            base: nalgebra::Isometry3::translation(0.0, y, 0.0),
            gripper_angle: None,
        });
        sibling
    }

    // WHY: Simulate continuing feedback so a slow debug sweep tests the
    // interval budget independently of the age of the initial observation.
    fn repeat_zero_pose<const N: usize>(cores: &mut BTreeMap<&str, &mut ControlGroupCore>) {
        let now = Now::current();
        cores
            .get_mut("sibling")
            .unwrap()
            .observe(now, &[0.0; N], None, None);
        if let Some(far) = cores.get_mut("far") {
            far.observe(now, &[0.0; 6], None, None);
        }
    }

    fn check_fixed_base<const N: usize>(
        x: f64,
        u: f64,
        y: f64,
        cubes: &[(usize, f64)],
        extra: bool,
        accepted: bool,
    ) {
        use crate::self_collision::CollisionParticipant;
        use nalgebra::Isometry3;
        let mut left = holding_core();
        let mut sibling = test_core_with_joints::<N>();
        left.group_collision = Some(CollisionParticipant {
            guard: coaxial_guard(2, &[(2, x)]),
            base: Isometry3::identity(),
            gripper_angle: None,
        });
        sibling.group_collision = Some(CollisionParticipant {
            guard: coaxial_guard(N, cubes),
            base: Isometry3::translation(0.0, y, 0.0),
            gripper_angle: None,
        });
        let scene = [
            left.group_collision.as_ref().unwrap().body(&[0.0; 2]),
            sibling.group_collision.as_ref().unwrap().body(&[0.0; N]),
        ];
        assert_eq!(
            hebbian_robot_geometry::self_collision::scene_collision(&scene, 0.003)
                .unwrap()
                .is_some(),
            y < 0.077
        );
        let mut far = six_axis_sibling(4.0);
        let mode = left.mode();
        let now = Now::current();
        sibling.observe(now, &[0.0; N], None, None);
        far.observe(now, &[0.0; 6], None, None);
        let mut cores = BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]);
        if extra {
            cores.insert("far", &mut far);
        }
        let result = admit_direct_move_with_feedback(
            cores,
            "left",
            part("left", [u, -u - 0.00002]).plan,
            JointSpeed::new(1.0).unwrap(),
            7,
            now,
            repeat_zero_pose::<N>,
        );
        if accepted {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().reason, RejectionReason::InvalidTarget);
            assert_eq!(left.mode(), mode);
            assert_eq!(left.highest_fencing_token, 0);
        }
        assert_eq!(left.next_job().is_some(), accepted);
        assert!(sibling.next_job().is_none() && far.next_job().is_none());
    }

    #[test]
    fn fixed_base_budget_regression() {
        // WHY: Opposed rotations move the tip slightly away. At 77.20 mm
        // the overlap is allowed. At 80.45 mm the boxes never touch.
        for (x, u, y) in [
            (0.3, 0.8, 0.0772),
            (0.3, 0.8, 0.0773),
            (2.0, 1.9, 0.08045),
            (2.0, 1.9, 0.081),
        ] {
            check_fixed_base::<2>(x, u, y, &[(0, x)], false, true);
            check_fixed_base::<6>(x, u, y, &[(0, x)], false, true);
        }
        // WHY: 76 mm violates the limit at rest. At 77.10 mm the initial
        // pose is clear but the sweep needs more than 4096 intervals.
        for y in [0.076, 0.0771] {
            check_fixed_base::<6>(0.3, 0.8, y, &[(0, 0.3)], false, false);
        }
    }

    #[test]
    fn fixed_base_shares_remaining_budget_across_hulls_and_siblings() {
        // WHY: The base needs 4095 visits and the distant tip one.
        // Adding a second sibling needs a 4097th visit in either order.
        for cubes in [[(0, 0.3), (6, -2.0)], [(6, -2.0), (0, 0.3)]] {
            for extra in [false, true] {
                check_fixed_base::<6>(0.3, 0.8, 0.0772, &cubes, extra, !extra);
            }
        }
    }

    #[test]
    fn drift_budget_preserves_clear_zero_drift_moves() {
        use crate::self_collision::CollisionParticipant;
        // WHY: The opposed rotations keep the tip fixed or move it
        // slightly away. Even the closest control has a 0.30 mm gap.
        let mut failures = Vec::new();
        for target in [[0.8, -0.8], [0.8, -0.8002]] {
            for y in [0.08030, 0.08042, 0.08045, 0.08050, 0.08060] {
                let mut left = holding_core();
                left.group_collision = Some(CollisionParticipant {
                    guard: synthetic_sibling_guard(),
                    base: nalgebra::Isometry3::identity(),
                    gripper_angle: None,
                });
                let mut sibling = six_axis_sibling(y);
                let now = Now::current();
                sibling.observe(now, &[0.0; 6], None, None);
                let outcome = admit_direct_move_with_feedback(
                    BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]),
                    "left",
                    part("left", target).plan,
                    JointSpeed::new(1.0).unwrap(),
                    0,
                    now,
                    repeat_zero_pose::<6>,
                );
                if outcome.is_err() || left.next_job().is_none() {
                    failures.push((target, y));
                }
            }
        }
        assert!(failures.is_empty(), "clear moves refused: {failures:?}");
    }

    #[test]
    fn drift_budget_checks_all_sections_siblings_and_group_members() {
        use crate::self_collision::CollisionParticipant;
        use nalgebra::Isometry3;
        for grouped in [false, true] {
            // WHY: The first close sweep needs fallback. A later section
            // or participant must still be checked against the other arm.
            for blocked in [false, true] {
                let mut left = holding_core();
                left.group_collision = Some(CollisionParticipant {
                    guard: synthetic_sibling_guard(),
                    base: Isometry3::identity(),
                    gripper_angle: None,
                });
                let mut near = six_axis_sibling(0.08045);
                let mut other = gripper_core();
                let mut right = holding_core();
                let mut moves = vec![part("left", [0.8, -0.8])];
                let x = if grouped {
                    right.group_collision = Some(CollisionParticipant {
                        guard: synthetic_sibling_guard(),
                        base: Isometry3::translation(2.0, 0.0, 0.0),
                        gripper_angle: None,
                    });
                    moves.push(part("right", [-0.55, 0.0]));
                    2.0
                } else {
                    let mut second = part("left", [0.25, -0.8]).plan.segments.remove(0);
                    second.corners[0] = vec![0.8, -0.8];
                    moves[0].plan.segments.push(second);
                    0.0
                };
                other.group_collision = Some(CollisionParticipant {
                    guard: synthetic_jaw_guard(),
                    base: Isometry3::translation(
                        x - 0.091,
                        if blocked { -0.215 } else { -0.27 },
                        0.0,
                    ),
                    gripper_angle: Some(0.0),
                });
                let now = Now::current();
                near.observe(now, &[0.0; 6], None, None);
                other.observe(now, &[0.0; 2], None, None);
                let result = admit_group(
                    BTreeMap::from([
                        ("left", &mut left),
                        ("near", &mut near),
                        ("other", &mut other),
                        ("right", &mut right),
                    ]),
                    "budget",
                    moves,
                    now,
                );
                if blocked {
                    let refusal = result.unwrap_err();
                    assert!(refusal.detail.contains("other"), "{}", refusal.detail);
                } else {
                    result.unwrap();
                }
                assert_eq!(left.next_job().is_some(), !blocked);
                assert_eq!(right.next_job().is_some(), grouped && !blocked);
            }
        }
    }

    #[test]
    fn drift_budget_commit_requires_the_proven_range() {
        use crate::self_collision::CollisionParticipant;
        let tick = std::f64::consts::TAU / 4096.0;
        for (y, changes, accepted) in [
            (0.08045, [tick, 0.0], true),
            (0.08045, [tick, tick], false),
            // WHY: The exact clearance at 77.01 mm leaves only 10 microns
            // below the penetration limit, beyond this subdivision budget.
            (0.07701, [0.0, 0.0], false),
        ] {
            let mut left = holding_core();
            left.group_collision = Some(CollisionParticipant {
                guard: synthetic_sibling_guard(),
                base: nalgebra::Isometry3::identity(),
                gripper_angle: None,
            });
            let mut sibling = six_axis_sibling(y);
            let now = Now::current();
            sibling.observe(now, &[0.0; 6], None, None);
            let mut worker = GroupClearanceWorker::new();
            let (reply, answer) = channel();
            worker.apply_direct_move(
                "left".into(),
                Command::Move {
                    label: "budget".into(),
                    plan: part("left", [0.8, -0.8]).plan,
                    joint_speed: JointSpeed::new(1.0).unwrap(),
                    path_limited: None,
                    pose_limited: None,
                },
                0,
                None,
                now,
                CommandReply::Blocking(reply),
                BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)]),
            );
            let (work, result) = worker
                .checked
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            if y > 0.08 {
                assert!(matches!(result, Ok(StationaryDrift::Total(_))));
            } else {
                assert!(result.is_err());
            }
            let mut observed = [0.0; 6];
            observed[..2].copy_from_slice(&changes);
            sibling.observe(Now::current(), &observed, None, None);
            worker.commit(work, result, || {
                BTreeMap::from([("left", &mut left), ("sibling", &mut sibling)])
            });
            let outcome = answer.recv().unwrap();
            assert_eq!(outcome.is_ok(), accepted, "{outcome:?}");
            assert_eq!(left.next_job().is_some(), accepted);
        }
    }
}
