use super::activity::{ActiveGroupMember, Activity, GroupReference, MotionStatus};
use super::runner::{GroupWrite, PendingCycle, Runner};
use crate::config::ControllerConfig;
use crate::control_group::{Now, SynchronizedMoveMembership};
use crate::corner_path::{MotionSupervisor, ValidatedPlan};
use crate::limits::Trip;
use crate::motion_values::SynchronizedMoveId;
use crate::plant::Plant;
use crate::reference_filter::Reference;
use hebbian_contracts::{Checkpoint, CommandOutcome, CornerPlan, Segment};

impl<P: Plant> Runner<'_, P> {
    pub(super) fn group_member(&self) -> Option<&ActiveGroupMember> {
        match &self.state.activity {
            Activity::Group(member) => Some(member),
            Activity::Idle | Activity::Motion(_) | Activity::Stream(_) | Activity::Reach(_) => None,
        }
    }

    pub(super) fn last_group_failure(
        &self,
        synchronized_move_id: &SynchronizedMoveId,
    ) -> Option<String> {
        let control_group = &self.state.core;
        let record = control_group
            .last_finished()
            .filter(|record| record.synchronized_move_id() == Some(synchronized_move_id.as_str()))
            .or_else(|| control_group.finished_group_record(synchronized_move_id.as_str()))?;
        let outcome = record
            .outcome()
            .filter(|outcome| *outcome != CommandOutcome::Completed)?;
        let outcome = serde_json::to_string(&outcome)
            .unwrap_or_default()
            .trim_matches('"')
            .to_owned();
        Some(match record.detail() {
            Some(detail) => format!("{} ended {outcome}: {detail}", self.name),
            None => format!("{} ended {outcome}", self.name),
        })
    }
}

const GROUP_SEGMENT_LABEL: &str = "group_target";

pub(super) struct ActiveGroup {
    id: SynchronizedMoveId,
    members: Vec<usize>,
    joint_counts: Vec<usize>,
    supervisor: MotionSupervisor,
    checkpoints_sent: usize,
    awaiting_write_confirmation: bool,
    shares: Vec<GroupReference>,
}

