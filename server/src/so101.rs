use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_loop::TrajectoryTracking;
use hebbian_rua_server::profile::discovery::load_registered_profile;
use hebbian_rua_server::profile::{RobotProfile, load_robot_profile};
use hebbian_rua_so101::calibration::{calibrated_joint_limits, lerobot_calibration_root};
use hebbian_rua_so101::discovery::{self, ControllerSerial};
use hebbian_rua_so101::driver::{self, HardwareInspection, HardwarePlant};
use hebbian_rua_so101::registry::{CalibrationInstallation, install_calibration};

use crate::timing::bus_timing_json;

impl crate::HardwareDriver for HardwarePlant {
    const NAME: &'static str = hebbian_rua_so101::FEETECH_BACKEND_NAME;
    const TRACKING: TrajectoryTracking = TrajectoryTracking::SlowOnLag;

    fn validate(config: &ControllerConfig) -> anyhow::Result<()> {
        driver::validate_hardware_config(config)
    }

    fn open(config: &ControllerConfig) -> anyhow::Result<Self> {
        driver::open_hardware_plant(config)
    }

    fn inspect(config: &ControllerConfig) -> anyhow::Result<()> {
        driver::inspect_hardware(config, print_inspection)
    }

    fn disable(config: &ControllerConfig) -> anyhow::Result<()> {
        driver::release_hardware(config)
    }

    fn bus_timing(&self) -> Option<serde_json::Value> {
        Some(bus_timing_json(driver::hardware_bus_timing(self)))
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

fn print_inspection(inspection: HardwareInspection<'_>) {
    let HardwareInspection {
        motor_ids,
        registers,
        feedback,
        bus_timing,
    } = inspection;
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
            "bus": bus_timing_json(bus_timing),
        })
    );
}

#[derive(clap::Args, Default)]
pub(crate) struct SelectionArguments {
    #[arg(
        long,
        help = "Local SO-101 config checkout containing arms/<USB-serial>/{setup.toml,calibration.json}. Default: `$SO101_SETUP_DIRECTORY`, else `$XDG_CONFIG_HOME/so101-setup`"
    )]
    pub(crate) so101_config_directory: Option<PathBuf>,
    #[arg(
        long,
        help = "Select one connected USB adapter when several arms are registered"
    )]
    pub(crate) so101_serial: Option<String>,
}

impl SelectionArguments {
    fn directory(&self) -> anyhow::Result<PathBuf> {
        self.so101_config_directory
            .clone()
            .map_or_else(hebbian_rua_so101::setup::default_arm_config_directory, Ok)
    }

    fn require_explicit_profile(&self) -> anyhow::Result<()> {
        ensure!(
            self.so101_config_directory.is_none() && self.so101_serial.is_none(),
            "SO-101 selection options require automatic profile selection"
        );
        Ok(())
    }

    pub(crate) fn load_profile(
        &self,
        name: &str,
        profile_directory: &Path,
    ) -> anyhow::Result<RobotProfile> {
        if name != "auto" {
            let profile = load_robot_profile(profile_directory, name)?;
            // WHY: On a stand-in or a simulator, `--so101-serial` names the registered arm to
            // mirror, not a controller to select.
            if profile.feetech().is_some() {
                self.require_explicit_profile()?;
            }
            return Ok(profile);
        }
        let matches = discovery::discover(&self.directory()?)?;
        let requested = self
            .so101_serial
            .as_deref()
            .map(ControllerSerial::parse)
            .transpose()?;
        let selected = discovery::select_controller(&matches, requested.as_ref())?;
        let profile = load_registered_profile(&selected, profile_directory)?;
        let settings = profile
            .feetech()
            .context("Selected SO-101 profile has no Feetech settings")?;
        let installation = install_calibration(
            &selected.directory.join("calibration.json"),
            settings,
            &profile.control_groups[0],
            &lerobot_calibration_root(),
        )?;
        match installation {
            CalibrationInstallation::Installed(path) => {
                eprintln!("Installed calibration {}", path.display());
            }
            CalibrationInstallation::Unchanged(_) => {}
            CalibrationInstallation::Conflict(path) => bail!(
                "Local calibration {} differs from the registry. Reconcile the arm's calibration before using automatic selection; existing data was preserved",
                path.display()
            ),
        }
        eprintln!(
            "Selected SO-101 {} on {}",
            selected.controller.serial.as_str(),
            selected.controller.port
        );
        Ok(profile)
    }
}

impl SelectionArguments {
    // WHY: The driver reads LeRobot's directory layout. Give each resolution a private
    // snapshot so limits and motor settings use the same calibration without caching it.
    pub(crate) fn registered_remote_profile(
        &self,
        profile_directory: &Path,
    ) -> anyhow::Result<(RobotProfile, tempfile::TempDir)> {
        let serial = ControllerSerial::parse(
            self.so101_serial
                .as_deref()
                .context("Missing SO-101 serial")?,
        )?;
        let directory = self.directory()?.join("arms").join(serial.as_str());
        let registered = discovery::RegisteredController {
            controller: discovery::UsbController {
                serial,
                // WHY: The remote controller resolves the assigned serial to its local port.
                port: "remote".to_owned(),
            },
            directory,
        };
        let profile = load_registered_profile(&registered, profile_directory)?;
        let calibration_root = tempfile::tempdir()?;
        let settings = profile
            .feetech()
            .context("Registered SO-101 profile has no Feetech settings")?;
        install_calibration(
            &registered.directory.join("calibration.json"),
            settings,
            &profile.control_groups[0],
            calibration_root.path(),
        )?;
        Ok((profile, calibration_root))
    }

