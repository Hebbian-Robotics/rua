use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config::ControllerConfig;

pub(crate) fn config(
    urdf: &Path,
    joints: &[&str],
    tool_link: Option<&str>,
    settings: &Value,
) -> ControllerConfig {
    let mut text: Value = serde_json::from_str(crate::config::TEST_CONFIG).unwrap();
    text["urdf"] = json!(urdf);
    text["driven_joints"] = json!(joints);
    text["tool_link"] = json!(tool_link);
    if tool_link.is_none() {
        text["jaw_closing_axis"] = Value::Null;
    }
    for (key, value) in settings.as_object().unwrap() {
        text[key] = value.clone();
    }
    ControllerConfig::parse(&text.to_string()).unwrap()
}

const SO101_JOINTS: [&str; 6] = [
    "shoulder_pan",
    "shoulder_lift",
    "elbow_flex",
    "wrist_flex",
    "wrist_roll",
    "gripper",
];
const SO101_LOWER: [f64; 5] = [-1.91986, -1.74533, -1.69, -1.65806, -2.74385];
pub(crate) const SO101_UPPER: [f64; 5] = [1.91986, 1.74533, 1.69, 1.65806, 2.84121];
fn bundled_so101() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("robots/so101/model/robot.urdf")
}

pub(crate) fn so101_config(settings: &Value) -> ControllerConfig {
    let mut all = json!({
        "jaw_yaw_roll_joint": "wrist_roll",
        "joint_count": 5,
        "lower_limits": SO101_LOWER,
        "upper_limits": SO101_UPPER,
        "joint_effort_limits": vec![10.0; 5],
    });
    for (key, value) in settings.as_object().unwrap() {
        all[key] = value.clone();
    }
    config(
        &bundled_so101(),
        &SO101_JOINTS,
        Some("gripper_frame_link"),
        &all,
    )
}
