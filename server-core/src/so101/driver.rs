#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "This adapter translates control-loop operations to the standalone hardware driver."
)]

use std::borrow::Cow;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, ensure};
use serde::Deserialize;

use crate::config::{ControllerConfig, ControllerConfigInput, FeetechConfig};
use crate::guard::{self, GuardOutcome, GuardedArm, GuardedPlant};
use crate::plant::{
    CommunicationFailure, Feedback, Plant, PlantWritePermit, Reconnection, RecoveryObservation,
};
pub use hebbian_so101::driver::{BusTiming, SerialBus, ServoBus, Servos, StateBlock};
use hebbian_so101::telemetry as hardware;

pub(crate) fn server_error(error: anyhow::Error) -> anyhow::Error {
    if error.is::<hardware::CommunicationFailure>() {
        let message = error.to_string();
        error.context(CommunicationFailure(message))
    } else {
        error
    }
}

impl From<hardware::Feedback> for Feedback {
    fn from(feedback: hardware::Feedback) -> Self {
        Self {
            positions: feedback.positions,
            velocities: feedback.velocities,
            efforts: feedback.efforts,
            temperatures_celsius: feedback.temperatures_celsius,
            voltages_volts: feedback.voltages_volts,
            environment_confirmations: feedback.environment_confirmations,
            gripper_angle: feedback.gripper_angle,
            fault: feedback.fault,
        }
    }
}

impl From<Feedback> for hardware::Feedback {
    fn from(feedback: Feedback) -> Self {
        Self {
            positions: feedback.positions,
            velocities: feedback.velocities,
            efforts: feedback.efforts,
            temperatures_celsius: feedback.temperatures_celsius,
            voltages_volts: feedback.voltages_volts,
            environment_confirmations: feedback.environment_confirmations,
            gripper_angle: feedback.gripper_angle,
            fault: feedback.fault,
        }
    }
}

impl From<hardware::RecoveryObservation> for RecoveryObservation {
    fn from(observation: hardware::RecoveryObservation) -> Self {
        Self {
            feedback: observation.feedback.into(),
            motor_torque: observation.motor_torque,
            health_issue: observation.health_issue,
        }
    }
}

impl<B: ServoBus> Plant for Servos<B> {
    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        // INVARIANT: Move buffers across the boundary and return them even when a read fails.
        let mut hardware_feedback = std::mem::take(feedback).into();
        let result = Servos::read_feedback_into(self, &mut hardware_feedback).map_err(server_error);
        *feedback = hardware_feedback.into();
        result
    }

    fn observe_recovery(&mut self) -> anyhow::Result<RecoveryObservation> {
        Servos::observe_recovery(self)
            .map(Into::into)
            .map_err(server_error)
    }

    fn hold_recovery(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<RecoveryObservation> {
        Servos::hold_recovery(self)
            .map(Into::into)
            .map_err(server_error)
    }

    fn enable_recovery(
        &mut self,
        _permit: &PlantWritePermit,
        drift_limit_radians: f64,
    ) -> anyhow::Result<RecoveryObservation> {
        Servos::enable_recovery(self, drift_limit_radians)
            .map(Into::into)
            .map_err(server_error)
    }

    fn command(
        &mut self,
        _permit: &PlantWritePermit,
        positions: &[f64],
        _seconds: f64,
    ) -> anyhow::Result<()> {
        Servos::command(self, positions).map_err(server_error)
    }

    fn command_gripper(&mut self, _permit: &PlantWritePermit, angle: f64) -> anyhow::Result<()> {
        Servos::command_gripper(self, angle).map_err(server_error)
    }

    fn preflight(&mut self) -> anyhow::Result<()> {
        Servos::preflight(self).map_err(server_error)
    }

    fn enable(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        Servos::enable(self).map_err(server_error)
    }

    fn release(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        Servos::release(self).map_err(server_error)
    }

    fn reconnect(&mut self) -> Reconnection {
        match Servos::reconnect(self) {
            hardware::Reconnection::Waiting => Reconnection::Waiting,
            hardware::Reconnection::Restored => Reconnection::Restored,
            hardware::Reconnection::Failed(error) => Reconnection::Failed(server_error(error)),
        }
    }
}

pub const FEETECH_BACKEND_NAME: &str = "feetech";

pub type HardwarePlant = GuardedPlant<Servos<SerialBus>>;

fn validate_feetech_bus(input: &ControllerConfigInput, bus: &FeetechConfig) -> anyhow::Result<()> {
    ensure!(
        input.guard.is_some() && input.enable_checks.is_some(),
        "A Feetech arm needs the guard and the enable checks configured"
    );
    ensure!(
        bus.joints.len() == input.joint_count,
        "The Feetech bus needs one motor per joint"
    );
    bus.validate()
}

