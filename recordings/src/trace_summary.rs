use std::ops::Range;

use hebbian_contracts::UnixNanos;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _};

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MotorTraceSummary {
    pub samples: u64,
    pub timestamped_samples: u64,
    pub first_sample: Option<UnixNanos>,
    pub last_sample: Option<UnixNanos>,
    pub feedback_fault_samples: u64,
    pub maximum_cycle_seconds: f64,
    pub peak_joint_tracking_error_radians: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MotorSample {
    captured_unix_nano: Option<UnixNanos>,
    feedback_fault: Option<String>,
    timings: CycleTiming,
    command: Vec<f64>,
    positions: Vec<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CycleTiming {
    actual_cycle_seconds: f64,
}

impl MotorTraceSummary {
    fn observe(&mut self, sample: MotorSample) {
        self.samples += 1;
        self.feedback_fault_samples += u64::from(sample.feedback_fault.is_some());
        self.maximum_cycle_seconds = self
            .maximum_cycle_seconds
            .max(sample.timings.actual_cycle_seconds);
        if let Some(time) = sample.captured_unix_nano {
            self.timestamped_samples += 1;
            self.first_sample = Some(self.first_sample.map_or(time, |first| first.min(time)));
            self.last_sample = Some(self.last_sample.map_or(time, |last| last.max(time)));
        }
        if sample.command.len() == sample.positions.len() {
            let peak = sample
                .command
                .into_iter()
                .zip(sample.positions)
                .map(|(target, measured)| (target - measured).abs())
                .filter(|error| error.is_finite())
                .reduce(f64::max);
            if let Some(peak) = peak {
                self.peak_joint_tracking_error_radians = Some(
                    self.peak_joint_tracking_error_radians
                        .map_or(peak, |previous| previous.max(peak)),
                );
            }
        }
    }
}

pub async fn summarize_motor_trace(
    mut input: impl AsyncBufRead + Unpin,
    capture_interval: Option<Range<UnixNanos>>,
) -> Result<MotorTraceSummary, crate::Error> {
    let mut summary = MotorTraceSummary::default();
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line).await? > 0 {
        let sample: MotorSample = serde_json::from_slice(&line)?;
        // WHY: Historical segments had no wall clock. Their samples remain useful
        // for segment summaries but cannot be assigned to a run by time.
        if capture_interval.as_ref().is_none_or(|interval| {
            sample
                .captured_unix_nano
                .is_some_and(|time| interval.contains(&time))
        }) {
            summary.observe(sample);
        }
        line.clear();
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_run_uses_only_samples_captured_inside_its_time_window() -> Result<(), crate::Error> {
        let segment = br#"{"timings":{"actualCycleSeconds":0.91},"command":[0.5],"positions":[0],"feedbackFault":"stale"}
{"capturedUnixNano":"100","timings":{"actualCycleSeconds":0.02},"command":[0.5],"positions":[0.25]}
{"capturedUnixNano":"110","timings":{"actualCycleSeconds":0.03},"command":[0.5,0],"positions":[0]}
{"capturedUnixNano":"120","timings":{"actualCycleSeconds":0.8},"command":[0.5],"positions":[0],"feedbackFault":"stale"}
"#;
        let whole_segment = summarize_motor_trace(&segment[..], None).await?;
        assert_eq!(
            (whole_segment.samples, whole_segment.timestamped_samples),
            (4, 3)
        );
        assert_eq!(whole_segment.feedback_fault_samples, 2);
        assert_eq!(
            summarize_motor_trace(&segment[..], Some(UnixNanos(100)..UnixNanos(120))).await?,
            MotorTraceSummary {
                samples: 2,
                timestamped_samples: 2,
                first_sample: Some(UnixNanos(100)),
                last_sample: Some(UnixNanos(110)),
                feedback_fault_samples: 0,
                maximum_cycle_seconds: 0.03,
                peak_joint_tracking_error_radians: Some(0.25),
            },
        );
        Ok(())
    }
}