    pub(crate) fn mirrored_arm_joint_limits(
        &self,
        profile: &RobotProfile,
        profile_directory: &Path,
    ) -> anyhow::Result<Option<Vec<(f64, f64)>>> {
        let Some(serial) = self.so101_serial.as_deref() else {
            ensure!(
                self.so101_config_directory.is_none(),
                "so101_config_directory for a simulated arm needs mirror_so101_serial"
            );
            return Ok(None);
        };
        ensure!(
            profile.control_groups.len() == 1,
            "Mirroring a registered SO-101 needs a profile with one arm"
        );
        let (registered_profile, calibration_root) =
            self.registered_remote_profile(profile_directory)?;
        ensure!(
            registered_profile.urdf == profile.urdf,
            "SO-101 {} is set up as {}, but profile {} is for {}",
            serial,
            registered_profile.urdf.display(),
            profile.name,
            profile.urdf.display()
        );
        let settings = registered_profile
            .feetech()
            .context("Registered SO-101 profile has no Feetech settings")?;
        let arm_name = &registered_profile.control_groups[0];
        Ok(Some(calibrated_joint_limits(
            settings,
            arm_name,
            calibration_root.path(),
        )?))
    }
}

pub(crate) fn print_discovered(config_directory: Option<&Path>) -> anyhow::Result<()> {
    let directory = config_directory
        .map(Path::to_owned)
        .map_or_else(hebbian_rua_so101::setup::default_arm_config_directory, Ok)?;
    let matches = discovery::discover(&directory)?;
    println!("{}", serde_json::to_string_pretty(&matches)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use hebbian_rua_server::profile::load_robot_profile_with_fragments;

    use super::SelectionArguments;
    use hebbian_rua_so101::calibration::load_calibration;

    struct Registry(PathBuf);

    impl Registry {
        fn with_arm(name: &str, model_variant: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("server-stand-in-arm-{name}-{}", std::process::id()));
            let arm = root.join("arms").join("ARM_A");
            std::fs::create_dir_all(&arm).unwrap();
            std::fs::write(
                arm.join("setup.toml"),
                format!("serial = \"ARM_A\"\nmodel_variant = \"{model_variant}\"\n[motor_ids]\nshoulder_pan = 1\nshoulder_lift = 2\nelbow_flex = 3\nwrist_flex = 4\nwrist_roll = 5\ngripper = 6\n"),
            )
            .unwrap();
            let joints = [
                "shoulder_pan",
                "shoulder_lift",
                "elbow_flex",
                "wrist_flex",
                "wrist_roll",
                "gripper",
            ];
            let calibration: serde_json::Map<String, serde_json::Value> = joints
                .into_iter()
                .zip(1..=6)
                .map(|(joint, motor_id)| {
                    (
                        joint.to_owned(),
                        serde_json::json!({"id": motor_id, "drive_mode": 0, "homing_offset": 0, "range_min": 1023, "range_max": 3071}),
                    )
                })
                .collect();
            std::fs::write(
                arm.join("calibration.json"),
                serde_json::to_string(&calibration).unwrap(),
            )
            .unwrap();
            Self(root)
        }

        fn selection(&self) -> SelectionArguments {
            SelectionArguments {
                so101_config_directory: Some(self.0.clone()),
                so101_serial: Some("ARM_A".to_owned()),
            }
        }
    }

    impl Drop for Registry {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn profiles() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("robots")
    }

    #[test]
    fn a_remote_arm_uses_the_registered_model_and_staged_calibration() -> anyhow::Result<()> {
        let registry = Registry::with_arm("remote", "soft-gripper-camera");
        let selection = registry.selection();
        let (profile, original) = selection.registered_remote_profile(&profiles())?;
        assert_eq!(profile.feetech().unwrap().ports["arm"], "remote");
        let source = registry.0.join("arms/ARM_A/calibration.json");
        let mut calibration: serde_json::Value = serde_json::from_slice(&std::fs::read(&source)?)?;
        calibration["shoulder_pan"]["homing_offset"] = 17.into();
        std::fs::write(&source, serde_json::to_vec(&calibration)?)?;
        let (updated, refreshed) = selection.registered_remote_profile(&profiles())?;
        assert_eq!(
            load_calibration(updated.feetech().unwrap(), "arm", refreshed.path())?[&1]
                .homing_offset,
            17
        );
        assert_eq!(
            load_calibration(profile.feetech().unwrap(), "arm", original.path())?[&1].homing_offset,
            0
        );
        std::fs::write(registry.0.join("arms/ARM_A/calibration.json"), "{}")?;
        assert!(
            registry
                .selection()
                .registered_remote_profile(&profiles())
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn a_stand_in_arm_stops_where_the_registered_arm_does() {
        let registry = Registry::with_arm("mirrored", "soft-gripper-camera");
        let profile = load_robot_profile_with_fragments(
            &profiles(),
            "so101-sim-only-no-real-arm",
            &["so101-soft-gripper-camera-assembly"],
        )
        .unwrap();
        let limits = registry
            .selection()
            .mirrored_arm_joint_limits(&profile, &profiles())
            .unwrap()
            .unwrap();
        for (lower, upper) in limits {
            assert!((lower + std::f64::consts::FRAC_PI_2).abs() < 1e-3);
            assert!((upper - std::f64::consts::FRAC_PI_2).abs() < 1e-3);
        }
    }

    #[test]
    fn an_arm_set_up_as_another_model_cannot_be_mirrored() {
        let registry = Registry::with_arm("stock", "stock");
        let profile = load_robot_profile_with_fragments(
            &profiles(),
            "so101-sim-only-no-real-arm",
            &["so101-soft-gripper-camera-assembly"],
        )
        .unwrap();
        let error = registry
            .selection()
            .mirrored_arm_joint_limits(&profile, &profiles())
            .unwrap_err();
        assert!(error.to_string().contains("is set up as"), "{error:#}");
    }
}
