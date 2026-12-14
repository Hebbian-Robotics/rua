use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

const REPORT_INTERVAL: Duration = Duration::from_secs(30);
const STALE_FEEDBACK: Duration = Duration::from_millis(250);

struct Window {
    deadline_misses: u64,
    longest_cycle: Duration,
    maximum_feedback_age: Duration,
    arms_without_feedback: usize,
}

impl Window {
    fn report(&self) {
        let maximum_cycle_ms = self.longest_cycle.as_secs_f64() * 1_000.0;
        let maximum_feedback_age_ms = self.maximum_feedback_age.as_secs_f64() * 1_000.0;
        if self.deadline_misses > 0
            || self.maximum_feedback_age >= STALE_FEEDBACK
            || self.arms_without_feedback > 0
        {
            tracing::warn!(
                event = "motor_loop_health",
                self.deadline_misses,
                maximum_cycle_ms,
                maximum_feedback_age_ms,
                self.arms_without_feedback,
                "Motor loop reported degraded timing or feedback"
            );
        } else {
            tracing::debug!(
                event = "motor_loop_health",
                self.deadline_misses,
                maximum_cycle_ms,
                maximum_feedback_age_ms,
                self.arms_without_feedback,
                "Motor loop health"
            );
        }
    }
}

pub(super) enum FeedbackState {
    Finished,
    Fresh,
    Unavailable,
}

pub(super) struct Diagnostics {
    reports: SyncSender<Window>,
    last_feedback: Vec<Option<Instant>>,
    next_report: Instant,
    deadline_misses: u64,
    longest_cycle: Duration,
    maximum_feedback_age: Duration,
}

impl Diagnostics {
    pub(super) fn start(arms: usize) -> Option<Self> {
        let (reports, receiver) = sync_channel::<Window>(1);
        // INVARIANT: Logging never owns the timing thread or blocks a control cycle.
        std::thread::Builder::new()
            .name("motor-diagnostics".into())
            .spawn(move || {
                while let Ok(report) = receiver.recv() {
                    report.report();
                }
            })
            .ok()?;
        Some(Self {
            reports,
            last_feedback: vec![None; arms],
            next_report: Instant::now() + REPORT_INTERVAL,
            deadline_misses: 0,
            longest_cycle: Duration::ZERO,
            maximum_feedback_age: Duration::ZERO,
        })
    }

    pub(super) fn observe(
        &mut self,
        cycle: Duration,
        missed_deadline: bool,
        feedback: impl Iterator<Item = FeedbackState>,
    ) {
        let now = Instant::now();
        self.deadline_misses = self
            .deadline_misses
            .saturating_add(u64::from(missed_deadline));
        self.longest_cycle = self.longest_cycle.max(cycle);
        let mut arms_without_feedback = 0;
        for (last_feedback, state) in self.last_feedback.iter_mut().zip(feedback) {
            match state {
                FeedbackState::Finished => {}
                FeedbackState::Fresh => *last_feedback = Some(now),
                FeedbackState::Unavailable => {
                    if let Some(last_feedback) = *last_feedback {
                        self.maximum_feedback_age =
                            self.maximum_feedback_age.max(now - last_feedback);
                    } else {
                        arms_without_feedback += 1;
                    }
                }
            }
        }
        if now < self.next_report {
            return;
        }
        self.next_report = now + REPORT_INTERVAL;
        let report = Window {
            deadline_misses: self.deadline_misses,
            longest_cycle: self.longest_cycle,
            maximum_feedback_age: self.maximum_feedback_age,
            arms_without_feedback,
        };
        if self.reports.try_send(report).is_ok() {
            self.deadline_misses = 0;
            self.longest_cycle = Duration::ZERO;
            self.maximum_feedback_age = Duration::ZERO;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_captures_deadline_misses_and_stale_feedback() -> anyhow::Result<()> {
        let (reports, received) = sync_channel(1);
        let now = Instant::now();
        let mut diagnostics = Diagnostics {
            reports,
            last_feedback: vec![
                now.checked_sub(Duration::from_secs(10)),
                now.checked_sub(Duration::from_secs(1)),
                None,
                None,
            ],
            next_report: now,
            deadline_misses: 0,
            longest_cycle: Duration::ZERO,
            maximum_feedback_age: Duration::ZERO,
        };
        let late_cycle = Duration::from_millis(150);
        diagnostics.observe(
            late_cycle,
            true,
            [
                FeedbackState::Finished,
                FeedbackState::Unavailable,
                FeedbackState::Fresh,
                FeedbackState::Unavailable,
            ]
            .into_iter(),
        );
        let report = received.try_recv()?;
        assert_eq!(report.deadline_misses, 1);
        assert_eq!(report.longest_cycle, late_cycle);
        assert!(report.maximum_feedback_age >= Duration::from_secs(1));
        assert!(report.maximum_feedback_age < Duration::from_secs(10));
        assert_eq!(report.arms_without_feedback, 1);
        assert_eq!(diagnostics.deadline_misses, 0);
        Ok(())
    }
}
