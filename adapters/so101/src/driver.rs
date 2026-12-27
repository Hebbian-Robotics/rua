#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "This adapter translates control-loop operations to the standalone hardware driver."
)]

use anyhow::ensure;

use crate::plant::{ServoPlant, controller_error};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_loop::TrajectoryTracking;
use hebbian_rua_controller::guard::GuardedControlGroup;
use hebbian_rua_controller::hardware::{HardwareDriver, millisecond_percentiles};
use hebbian_rua_controller::plant::{CommunicationFailure, Feedback, Plant};
use hebbian_so101::config::FeetechConfig;
use hebbian_so101::driver::{SerialBus, SerialPortFailure, Servos, serial_port_failure};

pub type HardwarePlant = ServoPlant<SerialBus>;

fn hardware_bus(config: &ControllerConfig) -> anyhow::Result<FeetechConfig> {
    ensure!(
        config.guard.is_some(),
        "A Feetech arm needs the guard configured"
    );
    crate::config::feetech_settings(config)
}

fn open_servos(config: &ControllerConfig) -> anyhow::Result<Servos<SerialBus>> {
    Servos::open(hardware_bus(config)?)
}

impl HardwareDriver for HardwarePlant {
    const NAME: &'static str = crate::FEETECH_BACKEND_NAME;
    const TRACKING: TrajectoryTracking = TrajectoryTracking::SlowOnLag;

    fn validate(config: &ControllerConfig) -> anyhow::Result<()> {
        hardware_bus(config).map(|_| ())
    }

    fn open(config: &ControllerConfig) -> anyhow::Result<Self> {
        let servos = open_servos(config).map_err(|error| {
            if serial_port_failure(&error).is_some() {
                let message = error.to_string();
                error.context(CommunicationFailure(message))
            } else {
                error
            }
        })?;
        Ok(ServoPlant::new(servos))
    }

    fn disable(config: &ControllerConfig) -> anyhow::Result<()> {
        open_servos(config)?.release()
    }

    fn bus_timing(&self) -> Option<serde_json::Value> {
        let timing = self.servos.bus().timing();
        let mut summary = millisecond_percentiles(&timing.answered_round_trip_microseconds);
        summary.insert(
            "answered".to_owned(),
            timing.answered_round_trip_microseconds.len().into(),
        );
        summary.insert("retries".to_owned(), timing.retries.into());
        summary.insert("failed_requests".to_owned(), timing.failed_requests.into());
        Some(serde_json::Value::Object(summary))
    }

    fn inspect(config: &ControllerConfig) -> anyhow::Result<()> {
        let servos = open_servos(config).map_err(|error| {
            if serial_port_failure(&error) == Some(SerialPortFailure::PossiblyBusy) {
                error.context(
                    "A running RUA server or another process may be holding the serial port",
                )
            } else {
                error
            }
        })?;
        let mut plant = ServoPlant::new(servos);
        plant.preflight()?;
        let feedback = plant.read_feedback()?;
        let registers = plant.servos.inspect_tuning();
        let motor_ids = plant.servos.driven_ids();
        print_register_table(motor_ids, &registers);
        let register_values: serde_json::Map<String, serde_json::Value> = registers
            .into_iter()
            .map(|(name, values)| {
                let value = match values {
                    Ok(values) => serde_json::json!(values),
                    Err(error) => serde_json::json!({ "error": error }),
                };
                (name, value)
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "motor_ids": motor_ids,
                "registers": register_values,
                "positions": feedback.positions,
                "efforts": feedback.efforts,
                "temperatures_celsius": feedback.temperatures_celsius,
                "gripper_angle": feedback.gripper_angle,
                "bus": plant.bus_timing(),
            })
        );
        Ok(())
    }
}

fn print_register_table(ids: &[u8], registers: &[(String, Result<Vec<i64>, String>)]) {
    eprintln!(
        "{:<26}{}",
        "register",
        ids.iter()
            .map(|id| format!("{:>8}", format!("id {id}")))
            .collect::<Vec<String>>()
            .concat()
    );
    for (name, values) in registers {
        match values {
            Ok(values) => eprintln!(
                "{name:<26}{}",
                values
                    .iter()
                    .map(|value| format!("{value:>8}"))
                    .collect::<Vec<String>>()
                    .concat()
            ),
            Err(error) => eprintln!("{name:<26}unreadable: {error}"),
        }
    }
}

