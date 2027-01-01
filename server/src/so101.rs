mod enrollment;

pub(crate) use enrollment::{
    PROFILE_ASSETS, connected_enrollment, paired_configuration, validate_enrollment,
    verify_configuration, verify_local_setup,
};

use std::path::Path;

use anyhow::{Context, ensure};
use hebbian_contracts::ControllerConfigInput;
use hebbian_rua_controller::hardware::profile::HardwareProfile;
use hebbian_rua_server::profile::discovery::load_registered_profile;
use hebbian_rua_server::profile::{JointLimitSource, RobotProfile, controller_config_input};
use hebbian_rua_so101::registration::CONTROL_GROUP_NAME;
use hebbian_rua_so101::{So101Profile, selection};

pub(crate) struct RegisteredArmSelection<'a> {
    pub(crate) registry_directory: Option<&'a Path>,
    pub(crate) serial: &'a str,
}

impl RegisteredArmSelection<'_> {
    pub(crate) fn configuration(
        &self,
        profile_directory: &Path,
    ) -> anyhow::Result<ControllerConfigInput> {
        let (robot, snapshot) = self.registered_remote_profile(profile_directory)?;
        controller_config_input(
            &robot,
            CONTROL_GROUP_NAME,
            JointLimitSource::Calibration,
            Some(snapshot.path()),
        )
    }

    pub(crate) fn registered_remote_profile(
        &self,
        profile_directory: &Path,
    ) -> anyhow::Result<(RobotProfile, tempfile::TempDir)> {
        let registered = selection::select_remote(self.registry_directory, self.serial)?;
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
    ) -> anyhow::Result<Vec<(f64, f64)>> {
        let [group] = profile.control_groups.as_slice() else {
            anyhow::bail!("Mirroring a registered SO-101 needs a profile with one arm");
        };
        let (registered_profile, calibration_root) =
            self.registered_remote_profile(profile_directory)?;
        ensure!(
            registered_profile.urdf.canonicalize()? == profile.urdf.canonicalize()?,
            "SO-101 {} is set up as {}, but profile {} is for {}",
            self.serial,
            registered_profile.urdf.display(),
            profile.name,
            profile.urdf.display()
        );
        ensure!(
            registered_profile.motion_joint_names(CONTROL_GROUP_NAME)
                == profile.motion_joint_names(group),
            "SO-101 {} and profile {} must use the same joints in the same order",
            self.serial,
            profile.name
        );
        let hardware = registered_profile
            .hardware_profile::<So101Profile>()
            .context("Registered SO-101 profile has no Feetech settings")?;
        let group =
            registered_profile.profile_group(CONTROL_GROUP_NAME, Some(calibration_root.path()));
        hardware
            .resolve(&group)?
            .calibrated_limits
            .context("Registered SO-101 profile has no calibrated limits")
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use hebbian_contracts::So101Enrollment;
    use hebbian_rua_controller_cloud::assets::install_assets;
    use hebbian_rua_server::profile::{RobotProfile, load_robot_profile_with_fragments};
    use hebbian_rua_so101::SO101_JOINT_NAMES;

    use super::enrollment::{snapshot, verify_configuration};
    use super::{RegisteredArmSelection, paired_configuration, validate_enrollment};
    use crate::controller_bootstrap::PublishedConfiguration;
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

        fn selection(&self) -> RegisteredArmSelection<'_> {
            RegisteredArmSelection {
                registry_directory: Some(self.0.path()),
                serial: "ARM_A",
            }
        }

        fn enrollment(&self) -> anyhow::Result<So101Enrollment> {
            snapshot(
                &"ARM_A".to_owned().try_into().unwrap(),
                &self.0.path().join("arms/ARM_A"),
            )
        }
    }

    fn profiles() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("robots")
    }

    #[test]
    fn enrollment_refuses_partial_calibration_and_local_overrides() -> anyhow::Result<()> {
        for name in [".calibration-pending", "motion.toml", "power.toml"] {
            let registry = Registry::with_arm("stock");
            std::fs::write(registry.0.path().join("arms/ARM_A").join(name), "")?;
            assert!(registry.enrollment().is_err(), "{name}");
        }
        Ok(())
    }

    #[test]
    fn enrollment_requires_a_canonical_matching_setup_and_calibration() -> anyhow::Result<()> {
        let fixture = Registry::with_arm("stock").enrollment()?;
        validate_enrollment(&fixture, &profiles())?;
        for setup in [
            fixture.setup_toml.replace("ARM_A", "ARM_B"),
            fixture
                .setup_toml
                .replace("shoulder_pan = 1", "shoulder_pan = 2"),
            format!("{}# private comment", fixture.setup_toml),
            format!("{}\n[motion]\nmax_joint_speed = 3", fixture.setup_toml),
            " ".repeat(4097),
        ] {
            let invalid = So101Enrollment {
                setup_toml: setup,
                ..fixture.clone()
            };
            assert!(validate_enrollment(&invalid, &profiles()).is_err());
        }
        for calibration in [
            fixture.calibration_json.replace("\"id\":1", "\"id\":6"),
            fixture.calibration_json.replace("3071", "4096"),
            " ".repeat(8193),
        ] {
            let invalid = So101Enrollment {
                calibration_json: calibration,
                ..fixture.clone()
            };
            assert!(validate_enrollment(&invalid, &profiles()).is_err());
        }
        Ok(())
    }

    #[test]
    fn the_controller_checks_the_download_against_the_local_setup() -> anyhow::Result<()> {
        for variant in ["stock", "soft-gripper-camera"] {
            let arm = Registry::with_arm(variant).enrollment()?;
            let mut config = paired_configuration(&arm, &profiles())?;
            config.trace_directory = "/server-only/traces".into();
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("arm.json");
            std::fs::write(&path, serde_json::to_vec(&config)?)?;
            let publication = PublishedConfiguration::load(
                vec![("arm".into(), path)],
                &[("arm".to_owned(), arm.serial.to_string())].into(),
                true,
            )?;
            let assigned = &publication.manifest.control_groups[0];
            let model = publication.model(&assigned.model_digest).unwrap();
            let actual = install_assets(&assigned.config_json, model, directory.path())?;
            assert_eq!(
                actual.trace_directory,
                hebbian_contracts::default_trace_directory()
            );
            verify_configuration(&arm, &actual)?;

            let mut unsafe_config = actual.clone();
            unsafe_config.guard = None;
            assert!(verify_configuration(&arm, &unsafe_config).is_err());
            let mut wrong_port = actual.clone();
            wrong_port.backend.as_mut().unwrap().settings["port"] = "/dev/other".into();
            assert!(verify_configuration(&arm, &wrong_port).is_err());
            let mut changed = arm.clone();
            changed.calibration_json = changed.calibration_json.replace("3071", "3000");
            assert!(verify_configuration(&changed, &actual).is_err());
            let description = urdf_rs::read_file(&actual.urdf)?;
            let meshes = hebbian_rua_controller_cloud::assets::mesh_paths(&description);
            let mesh = directory
                .path()
                .join("assets")
                .join(meshes.first().unwrap());
            let original = std::fs::read(&mesh)?;
            std::fs::write(&mesh, "modified")?;
            assert!(verify_configuration(&arm, &actual).is_err());
            std::fs::write(&mesh, original)?;
            std::fs::write(directory.path().join("assets/profiles/so101.toml"), "")?;
            assert!(verify_configuration(&arm, &actual).is_err());
        }
        Ok(())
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
            .unwrap();
        for (lower, upper) in limits {
            assert!((lower + std::f64::consts::FRAC_PI_2).abs() < 1e-3);
            assert!((upper - std::f64::consts::FRAC_PI_2).abs() < 1e-3);
        }
    }

    #[test]
    fn a_mirror_cannot_apply_calibration_to_reordered_joints() {
        let registry = Registry::with_arm("soft-gripper-camera");
        let mut profile = simulated_camera_arm();
        profile.joint_names.swap(0, 1);
        let error = registry
            .selection()
            .mirrored_arm_joint_limits(&profile, &profiles())
            .unwrap_err();
        assert!(error.to_string().contains("same order"), "{error:#}");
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