fn hardware_bus(config: &ControllerConfig) -> anyhow::Result<Cow<'_, FeetechConfig>> {
    let bus = if let Some(bus) = &config.feetech {
        Cow::Borrowed(bus)
    } else {
        let backend = config
            .backend
            .as_ref()
            .filter(|backend| backend.name == FEETECH_BACKEND_NAME)
            .context("This command needs a Feetech backend")?;
        Cow::Owned(
            FeetechConfig::deserialize(&backend.settings).context("Invalid Feetech settings")?,
        )
    };
    validate_feetech_bus(config, &bus)?;
    Ok(bus)
}

pub fn validate_hardware_config(config: &ControllerConfig) -> anyhow::Result<()> {
    hardware_bus(config).map(|_| ())
}

pub fn open_servos(config: &ControllerConfig) -> anyhow::Result<Servos<SerialBus>> {
    Servos::open(hardware_bus(config)?.into_owned())
}

pub fn open_hardware_plant(
    config: &ControllerConfig,
    config_path: &Path,
) -> anyhow::Result<HardwarePlant> {
    let servos = open_servos(config).map_err(|error| {
        let unavailable_port = error
            .downcast_ref::<serialport::Error>()
            .is_some_and(|error| {
                matches!(
                    error.kind(),
                    serialport::ErrorKind::Io(
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::TimedOut
                    )
                )
            });
        if unavailable_port || guard::serial_bus_may_be_busy(&error) {
            let message = error.to_string();
            error.context(CommunicationFailure(message))
        } else {
            error
        }
    })?;
    let guard_config_path = config.guard.as_ref().map(|_| config_path);
    Ok(GuardedPlant::new(servos, guard_config_path))
}

#[must_use]
pub fn hardware_bus_timing(plant: &HardwarePlant) -> &BusTiming {
    plant.inner().bus().timing()
}

pub fn run_hardware_guard(
    config: &ControllerConfig,
    controller_pid: u32,
    heartbeats: impl Read + Send + 'static,
) -> anyhow::Result<GuardOutcome> {
    let bus = hardware_bus(config)?.into_owned();
    guard::guard(config, controller_pid, heartbeats, || {
        Servos::open(bus.clone())
    })
}

impl GuardedArm for Servos<SerialBus> {
    fn read(&mut self) -> anyhow::Result<(Feedback, Vec<bool>)> {
        let feedback = Plant::read_feedback(self)?;
        let torque = self.torque_enabled()?;
        Ok((feedback, torque))
    }

