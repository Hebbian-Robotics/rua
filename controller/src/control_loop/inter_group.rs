use std::time::{Duration, Instant};

use hebbian_robot_geometry::self_collision::{CollisionWorkspace, InterBodyCheck};

use super::activity::{Activity, Loop};
use super::runner::{PreparedCycle, Runner};
use crate::limits::Trip;
use crate::plant::{Feedback, Plant};
use crate::self_collision::{CollisionParticipant, INTER_GROUP_PENETRATION_METERS};

const MISS_LOG_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Misses {
    pub(super) budget_cycles: u64,
    pub(super) feedback_pairs: u64,
    pub(super) geometry_pairs: u64,
}

pub(super) struct InterGroupGuard {
    budget: Duration,
    remaining: Duration,
    exhausted: bool,
    workspace: CollisionWorkspace,
    pub(super) misses: Misses,
    last_logged: Misses,
    next_log: Instant,
}

impl InterGroupGuard {
    pub(super) fn for_runners<P: Plant>(runners: &[Runner<'_, P>]) -> Option<Self> {
        let first = runners.first()?;
        runners
            .iter()
            .filter(|runner| runner.state.core.group_collision.is_some())
            .nth(1)?;
        // WHY: Leave the bulk of each period for reads, command computation and writes.
        Some(Self::new(first.config.control_timing.period / 10))
    }

    pub(super) fn new(budget: Duration) -> Self {
        Self {
            budget,
            remaining: budget,
            exhausted: false,
            workspace: CollisionWorkspace::default(),
            misses: Misses::default(),
            last_logged: Misses::default(),
            next_log: Instant::now(),
        }
    }

    pub(super) fn begin_cycle(&mut self) {
        self.remaining = self.budget;
        self.exhausted = false;
    }

    pub(super) fn maybe_log_misses(&mut self) {
        if Instant::now() >= self.next_log {
            self.log_misses();
        }
    }

    pub(super) fn log_misses(&mut self) {
        let misses = self.misses;
        if misses != self.last_logged {
            tracing::warn!(
                budget_cycles = misses.budget_cycles,
                feedback_pairs = misses.feedback_pairs,
                geometry_pairs = misses.geometry_pairs,
                "Cumulative inter-group clearance misses"
            );
            self.last_logged = misses;
            self.next_log = Instant::now() + MISS_LOG_INTERVAL;
        }
    }

    pub(super) fn check<'a, 'p: 'a, P: Plant + 'p>(
        &mut self,
        name: &str,
        state: &Loop<'_>,
        feedback: &Feedback,
        siblings: impl Iterator<Item = &'a Runner<'p, P>>,
    ) -> Result<(), Trip> {
        // WHY: A stationary hold should not retrip just because the measured pose drifts.
        if self.exhausted
            || (matches!(state.activity, Activity::Idle)
                && state.next_command == state.previous_command)
        {
            return Ok(());
        }
        let Some(control_group) = &state.core.group_collision else {
            return Ok(());
        };
        let own_pose_available = complete_pose(control_group, feedback);
        let started = Instant::now();
        let remaining = self.remaining;
        let spent = || started.elapsed() >= remaining;
        let mut candidate = None;
        for sibling in siblings {
            let Some(peer) = &sibling.state.core.group_collision else {
                continue;
            };
            if spent() {
                self.skip_remaining_checks();
                return Ok(());
            }
            if !sibling.fresh_feedback
                || !complete_pose(peer, &sibling.feedback)
                || !own_pose_available
            {
                self.misses.feedback_pairs += 1;
                continue;
            }
            let candidate = candidate.get_or_insert_with(|| {
                control_group.joints_with_gripper(&state.next_command, feedback.gripper_angle)
            });
            let measured = peer
                .joints_with_gripper(&sibling.feedback.positions, sibling.feedback.gripper_angle);
            match self.workspace.inter_body_overlap(
                &[control_group.body(candidate), peer.body(&measured)],
                INTER_GROUP_PENETRATION_METERS,
                spent,
            ) {
                Ok(InterBodyCheck::Overlap([own, other])) => {
                    self.remaining = remaining.saturating_sub(started.elapsed());
                    return Err(Trip::InterGroup(format!(
                        "Inter-group overlap between {name}:{own} and {}:{other} at {:?}",
                        sibling.name, state.next_command
                    )));
                }
                Ok(InterBodyCheck::Missed) => {
                    self.skip_remaining_checks();
                    return Ok(());
                }
                Ok(InterBodyCheck::Clear) => {}
                Err(error) => {
                    self.remaining = remaining.saturating_sub(started.elapsed());
                    self.misses.geometry_pairs += 1;
                    return Err(Trip::InterGroup(format!(
                        "Inter-group geometry check failed between {name} and {}: {error:#}",
                        sibling.name
                    )));
                }
            }
        }
        self.remaining = remaining.saturating_sub(started.elapsed());
        Ok(())
    }

    pub(super) fn check_candidates<P: Plant>(
        &mut self,
        runners: &mut [Runner<'_, P>],
        prepared: &mut [Option<PreparedCycle>],
    ) {
        self.check_candidates_with_timer(runners, prepared, || {
            let started = Instant::now();
            move || started.elapsed()
        });
    }

    pub(super) fn check_candidates_with_timer<P: Plant, Elapsed: Fn() -> Duration>(
        &mut self,
        runners: &mut [Runner<'_, P>],
        prepared: &mut [Option<PreparedCycle>],
        mut start_timer: impl FnMut() -> Elapsed,
    ) {
        if self.exhausted {
            return;
        }
        let mut details = vec![None; runners.len()];
        'pairs: for left_index in 0..runners.len() {
            let Some(left) = prepared[left_index].as_ref() else {
                continue;
            };
            if details[left_index].is_some() || !has_candidate(&runners[left_index].state, left) {
                continue;
            }
            let Some(left_geometry) = runners[left_index].state.core.group_collision.as_ref()
            else {
                continue;
            };
            for right_index in left_index + 1..runners.len() {
                let Some(right) = prepared[right_index].as_ref() else {
                    continue;
                };
                if details[right_index].is_some()
                    || !has_candidate(&runners[right_index].state, right)
                {
                    continue;
                }
                let Some(right_geometry) = runners[right_index].state.core.group_collision.as_ref()
                else {
                    continue;
                };
                if self.remaining.is_zero() {
                    self.skip_remaining_checks();
                    break 'pairs;
                }
                let elapsed = start_timer();
                let left_runner = &runners[left_index];
                let right_runner = &runners[right_index];
                if !left_runner.fresh_feedback
                    || !right_runner.fresh_feedback
                    || !complete_pose(left_geometry, &left_runner.feedback)
                    || !complete_pose(right_geometry, &right_runner.feedback)
                {
                    self.misses.feedback_pairs += 1;
                    self.remaining = self.remaining.saturating_sub(elapsed());
                    continue;
                }
                let left_joints = left_geometry.joints_with_gripper(
                    &left_runner.state.next_command,
                    left_runner.feedback.gripper_angle,
                );
                let right_joints = right_geometry.joints_with_gripper(
                    &right_runner.state.next_command,
                    right_runner.feedback.gripper_angle,
                );
                let remaining = self.remaining;
                let spent = || elapsed() >= remaining;
                let result = self.workspace.inter_body_overlap(
                    &[
                        left_geometry.body(&left_joints),
                        right_geometry.body(&right_joints),
                    ],
                    INTER_GROUP_PENETRATION_METERS,
                    spent,
                );
                self.remaining = remaining.saturating_sub(elapsed());
                match result {
                    Ok(InterBodyCheck::Overlap([left_link, right_link])) => {
                        let detail = format!(
                            "Inter-group overlap between simultaneous targets for {}:{left_link} at {:?} and {}:{right_link} at {:?}",
                            runners[left_index].name,
                            runners[left_index].state.next_command,
                            runners[right_index].name,
                            runners[right_index].state.next_command,
                        );
                        details[left_index] = Some(detail.clone());
                        details[right_index] = Some(detail);
                        break;
                    }
                    Ok(InterBodyCheck::Missed) => {
                        self.skip_remaining_checks();
                        break 'pairs;
                    }
                    Ok(InterBodyCheck::Clear) => {}
                    Err(error) => {
                        self.misses.geometry_pairs += 1;
                        let detail = format!(
                            "Inter-group geometry check failed between {} and {}: {error:#}",
                            runners[left_index].name, runners[right_index].name,
                        );
                        details[left_index] = Some(detail.clone());
                        details[right_index] = Some(detail);
                        break;
                    }
                }
            }
        }
        Self::reject_candidates(runners, prepared, details);
    }

    fn reject_candidates<P: Plant>(
        runners: &mut [Runner<'_, P>],
        prepared: &mut [Option<PreparedCycle>],
        details: Vec<Option<String>>,
    ) {
        for (index, detail) in details.into_iter().enumerate() {
            if let Some(detail) = detail
                && let Some(cycle) = prepared[index].as_mut()
            {
                runners[index].reject_prepared_inter_group(cycle, detail);
            }
        }
    }

    fn skip_remaining_checks(&mut self) {
        if !self.exhausted {
            self.misses.budget_cycles += 1;
        }
        self.exhausted = true;
        self.remaining = Duration::ZERO;
    }
}

fn has_candidate(state: &Loop<'_>, cycle: &PreparedCycle) -> bool {
    cycle.outputs.trip.is_none()
        && (!matches!(state.activity, Activity::Idle)
            || state.next_command != state.previous_command)
}

fn complete_pose(geometry: &CollisionParticipant, feedback: &Feedback) -> bool {
    !geometry.has_gripper(feedback.positions.len())
        || feedback.gripper_angle.is_some_and(f64::is_finite)
}
