// INVARIANT: Expired feedback must be presented as unavailable or faulted, never as a live arm.

use std::collections::BTreeMap;

use crate::control_link::{LinkHandle, MAX_LIVE_FEEDBACK_AGE};
use hebbian_contracts::{ArmMode, ArmState, ControllerKind, RobotState};

pub async fn arm_state(arm: &str, link: &LinkHandle) -> ArmState {
    let config = link.config();
    let view = link.view().await;
    let sample = view.as_ref().and_then(|view| view.sample.clone());
    let age = view.as_ref().and_then(|view| view.sample_age);
    let controller = if link.has_policy() {
        ControllerKind::Policy
    } else {
        ControllerKind::Ik
    };
    let stale = match age {
        None => Some("No feedback from the arm yet".to_owned()),
        Some(age) if age > MAX_LIVE_FEEDBACK_AGE => Some(format!(
            "No feedback for {:.1} s; the arm's state is not live",
            age.as_secs_f64()
        )),
        Some(_) => None,
    };
    let mode = match (&stale, &sample) {
        (Some(_), _) | (None, None) => ArmMode::Faulted,
        (None, Some(sample)) => sample.mode,
    };
    let tool = sample.as_ref().and_then(|sample| {
        link.planner()
            .and_then(|planner| planner.describe(&sample.positions).ok())
    });
    let sampled_unix_nano = view.as_ref().and_then(|view| view.sample_received_at);
    let (interlocks, revision) = link.interlocks();
    ArmState {
        arm: arm.to_owned(),
        base_pose: config.base_pose,
        fixed_joint_origins: link.fixed_joint_origins().to_vec(),
        interlocks,
        revision,
        mode,
        sampled_unix_nano,
        measured_joints: sample
            .as_ref()
            .map(|sample| sample.positions.clone())
            .unwrap_or_default(),
        measured_joint_velocities: sample
            .as_ref()
            .map(|sample| sample.velocities.clone())
            .unwrap_or_default(),
        measured_joint_efforts: sample
            .as_ref()
            .map(|sample| sample.efforts.clone())
            .unwrap_or_default(),
        commanded_joints: sample
            .as_ref()
            .and_then(|sample| sample.commanded_positions.clone()),
        tool,
        controller,
        fault: stale.or_else(|| sample.as_ref().and_then(|sample| sample.fault.clone())),
        active_trip: sample
            .as_ref()
            .and_then(|sample| sample.active_trip.clone()),
        recovery_issue: sample
            .as_ref()
            .and_then(|sample| sample.recovery_issue.clone()),
        rest_pose: sample.as_ref().and_then(|sample| sample.rest_pose.clone()),
        segment: sample.as_ref().and_then(|sample| sample.segment.clone()),
        active_command: view.as_ref().and_then(|view| view.active_record.clone()),
        last_command: view.as_ref().and_then(|view| view.last_record.clone()),
        gripper_opening: match (
            &config.gripper,
            sample.as_ref().and_then(|s| s.gripper_angle),
        ) {
            (Some(gripper), Some(angle)) => Some(gripper.opening(angle)),
            _ => None,
        },
    }
}

pub async fn server_state(links: &BTreeMap<String, LinkHandle>) -> Option<RobotState> {
    let first = links.values().next()?;
    let mut arms = Vec::new();
    for (arm, link) in links {
        arms.push(arm_state(arm, link).await);
    }
    let config = first.config();
    let server = config.server.clone();
    Some(RobotState {
        robot: server.as_ref().map(|server| server.robot.clone()),
        description: server.as_ref().map(|server| server.description.clone()),
        joint_names: config.server_joint_names().to_vec(),
        surface_guard: config.surface_guard.clone(),
        jaw_closing_axis: config.jaw_closing_axis,
        max_joint_speed: config.max_joint_speed,
        arms,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::TEST_CONTROLLER_CONFIG as TEST_CONFIG;
    use crate::config::ControllerConfig;
    use crate::control_link::Link;
    use crate::motion_authority::MotionAuthority;

    #[tokio::test]
    async fn server_reports_only_fixed_joint_origins_in_world_coordinates() {
        let mut input: serde_json::Value = serde_json::from_str(TEST_CONFIG).unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots/so101/model/robot.urdf");
        let directory = tempfile::tempdir().unwrap();
        let urdf = directory.path().join("robot.urdf");
        // WHY: Collision meshes remain at the source location and are unavailable to this joint-only server.
        std::fs::copy(source, &urdf).unwrap();
        input["urdf"] = json!(urdf);
        input["driven_joints"] = json!([
            "shoulder_pan",
            "shoulder_lift",
            "elbow_flex",
            "wrist_flex",
            "wrist_roll",
            "gripper"
        ]);
        input["joint_count"] = json!(5);
        input["lower_limits"] = json!(vec![-1.0; 5]);
        input["upper_limits"] = json!(vec![1.0; 5]);
        input["joint_effort_limits"] = json!(vec![10.0; 5]);
        input["base_pose"] = json!({
            "position_meters": [0.5, -0.2, 0.1],
            "yaw_radians": std::f64::consts::FRAC_PI_2,
        });
        let config = ControllerConfig::parse(&input.to_string()).unwrap();
        let (link, _server) = Link::for_server(&config, Arc::new(MotionAuthority::new())).unwrap();

        let state = server_state(&BTreeMap::from([("arm".to_owned(), link.handle())]))
            .await
            .unwrap();
        let state = serde_json::to_value(state).unwrap();
        let origins = state["arms"][0]["fixed_joint_origins"].as_array().unwrap();
        assert_eq!(origins.len(), 1);
        assert_eq!(origins[0]["joint"], "shoulder_pan");
        let coordinates = origins[0]["origin_meters"].as_array().unwrap();
        for (actual, expected) in coordinates.iter().zip([0.5, -0.161_164_7, 0.1624]) {
            assert!((actual.as_f64().unwrap() - expected).abs() < 1e-6);
        }
    }
}

#[cfg(test)]
mod timestamp_tests {
    use std::time::Duration;

    #[tokio::test]
    async fn server_feedback_timestamp_only_changes_with_a_new_sample() {
        use super::server_state;
        use crate::{
            config::ControllerConfig, control_link::Link, motion_authority::MotionAuthority,
        };
        use hebbian_contracts::Sample;
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let config =
            ControllerConfig::parse(include_str!("../../tests/support/two_joint_config.json"))
                .unwrap();
        let (link, _link_endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let links = BTreeMap::from([("arm".to_owned(), link.handle())]);
        link.publish_sample(Sample::blank());
        let first = server_state(&links).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let unchanged = server_state(&links).await.unwrap();
        let sampled_at = first.arms[0].sampled_unix_nano.unwrap();
        assert_eq!(unchanged.arms[0].sampled_unix_nano, Some(sampled_at));

        link.publish_sample(Sample::blank());
        let next = server_state(&links).await.unwrap();
        assert!(next.arms[0].sampled_unix_nano.unwrap() > sampled_at);
        link.close();
    }
}