impl GuardedControlGroup for ServoPlant<SerialBus> {
    fn bus_may_be_busy(error: &anyhow::Error) -> bool {
        serial_port_failure(error) == Some(SerialPortFailure::PossiblyBusy)
    }

    fn read(&mut self) -> anyhow::Result<(Feedback, Vec<bool>)> {
        let feedback = Plant::read_feedback(self)?;
        let torque = self.servos.torque_enabled()?;
        Ok((feedback, torque))
    }

    fn release(&mut self) -> anyhow::Result<()> {
        self.servos.release().map_err(controller_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FEETECH_BACKEND_NAME, plant::controller_observation};
    use anyhow::Context;
    use hebbian_so101::telemetry as hardware;

    const TEST_CONFIG: &str =
        include_str!("../../../controller/tests/support/minimal_controller.json");

    fn assert_hardware_config(config: &serde_json::Value, expected_valid: bool, case: &str) {
        let config = ControllerConfig::parse(&config.to_string()).unwrap();
        assert_eq!(
            HardwarePlant::validate(&config).is_ok(),
            expected_valid,
            "{case}"
        );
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
        config["backend"] = serde_json::json!({
            "name": FEETECH_BACKEND_NAME,
            "settings": {
                "port": "unused", "joints": [motor(1, 1), motor(2, -1)], "gripper": null,
                "passive_motor_ids": [], "max_temperature_celsius": 65.0,
                "min_voltage_volts": 10.5, "max_voltage_volts": 13.0
            }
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
    fn assigning_a_serial_port_preserves_the_calibrated_bus() -> anyhow::Result<()> {
        let config = feetech_config_json();
        let mut input = ControllerConfig::parse(&config.to_string())?.into_input();
        let mut expected = crate::config::settings(&input)?;
        expected.port = "assigned-port".into();
        crate::config::resolve_port(&mut input, |_| Ok("assigned-port".into()))?;
        let loaded = ControllerConfig::parse(&serde_json::to_string(&input)?)?;
        assert_eq!(
            serde_json::to_value(hardware_bus(&loaded)?)?,
            serde_json::to_value(expected)?
        );
        Ok(())
    }

    #[test]
    fn a_feetech_configuration_with_its_guard_and_checks_is_accepted() {
        assert_hardware_config(&feetech_config_json(), true, "valid settings");
    }

    #[test]
    fn a_feetech_arm_without_its_guard_or_enable_checks_is_refused() {
        for missing in ["guard", "enable_checks"] {
            let mut config = feetech_config_json();
            config[missing] = serde_json::Value::Null;
            assert_hardware_config(&config, false, missing);
        }
    }

    #[test]
    fn a_backend_with_a_bad_motor_or_range_is_refused() {
        let mut wrong_count = feetech_config_json();
        wrong_count["backend"]["settings"]["joints"]
            .as_array_mut()
            .unwrap()
            .pop();
        let mut bad_sign = feetech_config_json();
        bad_sign["backend"]["settings"]["joints"][0]["sign"] = serde_json::json!(2);
        let mut bad_range = feetech_config_json();
        bad_range["backend"]["settings"]["joints"][0]["calibration"]["range_min"] =
            serde_json::json!(4000);
        let mut bad_voltage = feetech_config_json();
        bad_voltage["backend"]["settings"]["min_voltage_volts"] = serde_json::json!(14.0);
        for (name, config) in [
            ("motor count", wrong_count),
            ("sign", bad_sign),
            ("range", bad_range),
            ("voltage", bad_voltage),
        ] {
            assert_hardware_config(&config, false, name);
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
        let server = controller_observation(observation);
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
        config["backend"]["settings"]["port"] =
            serde_json::json!(directory.path().join("missing-tty"));
        let config = ControllerConfig::parse(&config.to_string())?;
        let failure = HardwarePlant::open(&config)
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
        config["backend"]["settings"]["port"] = serde_json::json!(path);
        let config = ControllerConfig::parse(&config.to_string())?;
        let mut hardware = HardwarePlant::open(&config)?;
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
        let failure = controller_error(failure);
        assert!(failure.is::<CommunicationFailure>());
        assert!(failure.is::<hardware::CommunicationFailure>());
        assert!(format!("{failure:#}").contains("no reply"));
        let configuration_error = controller_error(anyhow::anyhow!("Gains differ"));
        assert!(!configuration_error.is::<CommunicationFailure>());
    }
}
