use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_rua_server::profile::discovery::load_registered_profile;
use hebbian_rua_server::profile::{RobotProfile, load_robot_profile};
use hebbian_rua_so101::calibration::calibrated_joint_limits;
use hebbian_rua_so101::registration::CONTROL_GROUP_NAME;
use hebbian_rua_so101::selection;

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
                ensure!(
                    self.so101_config_directory.is_none() && self.so101_serial.is_none(),
                    "SO-101 selection options require automatic profile selection"
                );
            }
            return Ok(profile);
        }
        let selected = selection::select_connected(
            self.so101_config_directory.as_deref(),
            self.so101_serial.as_deref(),
        )?;
        let profile = load_registered_profile(&selected, profile_directory)?;
        let settings = profile
            .feetech()
            .context("Selected SO-101 profile has no Feetech settings")?;
        if let Some(path) = selection::install_local_calibration(&selected, settings)? {
            eprintln!("Installed calibration {}", path.display());
        }
        eprintln!(
            "Selected SO-101 {} on {}",
            selected.controller.serial.as_str(),
            selected.controller.port
        );
        Ok(profile)
    }

    pub(crate) fn registered_remote_profile(
        &self,
        profile_directory: &Path,
    ) -> anyhow::Result<(RobotProfile, tempfile::TempDir)> {
        let registered = selection::select_remote(
            self.so101_config_directory.as_deref(),
            self.so101_serial
                .as_deref()
                .context("Missing SO-101 serial")?,
        )?;
        let profile = load_registered_profile(&registered, profile_directory)?;
        let settings = profile
            .feetech()
            .context("Registered SO-101 profile has no Feetech settings")?;
        let calibration_root = selection::snapshot_calibration(&registered, settings)?;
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
        Ok(Some(calibrated_joint_limits(
            settings,
            CONTROL_GROUP_NAME,
            calibration_root.path(),
        )?))
    }
}

pub(crate) fn print_discovered(config_directory: Option<&Path>) -> anyhow::Result<()> {
    let matches = selection::discover(config_directory)?;
    println!("{}", serde_json::to_string_pretty(&matches)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use hebbian_rua_server::profile::{RobotProfile, load_robot_profile_with_fragments};
    use hebbian_rua_so101::SO101_JOINT_NAMES;

    use super::SelectionArguments;
    use hebbian_rua_so101::calibration::load_calibration;

    struct Registry(tempfile::TempDir);

    impl Registry {
        fn with_arm(model_variant: &str) -> Self {
            let root = tempfile::tempdir().unwrap();
            let arm = root.path().join("arms/ARM_A");
            std::fs::create_dir_all(&arm).unwrap();
            std::fs::write(
                arm.join("setup.toml"),
                format!("serial = \"ARM_A\"\nmodel_variant = \"{model_variant}\"\n[motor_ids]\nshoulder_pan = 1\nshoulder_lift = 2\nelbow_flex = 3\nwrist_flex = 4\nwrist_roll = 5\ngripper = 6\n"),
            )
            .unwrap();
            let calibration: serde_json::Map<String, serde_json::Value> = SO101_JOINT_NAMES
                .into_iter()
                .chain(["gripper"])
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
                so101_config_directory: Some(self.0.path().to_owned()),
                so101_serial: Some("ARM_A".to_owned()),
            }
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
        let registry = Registry::with_arm("soft-gripper-camera");
        let selection = registry.selection();
        let (profile, original) = selection.registered_remote_profile(&profiles())?;
        assert_eq!(profile.feetech().unwrap().ports["arm"], "remote");
        let source = registry.0.path().join("arms/ARM_A/calibration.json");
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
        std::fs::write(source, "{}")?;
        assert!(selection.registered_remote_profile(&profiles()).is_err());
        Ok(())
    }

    fn simulated_camera_arm() -> RobotProfile {
        load_robot_profile_with_fragments(
            &profiles(),
            "so101-sim-only-no-real-arm",
            &["so101-soft-gripper-camera-assembly"],
        )
        .unwrap()
    }

    #[test]
    fn a_stand_in_arm_stops_where_the_registered_arm_does() {
        let registry = Registry::with_arm("soft-gripper-camera");
        let profile = simulated_camera_arm();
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
        let registry = Registry::with_arm("stock");
        let profile = simulated_camera_arm();
        let error = registry
            .selection()
            .mirrored_arm_joint_limits(&profile, &profiles())
            .unwrap_err();
        assert!(error.to_string().contains("is set up as"), "{error:#}");
    }
}
