mod motion;
use motion::{ControlGroup, Motion};
#[cfg(feature = "host")]
use std::io::Write as _;
#[cfg(feature = "host")]
use std::path::Path;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};
#[cfg(feature = "host")]
use std::time::{SystemTime, UNIX_EPOCH};

const REPORT_INTERVAL: Duration = Duration::from_secs(30);
const STALE_FEEDBACK: Duration = Duration::from_millis(250);

#[derive(Default)]
struct Window {
    #[cfg(feature = "host")]
    enabled: Option<bool>,
    motion: Motion,
    total: Motion,
    deadline_misses: u64,
    longest_cycle: Duration,
    maximum_feedback_age: Duration,
    control_groups_without_feedback: usize,
    #[cfg(feature = "host")]
    sampled_at_unix_seconds: u64,
}

impl Window {
    #[cfg(feature = "host")]
    fn write_metrics(&self, path: &Path) -> anyhow::Result<()> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        writeln!(
            file,
            "rua_pi_motor_deadline_misses {}\nrua_pi_motor_maximum_cycle_seconds {}\nrua_pi_motor_maximum_feedback_age_seconds {}\nrua_pi_motor_control_groups_without_feedback {}\nrua_pi_motor_sample_unixtime {}",
            self.deadline_misses,
            self.longest_cycle.as_secs_f64(),
            self.maximum_feedback_age.as_secs_f64(),
            self.control_groups_without_feedback,
            self.sampled_at_unix_seconds,
        )?;
        writeln!(
            file,
            "rua_pi_motor_motion_seconds_total {}\nrua_pi_motor_joint_travel_radians_total {}\nrua_pi_motor_max_tracking_error_radians {}\nrua_pi_motor_motion_seconds {}",
            self.total.duration.as_secs_f64(),
            self.total.travel,
            self.motion.tracking_error,
            self.motion.duration.as_secs_f64()
        )?;
        if let Some(enabled) = self.enabled {
            writeln!(file, "rua_pi_motor_enabled {}", u8::from(enabled))?;
        }
        file.persist(path)?;
        Ok(())
    }

    fn report(&self) {
        let maximum_cycle_ms = self.longest_cycle.as_secs_f64() * 1_000.0;
        let maximum_feedback_age_ms = self.maximum_feedback_age.as_secs_f64() * 1_000.0;
        if self.deadline_misses > 0
            || self.maximum_feedback_age >= STALE_FEEDBACK
            || self.control_groups_without_feedback > 0
        {
            tracing::warn!(
                event = "motor_loop_health",
                self.deadline_misses,
                maximum_cycle_ms,
                maximum_feedback_age_ms,
                self.control_groups_without_feedback,
                "Motor loop reported degraded timing or feedback"
            );
        } else {
            tracing::debug!(
                event = "motor_loop_health",
                self.deadline_misses,
                maximum_cycle_ms,
                maximum_feedback_age_ms,
                self.control_groups_without_feedback,
                "Motor loop health"
            );
        }
    }
}

pub(super) enum FeedbackState<'a> {
    Finished,
    // INVARIANT: The second field holds the target only in Holding or Moving mode.
    Fresh(&'a [f64], Option<&'a [f64]>),
    Unavailable,
}

pub(super) struct Diagnostics {
    control_groups: Vec<ControlGroup>,
    reports: SyncSender<Window>,
    last_feedback: Vec<Option<Instant>>,
    next_report: Instant,
    window: Window,
}

