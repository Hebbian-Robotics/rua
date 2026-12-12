#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "This adapter translates control-loop operations to the standalone hardware driver."
)]

use std::io::{self, Read};
use std::path::Path;

use anyhow::ensure;

use crate::plant::{ServoPlant, controller_error};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::guard::{self, GuardOutcome, GuardedArm, GuardedPlant};
use hebbian_rua_controller::plant::{CommunicationFailure, Feedback, Plant};
use hebbian_so101::config::FeetechConfig;
pub use hebbian_so101::driver::BusTiming;
use hebbian_so101::driver::{SerialBus, Servos};

fn serial_bus_may_be_busy(error: &anyhow::Error) -> bool {
    let retryable_io_kind = |kind| {
        matches!(
            kind,
            io::ErrorKind::WouldBlock | io::ErrorKind::ResourceBusy
        )
    };
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| retryable_io_kind(error.kind()))
        || error
            .downcast_ref::<serialport::Error>()
            .is_some_and(|error| match error.kind() {
                // WHY: serialport also maps failures to acquire exclusivity to NoDevice.
                serialport::ErrorKind::NoDevice => true,
                serialport::ErrorKind::Io(kind) => retryable_io_kind(kind),
                serialport::ErrorKind::InvalidInput | serialport::ErrorKind::Unknown => false,
            })
}

pub type HardwarePlant = GuardedPlant<ServoPlant<SerialBus>>;

fn hardware_bus(config: &ControllerConfig) -> anyhow::Result<FeetechConfig> {
    ensure!(
        config.guard.is_some(),
        "A Feetech arm needs the guard configured"
    );
    crate::config::feetech_settings(config)
}

pub fn validate_hardware_config(config: &ControllerConfig) -> anyhow::Result<()> {
    hardware_bus(config).map(|_| ())
}

fn open_servos(config: &ControllerConfig) -> anyhow::Result<Servos<SerialBus>> {
    Servos::open(hardware_bus(config)?)
}

const SERVO_TUNING_REGISTERS: &[&str] = &[
    "p_coefficient",
    "i_coefficient",
    "d_coefficient",
    "acceleration",
    "maximum_acceleration",
    "acceleration_multiplier",
    "minimum_startup_force",
    "cw_dead_zone",
    "ccw_dead_zone",
    "return_delay_time",
    "torque_limit",
    "max_torque_limit",
    "protective_torque",
    "overload_torque",
    "protection_current",
    "protection_time",
    "goal_speed",
    "maximum_velocity_limit",
    "operating_mode",
    "unloading_condition",
];

pub struct HardwareInspection<'a> {
    pub motor_ids: &'a [u8],
    pub registers: Vec<(String, Result<Vec<i64>, String>)>,
    pub feedback: Feedback,
    pub bus_timing: &'a BusTiming,
}

pub fn inspect_hardware(
    config: &ControllerConfig,
    report: impl FnOnce(HardwareInspection<'_>),
) -> anyhow::Result<()> {
    let servos = open_servos(config).map_err(|error| {
        if serial_bus_may_be_busy(&error) {
            error.context("A running RUA server or another process may be holding the serial port")
        } else {
            error
        }
    })?;
    let mut plant = ServoPlant::new(servos);
    plant.preflight()?;
    let feedback = plant.read_feedback()?;
    let registers = plant.servos.dump_registers(SERVO_TUNING_REGISTERS);
    report(HardwareInspection {
        motor_ids: plant.servos.driven_ids(),
        registers,
        feedback,
        bus_timing: plant.servos.bus().timing(),
    });
    Ok(())
}

pub fn release_hardware(config: &ControllerConfig) -> anyhow::Result<()> {
    open_servos(config)?.release()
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
        if unavailable_port || serial_bus_may_be_busy(&error) {
            let message = error.to_string();
            error.context(CommunicationFailure(message))
        } else {
            error
        }
    })?;
    let guard_config_path = config.guard.as_ref().map(|_| config_path);
    Ok(GuardedPlant::new(
        ServoPlant::new(servos),
        guard_config_path,
    ))
}

#[must_use]
pub fn hardware_bus_timing(plant: &HardwarePlant) -> &BusTiming {
    plant.inner().servos.bus().timing()
}

pub fn run_hardware_guard(
    config: &ControllerConfig,
    controller_pid: u32,
    heartbeats: impl Read + Send + 'static,
) -> anyhow::Result<GuardOutcome> {
    let bus = hardware_bus(config)?;
    guard::guard(config, controller_pid, heartbeats, || {
        Servos::open(bus.clone()).map(ServoPlant::new)
    })
}

impl GuardedArm for ServoPlant<SerialBus> {
    fn bus_may_be_busy(error: &anyhow::Error) -> bool {
        serial_bus_may_be_busy(error)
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

    fn feetech_formats(legacy: serde_json::Value) -> [(&'static str, serde_json::Value); 2] {
        let mut named = legacy.clone();
        named["backend"] = serde_json::json!({
            "name": FEETECH_BACKEND_NAME,
            "settings": named["feetech"].take(),
        });
        [("legacy", legacy), ("named", named)]
    }

    fn validate_feetech_config_formats(
        legacy: serde_json::Value,
        expected_valid: bool,
        case: &str,
    ) {
        for (format, config) in feetech_formats(legacy) {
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
    fn assigning_a_serial_port_preserves_the_calibrated_bus_and_config_format() -> anyhow::Result<()>
    {
        for (format, config) in feetech_formats(feetech_config_json()) {
            let mut input = ControllerConfig::parse(&config.to_string())?.into_input();
            let mut expected = crate::config::settings(&input)?;
            expected.port = "assigned-port".into();
            crate::config::resolve_port(&mut input, |_| Ok("assigned-port".into()))?;

            let stored = serde_json::to_string(&input)?;
            let loaded = ControllerConfig::parse(&stored)?;
            assert_eq!(loaded.feetech.is_some(), format == "legacy");
            assert_eq!(loaded.backend.is_some(), format == "named");
            assert_eq!(
                serde_json::to_value(hardware_bus(&loaded)?)?,
                serde_json::to_value(expected)?
            );
        }
        Ok(())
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
        let failure = controller_error(failure);
        assert!(failure.is::<CommunicationFailure>());
        assert!(failure.is::<hardware::CommunicationFailure>());
        assert!(format!("{failure:#}").contains("no reply"));
        let configuration_error = controller_error(anyhow::anyhow!("Gains differ"));
        assert!(!configuration_error.is::<CommunicationFailure>());
    }
}
