//! Implement a powered driver without depending on the RUA server.

pub mod profile;

use hdrhistogram::Histogram;

use crate::config::ControllerConfig;
use crate::control_loop::TrajectoryTracking;
use crate::guard::GuardedControlGroup;
use crate::plant::Plant;

/// One powered control group. The controller and the independent guard open
/// the same device in separate processes using the same validated settings.
pub trait HardwareDriver: Plant + GuardedControlGroup + Sized + 'static {
    const NAME: &'static str;
    const TRACKING: TrajectoryTracking;

    /// Opt into a coordinate mapping implemented by the driver, including its feedback.
    /// Ordinary joint and tool control need no mapping.
    #[must_use]
    fn supports_command_space(_space: &hebbian_contracts::CommandSpace) -> bool {
        false
    }

    /// Reject unsupported configurations without opening a device.
    fn validate(config: &ControllerConfig) -> anyhow::Result<()>;
    /// Acquire exclusive access without changing torque or motion targets.
    fn open(config: &ControllerConfig) -> anyhow::Result<Self>;
    /// Report read-only diagnostics for the check-control-group command.
    fn inspect(config: &ControllerConfig) -> anyhow::Result<()>;
    /// Disable torque without starting a controller.
    fn disable(config: &ControllerConfig) -> anyhow::Result<()>;

    fn bus_timing(&self) -> Option<serde_json::Value> {
        None
    }
}

/// Summarize bus or control-cycle timings using the same units and percentiles.
#[must_use]
pub fn millisecond_percentiles(
    microseconds: &Histogram<u64>,
) -> serde_json::Map<String, serde_json::Value> {
    let milliseconds = |value: u64| std::time::Duration::from_micros(value).as_secs_f64() * 1000.0;
    if microseconds.is_empty() {
        return serde_json::Map::new();
    }
    [
        ("median_ms", microseconds.value_at_quantile(0.5)),
        ("p99_ms", microseconds.value_at_quantile(0.99)),
        ("p999_ms", microseconds.value_at_quantile(0.999)),
        ("max_ms", microseconds.max()),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), milliseconds(value).into()))
    .collect()
}