impl Diagnostics {
    pub(super) fn start(joint_counts: impl Iterator<Item = usize>) -> Option<Self> {
        let control_groups: Vec<_> = joint_counts.map(ControlGroup::new).collect();
        let (reports, receiver) = sync_channel::<Window>(1);
        #[cfg(feature = "host")]
        let metrics = std::env::var_os("RUA_MOTOR_METRICS_PATH").map(std::path::PathBuf::from);
        // INVARIANT: Logging never owns the timing thread or blocks a control cycle.
        std::thread::Builder::new()
            .name("motor-diagnostics".into())
            .spawn(move || {
                while let Ok(report) = receiver.recv() {
                    report.report();
                    #[cfg(feature = "host")]
                    if let Some(path) = &metrics
                        && let Err(error) = report.write_metrics(path)
                    {
                        tracing::warn!(%error, "Cannot publish motor health metrics");
                    }
                }
            })
            .ok()?;
        Some(Self {
            reports,
            last_feedback: vec![None; control_groups.len()],
            control_groups,
            next_report: Instant::now() + REPORT_INTERVAL,
            window: Window::default(),
        })
    }

    pub(super) fn observe<'a>(
        &mut self,
        cycle: Duration,
        missed_deadline: bool,
        feedback: impl Iterator<Item = FeedbackState<'a>>,
    ) {
        let now = Instant::now();
        self.window.deadline_misses = self
            .window
            .deadline_misses
            .saturating_add(u64::from(missed_deadline));
        self.window.longest_cycle = self.window.longest_cycle.max(cycle);
        let mut control_groups_without_feedback = 0;
        #[cfg(feature = "host")]
        let mut enabled = Some(false);
        for ((last_feedback, control_group), state) in self
            .last_feedback
            .iter_mut()
            .zip(&mut self.control_groups)
            .zip(feedback)
        {
            // WHY: Without a fresh sample, only another enabled control group can settle the group state.
            #[cfg(feature = "host")]
            if !matches!(state, FeedbackState::Fresh(..)) && enabled != Some(true) {
                enabled = None;
            }
            match state {
                FeedbackState::Finished => control_group.reset(),
                FeedbackState::Fresh(positions, command) => {
                    #[cfg(feature = "host")]
                    if command.is_some() {
                        enabled = Some(true);
                    }
                    *last_feedback = Some(now);
                    control_group.observe(positions, command, cycle, &mut self.window.motion);
                }
                FeedbackState::Unavailable => {
                    control_group.reset();
                    if let Some(last_feedback) = *last_feedback {
                        self.window.maximum_feedback_age =
                            self.window.maximum_feedback_age.max(now - last_feedback);
                    } else {
                        control_groups_without_feedback += 1;
                    }
                }
            }
        }
        self.window.control_groups_without_feedback = self
            .window
            .control_groups_without_feedback
            .max(control_groups_without_feedback);
        if now < self.next_report {
            return;
        }
        self.next_report = now + REPORT_INTERVAL;
        #[cfg(feature = "host")]
        {
            self.window.enabled = enabled;
            self.window.sampled_at_unix_seconds = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_secs());
        }
        // WHY: Drop a report if the log worker falls behind so windows stay bounded.
        let mut report = std::mem::take(&mut self.window);
        report.total.duration += report.motion.duration;
        report.total.travel += report.motion.travel;
        self.window.total = report.total;
        let _ = self.reports.try_send(report);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "host")]
    #[test]
    fn metric_file_keeps_the_queued_samples_timestamp() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("health.prom");
        Window {
            sampled_at_unix_seconds: 123,
            ..Window::default()
        }
        .write_metrics(&path)?;
        assert!(std::fs::read_to_string(path)?.contains("rua_pi_motor_sample_unixtime 123\n"));
        Ok(())
    }

    #[cfg(feature = "host")]
    #[test]
    fn enabled_tracks_the_latest_cycle_and_preserves_unknown_feedback() -> anyhow::Result<()> {
        let (reports, received) = sync_channel(1);
        let mut diagnostics = Diagnostics {
            reports,
            control_groups: vec![ControlGroup::new(1), ControlGroup::new(1)],
            last_feedback: vec![None; 2],
            next_report: Instant::now() + REPORT_INTERVAL,
            window: Window::default(),
        };
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("health.prom");
        let holding = || FeedbackState::Fresh(&[0.0], Some(&[0.0]));
        let idle = || FeedbackState::Fresh(&[0.0], None);
        diagnostics.observe(Duration::ZERO, false, [holding(), idle()].into_iter());
        for (states, expected) in [
            ([idle(), idle()], Some("rua_pi_motor_enabled 0")),
            ([idle(), holding()], Some("rua_pi_motor_enabled 1")),
            (
                [holding(), FeedbackState::Unavailable],
                Some("rua_pi_motor_enabled 1"),
            ),
            ([FeedbackState::Unavailable, idle()], None),
            ([idle(), FeedbackState::Finished], None),
        ] {
            diagnostics.next_report = Instant::now();
            diagnostics.observe(Duration::ZERO, false, states.into_iter());
            received.try_recv()?.write_metrics(&path)?;
            let contents = std::fs::read_to_string(&path)?;
            assert_eq!(
                contents
                    .lines()
                    .find(|line| line.starts_with("rua_pi_motor_enabled ")),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn dropped_windows_preserve_counters_without_replaying_recent_motion() -> anyhow::Result<()> {
        let (reports, received) = sync_channel(1);
        let mut diagnostics = Diagnostics {
            reports,
            control_groups: vec![ControlGroup::new(1)],
            last_feedback: vec![None],
            next_report: Instant::now() + REPORT_INTERVAL,
            window: Window::default(),
        };
        let interval = Duration::from_millis(100);
        let observe = |diagnostics: &mut Diagnostics, position| {
            diagnostics.observe(
                interval,
                false,
                [FeedbackState::Fresh(&[position], None)].into_iter(),
            );
        };
        observe(&mut diagnostics, 0.0);
        for position in [0.25, 0.75] {
            diagnostics.next_report = Instant::now();
            observe(&mut diagnostics, position);
        }
        let first = received.try_recv()?;
        assert_eq!(first.total.duration, interval);
        assert_eq!(first.total.travel, 0.25);

        diagnostics.next_report = Instant::now();
        observe(&mut diagnostics, 0.75);
        let idle = received.try_recv()?;
        assert_eq!(idle.total.duration, interval * 2);
        assert_eq!(idle.total.travel, 0.75);
        assert_eq!(idle.motion.duration, Duration::ZERO);
        assert_eq!(idle.motion.travel, 0.0);
        Ok(())
    }

    #[test]
    fn a_report_captures_deadline_misses_and_stale_feedback() -> anyhow::Result<()> {
        let (reports, received) = sync_channel(1);
        let now = Instant::now();
        let mut diagnostics = Diagnostics {
            reports,
            control_groups: (0..4).map(|_| ControlGroup::new(0)).collect(),
            last_feedback: vec![
                now.checked_sub(Duration::from_secs(10)),
                now.checked_sub(Duration::from_secs(1)),
                None,
                None,
            ],
            next_report: now,
            window: Window::default(),
        };
        diagnostics.next_report = now + REPORT_INTERVAL;
        diagnostics.observe(
            Duration::ZERO,
            false,
            [
                FeedbackState::Finished,
                FeedbackState::Unavailable,
                FeedbackState::Fresh(&[], None),
                FeedbackState::Unavailable,
            ]
            .into_iter(),
        );
        diagnostics.next_report = now;
        let late_cycle = Duration::from_millis(150);
        diagnostics.observe(
            late_cycle,
            true,
            [
                FeedbackState::Finished,
                FeedbackState::Unavailable,
                FeedbackState::Fresh(&[], None),
                FeedbackState::Fresh(&[], None),
            ]
            .into_iter(),
        );
        let report = received.try_recv()?;
        assert_eq!(report.deadline_misses, 1);
        assert_eq!(report.longest_cycle, late_cycle);
        assert!(report.maximum_feedback_age >= Duration::from_secs(1));
        assert!(report.maximum_feedback_age < Duration::from_secs(10));
        assert_eq!(report.control_groups_without_feedback, 1);
        assert_eq!(diagnostics.window.deadline_misses, 0);
        Ok(())
    }
}
