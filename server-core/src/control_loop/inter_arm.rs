use std::time::{Duration, Instant};

use hebbian_robot_geometry::self_collision::{CollisionWorkspace, InterBodyCheck};

use super::activity::{Activity, Loop};
use super::runner::Runner;
use crate::limits::Trip;
use crate::plant::{Feedback, Plant};
use crate::self_collision::{GroupCollisionArm, INTER_ARM_PENETRATION_METERS};

const MISS_LOG_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Misses {
    pub(super) budget_cycles: u64,
    pub(super) feedback_pairs: u64,
    pub(super) geometry_pairs: u64,
}

pub(super) struct InterArmGuard {
    budget: Duration,
    remaining: Duration,
    exhausted: bool,
    workspace: CollisionWorkspace,
    pub(super) misses: Misses,
    last_logged: Misses,
    next_log: Instant,
}

impl InterArmGuard {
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
                "Cumulative inter-arm clearance misses"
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
        let Some(arm) = &state.core.group_collision else {
            return Ok(());
        };
        let own_pose_available = complete_pose(arm, feedback);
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
                break;
            }
            if !sibling.fresh_feedback
                || !complete_pose(peer, &sibling.feedback)
                || !own_pose_available
            {
                self.misses.feedback_pairs += 1;
                continue;
            }
            let candidate = candidate.get_or_insert_with(|| {
                arm.joints_with_gripper(&state.next_command, feedback.gripper_angle)
            });
            let measured = peer
                .joints_with_gripper(&sibling.feedback.positions, sibling.feedback.gripper_angle);
            match self.workspace.inter_body_overlap(
                &[arm.body(candidate), peer.body(&measured)],
                INTER_ARM_PENETRATION_METERS,
                spent,
            ) {
                Ok(InterBodyCheck::Overlap([own, other])) => {
                    self.remaining = remaining.saturating_sub(started.elapsed());
                    return Err(Trip::InterArm(format!(
                        "Inter-arm overlap between {name}:{own} and {}:{other} at {:?}",
                        sibling.name, state.next_command
                    )));
                }
                Ok(InterBodyCheck::Missed) => {
                    self.skip_remaining_checks();
                    break;
                }
                Ok(InterBodyCheck::Clear) => {}
                Err(_) => self.misses.geometry_pairs += 1,
            }
        }
        self.remaining = remaining.saturating_sub(started.elapsed());
        Ok(())
    }

    fn skip_remaining_checks(&mut self) {
        self.misses.budget_cycles += 1;
        self.exhausted = true;
    }
}

fn complete_pose(geometry: &GroupCollisionArm, feedback: &Feedback) -> bool {
    !geometry.has_gripper(feedback.positions.len())
        || feedback.gripper_angle.is_some_and(f64::is_finite)
}