    fn release(&mut self) -> anyhow::Result<()> {
        Servos::release(self).map_err(crate::so101::driver::server_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TEST_CONFIG;

    fn validate_feetech_config_formats(
        legacy: serde_json::Value,
        expected_valid: bool,
        case: &str,
    ) {
        let mut named = legacy.clone();
        named["backend"] = serde_json::json!({
            "name": FEETECH_BACKEND_NAME,
            "settings": named["feetech"].take(),
        });
        for (format, config) in [("legacy", legacy), ("named", named)] {
            let config = ControllerConfig::parse(&config.to_string()).unwrap();
            assert_eq!(
                validate_hardware_config(&config).is_ok(),
                expected_valid,
                "{format}: {case}"
            );
        }
    }

    fn feetech_config_json() -> serde_json::Value {
        let motor = |id: u8, sign: i32| {
            serde_json::json!({
                "id": id, "sign": sign, "offset_radians": 0.0,
                "calibration": {"homing_offset": 0, "range_min": 500, "range_max": 3500},
                "expected_gains": {"p": 16, "i": 0, "d": 32}
            })
        };
        let mut config = serde_json::from_str::<serde_json::Value>(TEST_CONFIG).unwrap();
        config["feetech"] = serde_json::json!({
            "port": "unused", "joints": [motor(1, 1), motor(2, -1)], "gripper": null,
            "passive_motor_ids": [], "max_temperature_celsius": 65.0,
            "min_voltage_volts": 10.5, "max_voltage_volts": 13.0
        });
        config["guard"] = serde_json::json!({
            "heartbeat_timeout_seconds": 0.5, "poll_seconds": 0.1, "hold_limit_seconds": 60.0
        });
        config["enable_checks"] = serde_json::json!({
            "preflight_drift_limit_radians": 0.02, "enable_drift_limit_radians": 0.05
        });
        config
    }

    #[test]
    fn a_feetech_configuration_with_its_guard_and_checks_is_accepted() {
        validate_feetech_config_formats(feetech_config_json(), true, "valid settings");
    }

    #[test]
    fn a_feetech_arm_without_its_guard_or_enable_checks_is_refused() {
        for missing in ["guard", "enable_checks"] {
            let mut config = feetech_config_json();
            config[missing] = serde_json::Value::Null;
            validate_feetech_config_formats(config, false, missing);
        }
    }

    #[test]
    fn a_feetech_section_with_a_bad_motor_or_range_is_refused() {
        let mut wrong_count = feetech_config_json();
        wrong_count["feetech"]["joints"]
            .as_array_mut()
            .unwrap()
            .pop();
        let mut bad_sign = feetech_config_json();
        bad_sign["feetech"]["joints"][0]["sign"] = serde_json::json!(2);
        let mut bad_range = feetech_config_json();
        bad_range["feetech"]["joints"][0]["calibration"]["range_min"] = serde_json::json!(4000);
        let mut bad_voltage = feetech_config_json();
        bad_voltage["feetech"]["min_voltage_volts"] = serde_json::json!(14.0);
        for (name, config) in [
            ("motor count", wrong_count),
            ("sign", bad_sign),
            ("range", bad_range),
            ("voltage", bad_voltage),
        ] {
            validate_feetech_config_formats(config, false, name);
        }
    }

    #[test]
    fn hardware_observations_reach_the_server_without_losing_health_evidence() {
        let observation = hardware::RecoveryObservation {
            feedback: hardware::Feedback {
                positions: vec![0.25],
                velocities: vec![0.1],
                efforts: vec![12.0],
                temperatures_celsius: vec![40.0, 42.0],
                voltages_volts: vec![12.0, 11.9],
                environment_confirmations: vec![hardware::EnvironmentConfirmation {
                    motor_id: 6,
                    temperature_celsius: 70.0,
                    voltage_volts: 10.0,
                    status: 4,
                    packet_status: 1,
                }],
                gripper_angle: Some(0.75),
                fault: Some("temperature".into()),
            },
            motor_torque: vec![(1, true), (6, false)],
            health_issue: Some("Motor torque changed".into()),
        };
        let server: RecoveryObservation = observation.into();
        assert_eq!(server.motor_torque, [(1, true), (6, false)]);
        assert_eq!(server.health_issue.as_deref(), Some("Motor torque changed"));
        let feedback = server.feedback;
        assert_eq!(feedback.positions, [0.25]);
        assert_eq!(feedback.velocities, [0.1]);
        assert_eq!(feedback.efforts, [12.0]);
        assert_eq!(feedback.temperatures_celsius, [40.0, 42.0]);
        assert_eq!(feedback.voltages_volts, [12.0, 11.9]);
        assert_eq!(feedback.gripper_angle, Some(0.75));
        assert_eq!(feedback.fault.as_deref(), Some("temperature"));
        let confirmation = &feedback.environment_confirmations[0];
        assert_eq!(
            (
                confirmation.motor_id,
                confirmation.status,
                confirmation.packet_status
            ),
            (6, 4, 1)
        );
        assert_eq!(
            (confirmation.temperature_celsius, confirmation.voltage_volts),
            (70.0, 10.0)
        );
    }

    #[test]
    fn a_disappearing_startup_port_is_a_communication_failure() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = feetech_config_json();
        config["feetech"]["port"] = serde_json::json!(directory.path().join("missing-tty"));
        let config = ControllerConfig::parse(&config.to_string())?;
        let failure = open_hardware_plant(&config, Path::new("unused-config.json"))
            .err()
            .context("Opening a missing serial port should fail")?;
        assert!(failure.is::<CommunicationFailure>(), "{failure:#}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_startup_bus_that_opens_but_has_no_motor_replies_can_retry() -> anyhow::Result<()> {
        use serialport::SerialPort;

        let (_silent_motor_bus, adapter) = serialport::TTYPort::pair()?;
        let path = adapter.name().context("Missing pseudo-terminal path")?;
        drop(adapter);
        let mut config = feetech_config_json();
        config["feetech"]["port"] = serde_json::json!(path);
        let config = ControllerConfig::parse(&config.to_string())?;
        let mut hardware = open_hardware_plant(&config, Path::new("unused-config.json"))?;
        let failure = hardware
            .preflight()
            .err()
            .context("Expected a motor timeout")?;
        assert!(failure.is::<CommunicationFailure>(), "{failure:#}");
        Ok(())
    }

    #[test]
    fn bus_failures_remain_reconnectable_and_configuration_errors_do_not() {
        let failure = anyhow::Error::new(hardware::CommunicationFailure("no reply".into()))
            .context("Reading joint state");
        let failure = server_error(failure);
        assert!(failure.is::<CommunicationFailure>());
        assert!(failure.is::<hardware::CommunicationFailure>());
        assert!(format!("{failure:#}").contains("no reply"));
        let configuration_error = server_error(anyhow::anyhow!("Gains differ"));
        assert!(!configuration_error.is::<CommunicationFailure>());
    }
}