impl ActiveGroup {
    pub(super) fn form(
        id: &SynchronizedMoveId,
        members: Vec<usize>,
        plans: &[&ValidatedPlan],
        configs: &[&ControllerConfig],
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !members.is_empty() && members.len() == plans.len() && plans.len() == configs.len(),
            "A group needs matching nonempty members, plans and configurations"
        );
        let unique_members: std::collections::BTreeSet<_> = members.iter().collect();
        anyhow::ensure!(
            unique_members.len() == members.len(),
            "A group cannot repeat a member"
        );
        for (plan, config) in plans.iter().zip(configs) {
            anyhow::ensure!(
                plan.segments.len() == 1 && plan.segments[0].corners.len() == 2,
                "A group member needs one straight section"
            );
            anyhow::ensure!(
                plan.initial_corner().len() == config.joint_count,
                "A group member's plan does not match its control group's joint count"
            );
        }
        let joined = |corner: fn(&Segment) -> &Vec<f64>| -> Vec<f64> {
            plans
                .iter()
                .flat_map(|plan| corner(&plan.segments[0]).iter().copied())
                .collect()
        };
        let initial = joined(|segment| &segment.corners[0]);
        let target = joined(|segment| &segment.corners[1]);
        let plan = CornerPlan {
            segments: vec![Segment {
                initial_gripper_angle: None,
                final_gripper_angle: None,
                pass_through: None,
                label: GROUP_SEGMENT_LABEL.into(),
                corners: vec![initial, target],
                minimum_duration_seconds: None,
                destination_position: None,
                destination_quaternion: None,
            }],
            peak_speed: plans
                .iter()
                .map(|plan| plan.peak_speed)
                .fold(f64::INFINITY, f64::min),
            trajectory_limits: None,
        };
        let joint_count = configs.iter().map(|config| config.joint_count).sum();
        let mut motion_limits = configs[0].motion.clone();
        motion_limits.acceleration_limit = configs
            .iter()
            .map(|config| config.motion.acceleration_limit)
            .fold(f64::INFINITY, f64::min);
        motion_limits.jerk_limit = configs
            .iter()
            .map(|config| config.motion.jerk_limit)
            .fold(f64::INFINITY, f64::min);
        let supervisor = MotionSupervisor::new(plan, &motion_limits, joint_count)?;
        Ok(Self {
            id: id.clone(),
            members,
            joint_counts: configs.iter().map(|config| config.joint_count).collect(),
            supervisor,
            checkpoints_sent: 0,
            awaiting_write_confirmation: false,
            shares: configs
                .iter()
                .map(|config| GroupReference {
                    reference: Reference::at_rest(&config.lower_limits, None),
                    checkpoints: Vec::new(),
                    segment: None,
                    status: MotionStatus::Running,
                    final_pose: Vec::new(),
                })
                .collect(),
        })
    }

    pub(super) fn step(
        &mut self,
        measured: &[f64],
        interval: f64,
    ) -> Result<&[GroupReference], Trip> {
        self.supervisor.advance(measured, interval)?;
        self.awaiting_write_confirmation = true;
        let checkpoints = self.supervisor.new_checkpoints(self.checkpoints_sent);
        let segment = self.supervisor.segment_label().map(|_| GROUP_SEGMENT_LABEL);
        let status = MotionStatus::of(&self.supervisor);
        let final_pose = (status != MotionStatus::Running).then(|| self.supervisor.final_pose());
        let mut start = 0;
        for (count, share) in self.joint_counts.iter().zip(&mut self.shares) {
            let part = start..start + count;
            start += count;
            self.supervisor
                .copy_joint_reference_to(part.clone(), &mut share.reference);
            share.checkpoints.clear();
            share
                .checkpoints
                .extend(checkpoints.iter().map(|checkpoint| Checkpoint {
                    measured_joints: checkpoint.measured_joints[part.clone()].to_vec(),
                    label: checkpoint.label.clone(),
                    destination_position: checkpoint.destination_position,
                    destination_quaternion: checkpoint.destination_quaternion,
                }));
            share.segment = segment;
            share.status = status;
            share.final_pose.clear();
            if let Some(positions) = final_pose {
                share.final_pose.extend_from_slice(&positions[part]);
            }
        }
        Ok(&self.shares)
    }

    pub(super) fn confirm_step(&mut self) {
        self.checkpoints_sent += self.shares[0].checkpoints.len();
    }

    pub(super) fn member_reference(&self, index: usize) -> &GroupReference {
        &self.shares[index]
    }

    fn matches(&self, synchronized_move_id: &SynchronizedMoveId) -> bool {
        self.id == *synchronized_move_id
    }

    fn step_members<P: Plant>(
        &mut self,
        group_index: usize,
        runners: &mut [Runner<'_, P>],
        begun: &[Option<PendingCycle>],
        steps: &mut [Option<Result<GroupMemberReferenceIndex, Trip>>],
        measured: &mut Vec<f64>,
    ) {
        if let Some(stopping) = self.members.iter().copied().find(|&index| {
            runners[index]
                .group_member()
                .is_some_and(|member| member.group.id == self.id)
                && runners[index].state.core.stop_requested()
        }) {
            let reason = format!("{} requested stop", runners[stopping].name);
            for &index in &self.members {
                if index != stopping
                    && runners[index]
                        .group_member()
                        .is_some_and(|member| member.group.id == self.id)
                    && !runners[index].state.core.stop_requested()
                {
                    runners[index].state.request_group_stop(&reason);
                }
            }
            return;
        }
        // INVARIANT: A member that did not read this cycle (its plant failed) cannot be
        // stepped with; the others hold until the group is settled.
        let interval = self
            .members
            .iter()
            .try_fold(f64::INFINITY, |interval, index| {
                let runner = &runners[*index];
                let member = runner.group_member()?;
                if member.group.id != self.id
                    || member.stop_reason.is_some()
                    || runner.state.core.stop_requested()
                {
                    return None;
                }
                Some(interval.min(begun[*index].as_ref()?.interval))
            });
        let Some(interval) = interval else { return };
        measured.clear();
        measured.extend(
            self.members
                .iter()
                .flat_map(|index| runners[*index].feedback.positions.iter().copied()),
        );
        match self.step(measured, interval) {
            Ok(_) => {
                // ROBOT-SAFETY: Keep every member reserved, including a holding
                // arm, until the last jaw has a confirmed terminal receipt.
                let pending_jaw = self
                    .members
                    .iter()
                    .any(|&index| runners[index].state.core.gripper_command_pending());
                for (member, index) in self.members.iter().enumerate() {
                    if pending_jaw {
                        match self.shares[member].status {
                            MotionStatus::Reached => {
                                self.shares[member].checkpoints.clear();
                                self.shares[member].status = MotionStatus::Running;
                            }
                            MotionStatus::StoppedShort | MotionStatus::TrajectoryTimedOut => {
                                runners[*index].state.core.stop_pending_gripper(
                                    "The synchronized move stopped short",
                                    Now::current(),
                                );
                            }
                            MotionStatus::Running => {}
                        }
                    }
                    steps[*index] = Some(Ok(GroupMemberReferenceIndex {
                        group: group_index,
                        member,
                    }));
                }
            }
            Err(trip) => {
                for index in &self.members {
                    steps[*index] = Some(Err(trip.clone()));
                }
            }
        }
    }

    fn confirm_writes<P: Plant>(
        &mut self,
        runners: &mut [Runner<'_, P>],
        writes: &mut [Option<GroupWrite>],
    ) {
        if !std::mem::take(&mut self.awaiting_write_confirmation) {
            return;
        }
        let confirmed = self.members.iter().all(|index| writes[*index].is_some());
        if confirmed {
            self.confirm_step();
        } else {
            let failure = self.ended_member_failure(runners);
            let detail = failure
                .as_deref()
                .unwrap_or("A synchronized setpoint write was not confirmed");
            for &index in &self.members {
                runners[index].state.request_group_stop(detail);
            }
        }
        for &index in &self.members {
            if let Some(write) = writes[index].take() {
                runners[index].finish_group_write(write, confirmed);
            }
        }
    }

    fn is_following<P: Plant>(&self, runner: &Runner<'_, P>) -> bool {
        runner
            .group_member()
            .is_some_and(|member| member.group.id == self.id)
    }

    fn ended_member_failure<P: Plant>(&self, runners: &[Runner<'_, P>]) -> Option<String> {
        self.members
            .iter()
            .map(|index| &runners[*index])
            .filter(|runner| !self.is_following(runner))
            .find_map(|runner| runner.last_group_failure(&self.id))
    }

    // ROBOT-SAFETY: Stop the remaining control groups if a member fails and retire the group once no control groups follow it.
    fn settle<P: Plant>(&self, runners: &mut [Runner<'_, P>]) -> bool {
        if !self
            .members
            .iter()
            .any(|index| self.is_following(&runners[*index]))
        {
            return false;
        }
        if let Some(detail) = self.ended_member_failure(runners) {
            for index in &self.members {
                if self.is_following(&runners[*index]) {
                    runners[*index].state.request_group_stop(&detail);
                }
            }
            return false;
        }
        true
    }
}

// INVARIANT: Start the groups whose control groups have all begun their parts. Control groups are admitted
// into a group together, but each begins on its own cycle, so a group forms on
// the first cycle when all of them have.
pub(super) fn form_groups<P: Plant>(runners: &mut [Runner<'_, P>], groups: &mut Vec<ActiveGroup>) {
    let mut candidates: Vec<SynchronizedMoveMembership> = Vec::new();
    for runner in runners.iter() {
        if let Some(member) = runner.group_member()
            && member.stop_reason.is_none()
            && !groups.iter().any(|group| group.matches(&member.group.id))
            && !candidates.iter().any(|group| group.id == member.group.id)
        {
            candidates.push(member.group.clone());
        }
    }
    for membership in candidates {
        let indexes: Option<Vec<usize>> = membership
            .control_groups
            .iter()
            .map(|control_group| {
                runners.iter().position(|runner| {
                    runner.name == *control_group
                        && runner.group_member().is_some_and(|member| {
                            member.group.id == membership.id && member.stop_reason.is_none()
                        })
                })
            })
            .collect();
        let Some(indexes) = indexes else {
            // ROBOT-SAFETY: If any member already failed, stopped, or was rejected before
            // group formation, stop the waiting peers cleanly instead of stranding them in
            // Activity::Group.
            let failed_member = membership.control_groups.iter().find_map(|control_group| {
                runners
                    .iter()
                    .find(|runner| runner.name == *control_group)
                    .and_then(|runner| runner.last_group_failure(&membership.id))
            });
            if let Some(detail) = failed_member {
                for runner in runners.iter_mut() {
                    if runner.group_member().is_some_and(|member| {
                        member.group.id == membership.id && member.stop_reason.is_none()
                    }) {
                        runner.state.request_group_stop(&detail);
                    }
                }
            }
            continue;
        };
        let plans: Vec<&ValidatedPlan> = indexes
            .iter()
            .filter_map(|index| runners[*index].group_member().map(|member| &*member.plan))
            .collect();
        let configs: Vec<&ControllerConfig> =
            indexes.iter().map(|index| runners[*index].config).collect();
        let result = ActiveGroup::form(&membership.id, indexes.clone(), &plans, &configs);
        match result {
            Ok(group) => groups.push(group),
            Err(error) => {
                let detail = format!("Could not construct grouped motion: {error:#}");
                let now = Now::current();
                for index in indexes {
                    runners[index].state.end_activity(
                        CommandOutcome::Failed,
                        Some(detail.clone()),
                        None,
                        now,
                    );
                }
            }
        }
    }
}

pub(super) struct GroupMemberReferenceIndex {
    pub(super) group: usize,
    pub(super) member: usize,
}

pub(super) fn step_groups<P: Plant>(
    runners: &mut [Runner<'_, P>],
    groups: &mut [ActiveGroup],
    begun: &[Option<PendingCycle>],
    steps: &mut Vec<Option<Result<GroupMemberReferenceIndex, Trip>>>,
    measured: &mut Vec<f64>,
) {
    steps.clear();
    steps.resize_with(runners.len(), || None);
    for (group_index, group) in groups.iter_mut().enumerate() {
        group.step_members(group_index, runners, begun, steps, measured);
    }
}

pub(super) fn confirm_group_writes<P: Plant>(
    runners: &mut [Runner<'_, P>],
    groups: &mut [ActiveGroup],
    writes: &mut [Option<GroupWrite>],
) {
    for group in groups {
        group.confirm_writes(runners, writes);
    }
}

pub(super) fn settle_groups<P: Plant>(
    runners: &mut [Runner<'_, P>],
    groups: &mut Vec<ActiveGroup>,
) {
    groups.retain(|group| group.settle(runners));
}
