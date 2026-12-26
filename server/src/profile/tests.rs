use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

fn bundled_profiles() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("robots")
}

#[test]
fn an_external_profile_inherits_bundled_defaults_and_resolves_its_own_assets() {
    let directory = scratch_directory();
    let path = directory.join("my-arm.toml");
    std::fs::write(
        &path,
        r#"extends = "so101-sim-only-no-real-arm"
name = "my-arm"
urdf = "custom.urdf"
allowed_collision_pairs = [["first_link", "second_link"]]
"#,
    )
    .unwrap();
    let profile = load_robot_profile(&bundled_profiles(), path.to_str().unwrap()).unwrap();
    assert_eq!(profile.name, "my-arm");
    assert_eq!(profile.urdf, directory.join("custom.urdf"));
    assert!(matches!(profile.driver, Driver::Simulator));
    assert_eq!(
        profile.allowed_collision_pairs,
        [["first_link", "second_link"]]
    );
}

#[test]
fn profile_arm_names_must_be_unique_socket_names() {
    for (control_groups, expected_error) in [
        (r#"["arm", "arm"]"#, "Duplicate control group name"),
        (r#"["arm/other"]"#, "Invalid control group name"),
    ] {
        let path = scratch_directory().join("invalid-arms.toml");
        std::fs::write(
            &path,
            format!(
                "extends = \"so101-sim-only-no-real-arm\"\ncontrol_groups = {control_groups}\n"
            ),
        )
        .unwrap();
        let error = load_robot_profile(&bundled_profiles(), path.to_str().unwrap()).unwrap_err();
        assert!(format!("{error:#}").contains(expected_error));
    }
}

fn scratch_directory() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let directory = std::env::temp_dir().join(format!(
        "hebbian-profile-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn bimanual_hardware_profile() -> PathBuf {
    let path = scratch_directory().join("bimanual.toml");
    std::fs::write(
        &path,
        r#"extends = ["so101", "so101-bimanual-layout"]
name = "bimanual"
[feetech]
ports = { left = "/dev/left", right = "/dev/right" }
calibration_ids = { left = "left", right = "right" }
"#,
    )
    .unwrap();
    path
}

fn profiles_with(name: &str, text: &str) -> PathBuf {
    let directory = scratch_directory().join("robots");
    let profiles = directory.join("so101/profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    for base in ["so101-description", "so101-common", "so101"] {
        let filename = format!("{base}.toml");
        std::fs::copy(
            bundled_profiles().join("so101/profiles").join(&filename),
            profiles.join(filename),
        )
        .unwrap();
    }
    let manifest_path = Path::new("so101/model/robot-assemblies.toml");
    std::fs::create_dir_all(directory.join("so101/model")).unwrap();
    std::fs::copy(
        bundled_profiles().join(manifest_path),
        directory.join(manifest_path),
    )
    .unwrap();
    std::fs::write(profiles.join(format!("{name}.toml")), text).unwrap();
    directory
}

fn write_calibration(root: &Path, calibration_id: &str) {
    let directory = root.join("robots").join("so_follower");
    std::fs::create_dir_all(&directory).unwrap();
    let entries: serde_json::Map<String, serde_json::Value> = (1..=6)
        .map(|id| {
            (
                format!("motor_{id}"),
                serde_json::json!({
                    "id": id, "drive_mode": 0, "homing_offset": 10 * id,
                    "range_min": 1023, "range_max": 3071,
                }),
            )
        })
        .collect();
    std::fs::write(
        directory.join(format!("{calibration_id}.json")),
        serde_json::Value::Object(entries).to_string(),
    )
    .unwrap();
}

#[test]
fn bundled_profiles_resolve_by_name_and_so101_offers_only_hardware_and_simulator_presets() {
    let directory = bundled_profiles();
    let mut runnable_so101_profiles = Vec::new();
    for model in std::fs::read_dir(&directory).unwrap() {
        let model = model.unwrap();
        let profile_directory = model.path().join("profiles");
        if !profile_directory.is_dir() {
            continue;
        }
        for profile in std::fs::read_dir(profile_directory).unwrap() {
            let path = profile.unwrap().path();
            if !path.is_file() || path.extension().is_none_or(|extension| extension != "toml") {
                continue;
            }
            let name = path.file_stem().unwrap().to_str().unwrap();
            let tables = profile_tables(&directory, name, 0)
                .unwrap_or_else(|error| panic!("{}: {error:#}", path.display()));
            if tables.contains_key("name") {
                load_robot_profile(&directory, name)
                    .unwrap_or_else(|error| panic!("{}: {error:#}", path.display()));
                if model.file_name() == "so101" {
                    runnable_so101_profiles.push(name.to_owned());
                }
            }
        }
    }
    runnable_so101_profiles.sort();
    assert_eq!(
        runnable_so101_profiles,
        ["so101", "so101-sim-only-no-real-arm"],
        "Put scenario combinations in their owning example or local configuration"
    );
}

#[test]
fn an_extending_profile_replaces_values_inside_merged_tables() {
    let path = bimanual_hardware_profile();
    let profile = load_robot_profile(&bundled_profiles(), path.to_str().unwrap()).unwrap();
    assert_eq!(profile.control_groups, ["left", "right"]);
    let ports: Vec<&String> = profile.feetech().unwrap().ports.keys().collect();
    assert_eq!(ports, ["left", "right"]);
    assert!((profile.tracking.static_margin_radians - 0.1).abs() < 1e-12);
    assert!(profile.urdf.is_absolute());
}

#[test]
fn the_policy_controller_runs_at_its_own_rate_and_speed() {
    let profile = load_robot_profile_with_fragments(
        &bundled_profiles(),
        "so101-sim-only-no-real-arm",
        &[
            "so101-soft-gripper-camera-assembly",
            "so101-policy-settings",
        ],
    )
    .unwrap();
    let policy = profile.policy.as_ref().unwrap();
    assert_eq!(
        policy.onnx.as_deref(),
        Some(
            bundled_profiles()
                .join("so101/profiles/../../../.cache/so101-policy-assets/policy.onnx")
                .as_path()
        )
    );
    assert_eq!(policy.kind, PolicyKind::So101PoseV1);
    assert!((profile.control.frequency_hertz - 50.0).abs() < 1e-12);
    assert!((profile.motion.max_joint_speed - policy.max_joint_speed).abs() < 1e-12);
}

const POLICY_TABLE_WITHOUT_KIND: &str = r"
reach_deadline_seconds = 8.0
settle_dwell_seconds = 0.1
settled_velocity_radians_per_second = 0.15
preview_lag_seconds = 0.05
stall_seconds = 0.25
";

fn policy_profile(extra: &str) -> anyhow::Result<RobotProfile> {
    let path = scratch_directory().join("policy.toml");
    std::fs::write(
        &path,
        format!(
            "extends = [\"so101-sim-only-no-real-arm\", \"so101-soft-gripper-camera-assembly\"]\n\
             controller = \"policy\"\n{extra}"
        ),
    )
    .unwrap();
    load_robot_profile(&bundled_profiles(), path.to_str().unwrap())
}

#[test]
fn a_learned_profile_selects_its_policy_explicitly() {
    let selected = policy_profile(&format!(
        "[policy]\nkind = \"so101_pose_v1\"\n{POLICY_TABLE_WITHOUT_KIND}"
    ))
    .unwrap();
    assert_eq!(selected.policy.unwrap().kind, PolicyKind::So101PoseV1);

    let missing = policy_profile(&format!("[policy]\n{POLICY_TABLE_WITHOUT_KIND}")).unwrap_err();
    assert!(format!("{missing:#}").contains("kind"), "{missing:#}");
    let unknown = policy_profile(&format!(
        "[policy]\nkind = \"no_such_policy\"\n{POLICY_TABLE_WITHOUT_KIND}"
    ))
    .unwrap_err();
    assert!(
        format!("{unknown:#}").contains("no_such_policy"),
        "{unknown:#}"
    );
}

#[test]
fn a_learned_profile_must_match_the_layout_its_policy_was_made_for() {
    let policy = format!("[policy]\nkind = \"so101_pose_v1\"\n{POLICY_TABLE_WITHOUT_KIND}");
    for (case, layout) in [
        (
            "two control groups",
            "control_groups = [\"left\", \"right\"]\n",
        ),
        (
            "a transformed base",
            "[base_poses.arm]\nposition_meters = [0.0, 0.0, 0.1]\n",
        ),
    ] {
        // WHY: The layout keys must precede the policy table, which would otherwise own them.
        let error = policy_profile(&format!("{layout}{policy}")).unwrap_err();
        assert!(
            format!("{error:#}").contains("so101_pose_v1"),
            "{case}: {error:#}"
        );
    }
}

#[test]
fn a_feetech_arm_takes_its_limits_and_motors_from_its_calibration() {
    let profile = load_robot_profile(&bundled_profiles(), "so101").unwrap();
    let calibration_root = scratch_directory();
    write_calibration(&calibration_root, "arm");
    let config = controller_config(
        &profile,
        "arm",
        JointLimitSource::Calibration,
        &calibration_root,
    )
    .unwrap();
    // INVARIANT: Steps 1023..3071 around the 2047 homing pose are -1/4 .. +1/4 turn.
    let quarter_turn = std::f64::consts::FRAC_PI_2;
    assert!((config.lower_limits[0] + quarter_turn).abs() < 1e-3);
    assert!((config.upper_limits[0] - quarter_turn).abs() < 1e-3);
    let feetech = hebbian_rua_so101::config::settings(&config).unwrap();
    assert_eq!(feetech.joints[2].calibration.homing_offset, 30);
    assert_eq!(feetech.gripper.as_ref().unwrap().motor.id, 6);
    assert_eq!(config.driven_joints.last().unwrap(), "gripper");
    assert!(config.guard.is_some() && config.enable_checks.is_some());
    assert_eq!(config.effort_unit(), Some(EffortUnit::PercentOfRatedLoad));
    let deployed = serde_json::to_value(&config).unwrap();
    assert!(deployed["server"].get("effort_unit").is_none());
}

fn load_profile_tables(tables: &toml::Table) -> anyhow::Result<RobotProfile> {
    let profile = tempfile::NamedTempFile::new()?;
    std::fs::write(profile.path(), toml::to_string(tables)?)?;
    load_robot_profile(&bundled_profiles(), profile.path().to_str().unwrap())
}

fn observer_profile_tables() -> anyhow::Result<toml::Table> {
    let mut tables = profile_tables(&bundled_profiles(), "so101-sim-only-no-real-arm", 0)?;
    tables.extend(toml::from_str::<toml::Table>(
        r#"driver = "backend"
control_groups = ["sensor", "second"]
[backends.sensor]
name = "external_observation"
settings = { endpoint = "SENSOR" }
[backends.second]
name = "fixed_feedback"
settings = { positions_radians = [0, 0, 0, 0, 0], gripper_radians = 0 }
"#,
    )?);
    Ok(tables)
}

#[test]
fn omitting_hardware_sections_preserves_simulator_and_observer_configs() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    for mut tables in [
        profile_tables(&bundled_profiles(), "so101-sim-only-no-real-arm", 0)?,
        observer_profile_tables()?,
    ] {
        let inherited = load_profile_tables(&tables)?;
        tables.remove("enable");
        tables.remove("guard");
        let omitted = load_profile_tables(&tables)?;
        for group in &inherited.control_groups {
            let resolve = |profile: &RobotProfile| {
                controller_config(profile, group, JointLimitSource::Urdf, directory.path())
            };
            let config = resolve(&omitted)?;
            assert!(config.enable_checks.is_none() && config.guard.is_none());
            assert_eq!(
                serde_json::to_value(config)?,
                serde_json::to_value(resolve(&inherited)?)?
            );
        }
    }
    Ok(())
}

#[test]
fn one_powered_or_unknown_backend_requires_both_sections_for_the_profile() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    write_calibration(directory.path(), "arm");
    let mut feetech = profile_tables(&bundled_profiles(), "so101", 0)?;
    let resolve = |profile: &RobotProfile, group: &str| {
        controller_config(
            profile,
            group,
            JointLimitSource::Calibration,
            directory.path(),
        )
    };
    let hardware = resolve(&load_profile_tables(&feetech)?, "arm")?;
    feetech.remove("enable");
    feetech.remove("guard");
    let error = load_profile_tables(&feetech).unwrap_err();
    assert!(
        format!("{error:#}").contains("[enable] and [guard]"),
        "{error:#}"
    );

    let mut mixed = observer_profile_tables()?;
    for name in [hebbian_rua_so101::FEETECH_BACKEND_NAME, "remote_driver"] {
        let mut selection = hardware.backend.clone().unwrap();
        selection.name = name.to_owned();
        mixed["backends"]["second"] = toml::Value::try_from(selection)?;
        let profile = load_profile_tables(&mixed)?;
        let sensor = resolve(&profile, "sensor")?;
        assert!(sensor.guard.is_none() && sensor.enable_checks.is_none());
        let powered = resolve(&profile, "second")?;
        let guard = powered.guard.as_ref().unwrap();
        let enable = powered.enable_checks.as_ref().unwrap();
        assert_eq!(guard.heartbeat_timeout_seconds, 0.5);
        assert_eq!(enable.enable_drift_limit_radians, 0.05);

        let mut missing = mixed.clone();
        missing.remove("enable");
        missing.remove("guard");
        let error = load_profile_tables(&missing).unwrap_err();
        assert!(
            format!("{error:#}").contains("[enable] and [guard]"),
            "{name}: {error:#}"
        );
    }
    Ok(())
}

#[test]
fn supplied_power_sections_must_be_complete_and_valid_even_for_observers() -> anyhow::Result<()> {
    for tables in [
        profile_tables(&bundled_profiles(), "so101", 0)?,
        observer_profile_tables()?,
    ] {
        for (section, field) in [
            ("enable", "preflight_drift_limit_radians"),
            ("guard", "poll_seconds"),
        ] {
            let mut incomplete = tables.clone();
            incomplete.remove(section);
            let error = load_profile_tables(&incomplete).unwrap_err();
            assert!(
                format!("{error:#}").contains("[enable] and [guard]"),
                "{error:#}"
            );

            let mut missing_field = tables.clone();
            missing_field[section].as_table_mut().unwrap().remove(field);
            let error = load_profile_tables(&missing_field).unwrap_err();
            assert!(format!("{error:#}").contains(field), "{error:#}");

            for invalid in [0.0, f64::INFINITY] {
                let mut malformed = tables.clone();
                malformed[section][field] = toml::Value::Float(invalid);
                let error = load_profile_tables(&malformed).unwrap_err();
                assert!(
                    format!("{error:#}").contains("positive and finite"),
                    "{error:#}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn external_observations_have_no_guard_and_cannot_join_a_powered_loop() -> anyhow::Result<()> {
    use crate::controller_backend::PlantOptions;
    use crate::controller_setup::ConfiguredControlGroup;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sensor.toml");
    std::fs::write(
        &path,
        r#"extends = "so101-sim-only-no-real-arm"
driver = "backend"
[backends.arm]
name = "external_observation"
settings = { endpoint = "SENSOR" }
"#,
    )?;
    write_calibration(directory.path(), "arm");
    let configured = |name: &str, profile: &str| -> anyhow::Result<ConfiguredControlGroup> {
        let model = load_robot_profile(&bundled_profiles(), profile)?;
        Ok(ConfiguredControlGroup {
            name: name.parse()?,
            config: controller_config(
                &model,
                "arm",
                JointLimitSource::Calibration,
                directory.path(),
            )?,
            config_path: directory.path().join(format!("{name}.json")),
            adapter_serial: None,
        })
    };
    let sensor = configured("sensor", path.to_str().unwrap())?;
    assert!(sensor.config.guard.is_none() && sensor.config.enable_checks.is_none());
    assert_eq!(
        sensor.config.backend.as_ref().unwrap().settings,
        serde_json::json!({"endpoint": "SENSOR", "effort_unit": "percent_of_rated_load"})
    );
    let groups = [sensor, configured("arm", "so101")?];
    // ROBOT-SAFETY: Preparation only checks settings. Never open the devices.
    let options = PlantOptions {
        hardware: true,
        socket_directory: None,
        plant_lag_seconds: 0.0,
    };
    for group in &groups {
        options.prepare(std::slice::from_ref(group), false, || false)?;
    }
    let Err(failure) = options.prepare(&groups, false, || false) else {
        panic!("Accepted external observations alongside powered devices");
    };
    assert!(failure.to_string().contains("cannot share a controller"));
    Ok(())
}

#[test]
fn configuration_id_ignores_json_formatting_but_tracks_motor_calibration() -> anyhow::Result<()> {
    use crate::controller_bootstrap::local_configuration_id;

    let directory = tempfile::tempdir()?;
    let profile = load_robot_profile(&bundled_profiles(), "so101")?;
    write_calibration(directory.path(), "arm");
    let config = controller_config_input(
        &profile,
        "arm",
        JointLimitSource::Calibration,
        directory.path(),
    )?;
    let path = directory.path().join("arm.json");
    let control_groups = [("arm".to_owned(), path.clone())];
    std::fs::write(&path, serde_json::to_vec(&config)?)?;
    let original = local_configuration_id(&control_groups)?;

    let mut edited = serde_json::to_value(config)?;
    std::fs::write(&path, serde_json::to_vec_pretty(&edited)?)?;
    assert_eq!(local_configuration_id(&control_groups)?, original);

    edited["backend"]["settings"]["joints"][0]["calibration"]["homing_offset"] = 11.into();
    std::fs::write(&path, serde_json::to_vec_pretty(&edited)?)?;
    assert_ne!(local_configuration_id(&control_groups)?, original);
    Ok(())
}

#[test]
fn a_feetech_arm_without_its_calibration_is_refused() {
    let profile = load_robot_profile(&bundled_profiles(), "so101").unwrap();
    let error = controller_config(
        &profile,
        "arm",
        JointLimitSource::Urdf,
        &scratch_directory(),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("calibration"), "{error:#}");
}

#[test]
fn an_unknown_control_group_is_refused() {
    let profile = load_robot_profile(&bundled_profiles(), "so101").unwrap();
    assert!(
        controller_config(
            &profile,
            "nobody",
            JointLimitSource::Urdf,
            &scratch_directory()
        )
        .is_err()
    );
}

#[test]
fn malformed_profiles_are_refused() {
    let valid_rest = "extends = \"so101\"\n[rest_reference]\njoint_positions_radians = [0.0, 0.0, 0.0, 0.0, 0.0]\njoint_tolerances_radians = [1.0, 1.0, 1.0, 1.0, 1.0]\n";
    let directory = profiles_with("valid-rest", valid_rest);
    assert!(load_robot_profile(&directory, "valid-rest").is_ok());
    let rest_cases = [
        (
            "mismatched rest reference",
            "extends = \"so101\"\n[rest_reference]\njoint_positions_radians = [0.0]\njoint_tolerances_radians = [1.0]\n",
        ),
        (
            "nonfinite rest reference",
            "extends = \"so101\"\n[rest_reference]\njoint_positions_radians = [nan, 0.0, 0.0, 0.0, 0.0]\njoint_tolerances_radians = [1.0, 1.0, 1.0, 1.0, 1.0]\n",
        ),
        (
            "nonpositive rest tolerance",
            "extends = \"so101\"\n[rest_reference]\njoint_positions_radians = [0.0, 0.0, 0.0, 0.0, 0.0]\njoint_tolerances_radians = [0.0, 1.0, 1.0, 1.0, 1.0]\n",
        ),
    ];
    for (case, text) in rest_cases {
        let directory = profiles_with("broken-rest", text);
        let error = load_robot_profile(&directory, "broken-rest").unwrap_err();
        assert!(
            format!("{error:#}").contains(
                "Rest reference needs one finite position and positive tolerance per joint"
            ),
            "{case} failed for the wrong reason: {error:#}"
        );
    }
    let cases = [
        (
            "unknown key",
            "extends = \"so101\"\nspeed_boost = 2\n",
            "unknown field `speed_boost`",
        ),
        (
            "sign",
            "extends = \"so101\"\n[feetech]\njoint_signs = [1, 1, 2, 1, 1]\n",
            "A sign is 1 or -1, not 2",
        ),
        (
            "missing port",
            "extends = \"so101\"\ncontrol_groups = [\"arm\", \"spare\"]\n",
            "Every arm needs a port and a calibration id",
        ),
    ];
    for (case, text, expected_error) in cases {
        let directory = profiles_with("broken", text);
        let error = load_robot_profile(&directory, "broken").unwrap_err();
        assert!(
            format!("{error:#}").contains(expected_error),
            "{case} failed for the wrong reason: {error:#}"
        );
    }
}

#[test]
fn a_joint_only_profile_refuses_incomplete_or_incompatible_pose_settings() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("turntable.toml");
    let source = include_str!("../../../examples/rotary_joint/turntable.toml");
    let load = |fields: &str| {
        std::fs::write(&path, format!("{fields}\n{source}")).unwrap();
        load_robot_profile(&bundled_profiles(), path.to_str().unwrap())
    };
    load(r#"controller = "joints""#).unwrap();
    for (fields, detail) in [
        (r#"controller = "ik""#, "requires a tool_frame"),
        (r#"controller = "policy""#, "requires a tool_frame"),
        (r#"tool_frame = "platform""#, "requires a jaw_closing_axis"),
        (r#"jaw_closing_axis = "x""#, "Joint-only control"),
        (r#"jaw_yaw_roll_joint = "rotation""#, "Joint-only control"),
    ] {
        let error = load(fields).unwrap_err();
        assert!(format!("{error:#}").contains(detail), "{fields}: {error:#}");
    }
}

#[test]
fn a_joint_only_profile_still_validates_urdf_joint_types_without_collision_guards() {
    use hebbian_rua_controller::planning::Planner;

    let directory = tempfile::tempdir().unwrap();
    let profile_path = directory.path().join("turntable.toml");
    let model_path = directory.path().join("turntable.urdf");
    let profile = include_str!("../../../examples/rotary_joint/turntable.toml").replace(
        "self_collision_check = true",
        "self_collision_check = false",
    );
    std::fs::write(
        &profile_path,
        format!("{profile}\n[surface_guard]\nenabled = false\n"),
    )
    .unwrap();
    let model = include_str!("../../../examples/rotary_joint/turntable.urdf");
    let load = |joint_type| {
        std::fs::write(&model_path, model.replace("revolute", joint_type))?;
        let profile = load_robot_profile(&bundled_profiles(), profile_path.to_str().unwrap())?;
        let config = controller_config(
            &profile,
            "turntable",
            JointLimitSource::Urdf,
            directory.path(),
        )?;
        Planner::for_control_group(&config)
    };
    assert!(load("revolute").unwrap().is_some());
    let error = load("prismatic").err().unwrap();
    assert!(format!("{error:#}").contains("Prismatic"), "{error:#}");
}

#[test]
fn an_external_simulator_needs_no_engine_or_hardware_settings() {
    let profile = load_robot_profile(&bundled_profiles(), "so101-sim-only-no-real-arm").unwrap();
    assert!(matches!(profile.driver, Driver::Simulator));
    assert!(profile.feetech().is_none());
    assert!(
        controller_config(
            &profile,
            "arm",
            JointLimitSource::Urdf,
            &scratch_directory()
        )
        .is_ok()
    );
}

#[test]
fn simulator_config_uses_resolved_rest_pose_effort_units_and_gripper_force() {
    let directory = scratch_directory();
    let profile_path = directory.join("custom.toml");
    std::fs::write(
        &profile_path,
        r#"extends = "so101-sim-only-no-real-arm"
[rest_reference]
joint_positions_radians = [0.0, -0.8, 1.0, 0.5, 0.0]
[effort]
unit = "newton_metres"
joint_effort_limits = [1.0, 1.0, 1.0, 1.0, 1.0]
[gripper]
force_fraction = 0.2
"#,
    )
    .unwrap();
    let profile = load_robot_profile(&bundled_profiles(), profile_path.to_str().unwrap()).unwrap();
    let config = controller_config(&profile, "arm", JointLimitSource::Urdf, &directory).unwrap();
    assert_eq!(config.effort_unit(), Some(EffortUnit::NewtonMetres));
    assert!(config.reported_load_percent_per_radian_of_lead.is_none());
    let resolved = serde_json::to_value(config).unwrap();
    assert_eq!(
        resolved["simulation_model"],
        serde_json::json!({
            "effort_unit": "newton_metres",
            "initial_joint_positions_radians": [0.0, -0.8, 1.0, 0.5, 0.0],
            "gripper_force_fraction": 0.2,
        })
    );
}

#[test]
fn changing_effort_units_requires_new_limits_and_compatible_calibration() {
    let profile = scratch_directory().join("override.toml");
    for (settings, expected) in [
        ("", "requires joint_effort_limits in the new unit"),
        (
            "joint_effort_limits = [1, 1, 1, 1, 1]\nreported_load_percent_per_radian_of_lead = [1, 1, 1, 1, 1]",
            "requires percent_of_rated_load",
        ),
    ] {
        std::fs::write(
            &profile,
            format!("extends = \"so101-sim-only-no-real-arm\"\n[effort]\nunit = \"newton_metres\"\n{settings}"),
        ).unwrap();
        let error = load_robot_profile(&bundled_profiles(), profile.to_str().unwrap()).unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
    }
}

#[test]
fn fixture_profiles_share_the_hardware_control_defaults() {
    let directory = bundled_profiles();
    let hardware = load_robot_profile(&directory, "so101").unwrap();
    let fixtures = directory
        .parent()
        .unwrap()
        .join("examples/mujoco_sim/profiles");
    for name in ["single", "bimanual", "policy"] {
        let path = fixtures.join(format!("{name}.toml"));
        let fixture = load_robot_profile(&directory, path.to_str().unwrap()).unwrap();
        assert_eq!(fixture.control, hardware.control, "{name}");
        assert_eq!(fixture.tracking, hardware.tracking, "{name}");
        assert_eq!(fixture.trajectory, hardware.trajectory, "{name}");
        assert_eq!(fixture.motion, hardware.motion, "{name}");
        assert_eq!(fixture.gripper, hardware.gripper, "{name}");
        assert_eq!(fixture.effort, hardware.effort, "{name}");
        assert_eq!(fixture.surface_guard, hardware.surface_guard, "{name}");
        assert_eq!(
            fixture.joint_limit_recovery_tolerance_radians,
            hardware.joint_limit_recovery_tolerance_radians,
            "{name}"
        );
    }
}

#[test]
fn invalid_inheritance_and_base_poses_are_rejected() {
    let directory = scratch_directory();
    let profile_path = directory.join("invalid.toml");
    let profile_name = profile_path.to_str().unwrap();
    for (text, reason) in [
        ("extends = [1]".to_owned(), "extends names a non-string"),
        (format!("extends = {profile_name:?}"), "inheritance limit"),
        (
            "extends = \"so101-sim-only-no-real-arm\"\n[base_poses.nobody]\nposition_meters = [0, 0, 0]\n"
                .to_owned(),
            "unknown control group",
        ),
        (
            "extends = \"so101-sim-only-no-real-arm\"\n[base_poses.arm]\nposition_meters = [0, 0, nan]\n".to_owned(),
            "finite coordinates and yaw",
        ),
    ] {
        std::fs::write(&profile_path, text).unwrap();
        let error = load_robot_profile(&bundled_profiles(), profile_name).unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
    }
}

#[test]
fn named_feetech_profiles_require_percent_of_rated_load() {
    for (unit, accepted) in [("percent_of_rated_load", true), ("newton_metres", false)] {
        let directory = profiles_with(
            "named-feetech",
            &format!(
                r#"extends = "so101-common"
name = "named-feetech"
driver = "backend"

[backends.arm]
name = "feetech"
settings = {{}}

[effort]
unit = "{unit}"
joint_effort_limits = [1, 1, 1, 1, 1]
"#
            ),
        );
        let profile = load_robot_profile(&directory, "named-feetech");
        if accepted {
            let effort = profile.unwrap().effort;
            assert!(effort.reported_load_percent_per_radian_of_lead.is_some());
        } else {
            let error = profile.unwrap_err();
            assert!(
                format!("{error:#}")
                    .contains("Feetech effort limits must use percent_of_rated_load")
            );
        }
    }
}

#[test]
fn duplicate_profile_names_in_robot_directories_are_refused() {
    let catalog = scratch_directory();
    for model in ["first", "second"] {
        let profiles = catalog.join(model).join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(profiles.join("shared.toml"), "").unwrap();
    }
    let error = load_robot_profile(&catalog, "shared").unwrap_err();
    assert!(
        format!("{error:#}").contains("defined under more than one robot model"),
        "{error:#}"
    );
}
