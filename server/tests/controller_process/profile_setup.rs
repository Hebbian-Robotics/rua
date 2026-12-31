use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

use super::controller_records;

fn check_controller(
    files: &Path,
    deployment: &Value,
    control_groups: &Value,
) -> anyhow::Result<Output> {
    let database = files.join("rua.sqlite3");
    controller_records::write(
        &database,
        &json!({"pair": {"control_groups": control_groups, "deployment": deployment}}),
    )?;
    Ok(Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"))
        .current_dir(files)
        .env("HF_LEROBOT_CALIBRATION", files)
        .env(
            "RUA_DATABASE_URL",
            controller_records::database_url(&database),
        )
        .args(["check-setup", "--profile-directory"])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots"))
        .output()?)
}

fn assert_rejected(check: &Output, reason: &str) {
    let diagnostic = String::from_utf8_lossy(&check.stderr);
    assert!(
        !check.status.success(),
        "Accepted a setup requiring {reason}"
    );
    assert!(diagnostic.contains(reason), "{diagnostic}");
}

#[test]
fn setup_resolves_chained_mounts_in_the_controller_frame() -> anyhow::Result<()> {
    use std::f64::consts::{FRAC_PI_2, PI};

    let directory = tempfile::tempdir()?;
    let mut stand = controller_records::simulated_control_group(None);
    stand["base_pose"] = json!({"position_meters":[1.0,2.0,3.0], "yaw_radians":FRAC_PI_2});
    let mut bracket = controller_records::simulated_control_group(None);
    bracket["relative_to"] = json!("stand");
    bracket["base_pose"] = json!({"position_meters":[1.0,0.0,0.25], "yaw_radians":FRAC_PI_2});
    let mut arm = controller_records::simulated_control_group(None);
    arm["relative_to"] = json!("bracket");
    arm["base_pose"] = json!({"position_meters":[0.0,1.0,0.5]});
    let check = check_controller(
        directory.path(),
        &json!({"mode":"stand_in"}),
        &json!({"arm":arm, "bracket":bracket, "stand":stand}),
    )?;
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let result: Value = serde_json::from_slice(&check.stdout)?;
    let pose: hebbian_contracts::BasePose = serde_json::from_value(
        result["groups"]["pair"]["control_groups"]["arm"]["base_pose"].clone(),
    )?;
    for (actual, expected) in pose.position_meters.into_iter().zip([1.0, 2.0, 3.75]) {
        assert!((actual - expected).abs() < 1e-12, "{pose:?}");
    }
    assert!((pose.yaw_radians - PI).abs() < 1e-12, "{pose:?}");
    Ok(())
}

#[test]
fn only_local_observers_can_share_a_controller_without_collision_geometry() -> anyhow::Result<()> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/external_observation/src/rua_head_example/files");
    let directory = tempfile::tempdir()?;
    let files = directory.path();
    std::fs::copy(source.join("head.urdf"), files.join("head.urdf"))?;
    let profile = std::fs::read_to_string(source.join("head.toml"))?;
    let sensor = |endpoint: &str| -> anyhow::Result<Value> {
        let filename = format!("{endpoint}.toml");
        std::fs::write(files.join(&filename), profile.replace("HEAD", endpoint))?;
        Ok(json!({"source":"profile", "profile":filename, "profile_control_group":"head"}))
    };
    let sensors = json!({"front":sensor("FRONT")?, "rear":sensor("REAR")?});
    let accepted = check_controller(files, &json!({"mode":"hardware"}), &sensors)?;
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    let simulated = controller_records::simulated_control_group(None);
    let simulators = json!({"front": simulated, "rear": simulated});
    let remote = json!({
        "mode":"remote", "address":"127.0.0.1:8765", "tls_certificate":"cert.pem", "tls_key":"key.pem"
    });
    for (deployment, groups) in [
        (remote, &sensors),
        (json!({"mode":"stand_in"}), &sensors),
        (json!({"mode":"simulator"}), &simulators),
    ] {
        let rejected = check_controller(files, &deployment, groups)?;
        assert_rejected(&rejected, "base pose and collision model");
    }
    Ok(())
}

#[test]
fn a_powered_group_still_needs_geometry_and_cannot_share_an_external_observer_loop()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let files = directory.path();
    let calibration = files.join("robots/so_follower");
    std::fs::create_dir_all(&calibration)?;
    let motors = (1..=6).map(|id| (
        format!("motor_{id}"),
        json!({"id":id, "drive_mode":0, "homing_offset":10*id, "range_min":1023, "range_max":3071}),
    )).collect::<serde_json::Map<_, _>>();
    std::fs::write(calibration.join("arm.json"), serde_json::to_vec(&motors)?)?;
    std::fs::write(
        files.join("external.toml"),
        r#"extends = "so101-sim-only-no-real-arm"
driver = "backend"
[backends.arm]
name = "external_observation"
settings = { endpoint = "SENSOR" }
"#,
    )?;
    let hardware = json!({"mode":"hardware"});
    let group = |profile: &str| json!({"source":"profile", "profile":profile, "profile_control_group":"arm"});
    let mut groups = json!({"arm":group("so101"), "sensor":group("so101")});
    assert_rejected(
        &check_controller(files, &hardware, &groups)?,
        "base pose and collision model",
    );
    groups["arm"]["base_pose"] = json!({"position_meters":[0.0,-0.35,0.0]});
    groups["sensor"]["base_pose"] = json!({"position_meters":[0.0,0.35,0.0]});
    let accepted = check_controller(files, &hardware, &groups)?;
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    groups["sensor"]["profile"] = json!("external.toml");
    assert_rejected(
        &check_controller(files, &hardware, &groups)?,
        "cannot share a controller",
    );
    Ok(())
}
