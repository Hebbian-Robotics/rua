// INVARIANT: Expired feedback must be presented as unavailable or faulted, never as live state.

use std::collections::BTreeMap;

use hebbian_contracts::{ControlGroupMode, ControlGroupState, ControllerKind, RobotState};
use hebbian_rua_controller::control_link::{ControlGroupView, FeedbackStatus, LinkHandle};

pub async fn control_group_state(control_group: &str, link: &LinkHandle) -> ControlGroupState {
    let config = link.config();
    let view = link.view().await;
    let sample = view.as_ref().and_then(|view| view.sample.as_ref());
    let feedback = view
        .as_ref()
        .map_or(FeedbackStatus::Waiting, ControlGroupView::feedback_status);
    let controller = if link.has_policy() {
        ControllerKind::Policy
    } else if link.pose_planner().is_some() {
        ControllerKind::Ik
    } else {
        ControllerKind::Joints
    };
    let (mode, live, stale) = match feedback {
        FeedbackStatus::Waiting => (
            ControlGroupMode::Faulted,
            None,
            Some("No feedback from the control group yet".to_owned()),
        ),
        FeedbackStatus::Expired { age } => (
            ControlGroupMode::Faulted,
            None,
            Some(format!(
                "No feedback for {:.1} s; the control group's state is not live",
                age.as_secs_f64()
            )),
        ),
        FeedbackStatus::Disconnected => (ControlGroupMode::Disconnected, None, None),
        FeedbackStatus::Live {
            sample,
            received_at,
            ..
        } => (sample.mode, Some((sample, received_at)), None),
    };
    let tool = live.and_then(|(sample, _)| {
        link.pose_planner()
            .and_then(|planner| planner.describe(&sample.positions).ok())
    });
    let (interlocks, revision) = link.interlocks();
    let (profile, description) = config.server_profile();
    ControlGroupState {
        control_group: control_group.to_owned(),
        profile,
        description,
        joint_names: config.server_joint_names().to_vec(),
        surface_guard: config.surface_guard.clone(),
        jaw_closing_axis: config.jaw_closing_axis,
        max_joint_speed: config.max_joint_speed,
        base_pose: config.base_pose,
        fixed_joint_origins: link.fixed_joint_origins().to_vec(),
        interlocks,
        revision,
        mode,
        sampled_unix_nano: live.map(|(_, received_at)| received_at),
        source_frame_id: live.and_then(|(sample, _)| sample.source_frame_id),
        contacts: live.map_or_default(|(sample, _)| sample.contacts.clone()),
        measured_joints: sample.map_or_default(|sample| sample.positions.clone()),
        measured_joint_velocities: sample.map_or_default(|sample| sample.velocities.clone()),
        measured_joint_efforts: sample.map_or_default(|sample| sample.efforts.clone()),
        effort_unit: sample
            .and_then(|sample| sample.effort_unit)
            .or_else(|| config.effort_unit()),
        commanded_joints: sample.and_then(|sample| sample.commanded_positions.clone()),
        tool,
        controller,
        fault: stale.or_else(|| sample.and_then(|sample| sample.fault.clone())),
        active_trip: sample.and_then(|sample| sample.active_trip.clone()),
        recovery_issue: sample.and_then(|sample| sample.recovery_issue.clone()),
        rest_pose: sample.and_then(|sample| sample.rest_pose.clone()),
        segment: sample.and_then(|sample| sample.segment.clone()),
        active_command: view.as_ref().and_then(|view| view.active_record.clone()),
        last_command: view.as_ref().and_then(|view| view.last_record.clone()),
        gripper_opening: match (&config.gripper, sample.and_then(|s| s.gripper_angle)) {
            (Some(gripper), Some(angle)) => Some(gripper.opening(angle)),
            _ => None,
        },
    }
}

pub async fn server_state(links: &BTreeMap<String, LinkHandle>) -> Option<RobotState> {
    let mut control_groups = Vec::with_capacity(links.len());
    for (name, link) in links {
        control_groups.push(control_group_state(name, link).await);
    }
    (!control_groups.is_empty()).then_some(RobotState { control_groups })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use hebbian_contracts::Sample;
    use hebbian_rua_controller::config::ControllerConfig;
    use hebbian_rua_controller::control_link::Link;
    use hebbian_rua_controller::motion_authority::MotionAuthority;
    use std::time::Duration;

    #[tokio::test]
    async fn server_reports_only_fixed_joint_origins_in_world_coordinates() {
        let mut input: serde_json::Value =
            serde_json::from_str(crate::TEST_CONTROLLER_CONFIG).unwrap();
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
        let origins = state["control_groups"][0]["fixed_joint_origins"]
            .as_array()
            .unwrap();
        assert_eq!(origins.len(), 1);
        assert_eq!(origins[0]["joint"], "shoulder_pan");
        let coordinates = origins[0]["origin_meters"].as_array().unwrap();
        for (actual, expected) in coordinates.iter().zip([0.5, -0.161_164_7, 0.1624]) {
            assert!((actual.as_f64().unwrap() - expected).abs() < 1e-6);
        }
    }

    #[tokio::test]
    async fn the_source_frame_and_receipt_time_belong_to_the_last_live_measurement() {
        let config = ControllerConfig::parse(crate::TEST_CONTROLLER_CONFIG).unwrap();
        let (link, _server) = Link::for_server(&config, Arc::new(MotionAuthority::new())).unwrap();
        let links = BTreeMap::from([("arm".to_owned(), link.handle())]);
        let frame = uuid::Uuid::new_v4().try_into().unwrap();
        let mut measured = Sample::blank();
        measured.source_frame_id = Some(frame);
        measured
            .contacts
            .insert("thumb".to_owned().try_into().unwrap(), false);
        link.publish_sample(measured.clone());
        let first = server_state(&links).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let unchanged = server_state(&links).await.unwrap();
        let sampled_at = first.control_groups[0].sampled_unix_nano.unwrap();
        assert_eq!(first.control_groups[0].source_frame_id, Some(frame));
        assert_eq!(first.control_groups[0].contacts, measured.contacts);
        assert_eq!(unchanged.control_groups[0].source_frame_id, Some(frame));
        assert_eq!(
            unchanged.control_groups[0].sampled_unix_nano,
            Some(sampled_at)
        );

        measured.mode = ControlGroupMode::Disconnected;
        link.publish_sample(measured);
        let stale = server_state(&links).await.unwrap();
        assert!(stale.control_groups[0].source_frame_id.is_none());
        assert!(stale.control_groups[0].contacts.is_empty());
        assert!(stale.control_groups[0].sampled_unix_nano.is_none());

        link.publish_sample(Sample::blank());
        let next = server_state(&links).await.unwrap();
        assert!(next.control_groups[0].source_frame_id.is_none());
        assert!(next.control_groups[0].sampled_unix_nano.unwrap() > sampled_at);
        link.close();
    }
}
