use std::collections::BTreeMap;

use hebbian_contracts::{JointSpeed, PoseProjection, PreviewPose, RejectionReason};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_group::{Rejection, rejection};
use hebbian_rua_controller::control_link::LinkHandle;

use super::JobRuntime;
use super::step_preparation::fresh_sample;

const PREVIEW_WORKERS: usize = 4;

#[derive(Debug)]
pub enum PosePreviewBatchError {
    Empty,
    InvalidIdentifiers,
    ServerUnavailable,
    WorkerFailed,
}

impl std::fmt::Display for PosePreviewBatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "Provide at least one pose",
            Self::InvalidIdentifiers => "Pose identifiers must be unique UUID v4 values",
            Self::ServerUnavailable => "Robot control groups are not ready",
            Self::WorkerFailed => "Pose preview worker failed",
        })
    }
}

impl JobRuntime {
    pub async fn preview_poses(
        &self,
        request: hebbian_contracts::PosePreviewBatchRequest,
    ) -> Result<hebbian_contracts::PosePreviewBatchResponse, PosePreviewBatchError> {
        let mut identifiers = std::collections::HashSet::new();
        if request.poses.is_empty() {
            return Err(PosePreviewBatchError::Empty);
        }
        for candidate in &request.poses {
            let identifier = uuid::Uuid::parse_str(&candidate.id)
                .map_err(|_| PosePreviewBatchError::InvalidIdentifiers)?;
            if identifier.get_version_num() != 4
                || identifier.get_variant() != uuid::Variant::RFC4122
                || !identifiers.insert(identifier)
            {
                return Err(PosePreviewBatchError::InvalidIdentifiers);
            }
        }
        let control_groups = self
            .control_groups()
            .ok_or(PosePreviewBatchError::ServerUnavailable)?
            .clone();
        let mut pending = request.poses.into_iter().enumerate();
        let mut workers = tokio::task::JoinSet::new();
        let mut results = Vec::new();
        loop {
            while workers.len() < PREVIEW_WORKERS {
                let Some((index, candidate)) = pending.next() else {
                    break;
                };
                let control_groups = control_groups.clone();
                let control_group = request.control_group.clone();
                workers.spawn_blocking(move || {
                    let answer = preview_answer(&control_groups, &control_group, &candidate.pose);
                    (
                        index,
                        hebbian_contracts::PosePreviewCandidateResult {
                            id: candidate.id,
                            label: candidate.label,
                            answer,
                        },
                    )
                });
            }
            let Some(result) = workers.join_next().await else {
                break;
            };
            results.push(result.map_err(|_| PosePreviewBatchError::WorkerFailed)?);
        }
        results.sort_unstable_by_key(|(index, _)| *index);
        Ok(hebbian_contracts::PosePreviewBatchResponse {
            results: results.into_iter().map(|(_, result)| result).collect(),
        })
    }
}

fn resolve_trajectory_limits(
    config: &ControllerConfig,
    acceleration: Option<f64>,
    jerk: Option<f64>,
) -> Result<hebbian_contracts::TrajectoryLimits, Rejection> {
    hebbian_rua_controller::motion_values::resolve_trajectory_limits(
        config.motion.trajectory_limits(),
        acceleration,
        jerk,
    )
    .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))
}

fn answer_preview(
    links: &BTreeMap<String, LinkHandle>,
    control_group: &str,
    pose: &PreviewPose,
) -> Result<PoseProjection, Rejection> {
    let link = links.get(control_group).ok_or_else(|| {
        rejection(
            RejectionReason::InvalidTarget,
            format!("No control group named {control_group}"),
        )
    })?;
    let config = link.config();
    let effective = if link.has_policy() {
        if pose.max_joint_acceleration.is_some() || pose.max_joint_jerk.is_some() {
            return Err(rejection(
                RejectionReason::InvalidTarget,
                "Per-move acceleration and jerk require an IK move",
            ));
        }
        None
    } else {
        let speed = JointSpeed::for_request(
            pose.max_joint_speed,
            config.default_joint_speed,
            config.max_joint_speed,
        )
        .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))?;
        let trajectory =
            resolve_trajectory_limits(config, pose.max_joint_acceleration, pose.max_joint_jerk)?;
        Some(hebbian_contracts::EffectiveMotionLimits::new(
            speed.radians_per_second(),
            trajectory,
        ))
    };
    let sample = fresh_sample(link)?;
    // ROBOT-SAFETY: A nonfinite jaw can make IK unavailable before the
    // projected path check. Validate feedback against siblings first.
    if !link.has_policy()
        && config.gripper.is_some()
        && sample.gripper_angle.is_some_and(|jaw| !jaw.is_finite())
    {
        link.check_path_against_stationary_siblings(
            control_group,
            links,
            &sample.positions,
            &sample.positions,
            sample.gripper_angle,
        )?;
    }
    let mut projection = link.project(
        pose.position,
        pose.orientation,
        &sample.positions,
        sample.gripper_angle,
    )?;
    if !link.has_policy()
        && let hebbian_contracts::ProjectionOutcome::Projected {
            pose: projected, ..
        } = &projection.outcome
    {
        link.check_path_against_stationary_siblings(
            control_group,
            links,
            &sample.positions,
            &projected.joints,
            sample.gripper_angle,
        )?;
    }
    projection.effective_motion_limits = effective;
    Ok(projection)
}

fn preview_answer(
    links: &BTreeMap<String, LinkHandle>,
    control_group: &str,
    pose: &PreviewPose,
) -> hebbian_contracts::PreviewAnswer {
    match answer_preview(links, control_group, pose) {
        Ok(projection) => hebbian_contracts::PreviewAnswer::Projected {
            projection: Box::new(projection),
        },
        Err(Rejection { reason, detail }) => {
            hebbian_contracts::PreviewAnswer::Refused { reason, detail }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_contracts::{
        BasePose, ControlGroupMode, PlantAccess, PoseOrientation, PosePreviewBatchRequest,
        PosePreviewCandidate, PreviewAnswer, ProjectionOutcome, Sample,
    };
    use hebbian_rua_controller::control_link::Link;
    use hebbian_rua_controller::motion_authority::MotionAuthority;
    use std::sync::Arc;

    const SYNTHETIC_JAW_URDF: &str = r#"<robot name="test_jaw_ik">
        <link name="base"/><link name="arm"/>
        <link name="tip"><collision><origin xyz="0.3 0 0"/><geometry><box size="0.08 0.08 0.08"/></geometry></collision></link>
        <link name="jaw"><collision><origin xyz="0.16 0 0"/><geometry><box size="0.06 0.06 0.06"/></geometry></collision></link>
        <joint name="a" type="revolute"><parent link="base"/><child link="arm"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
        <joint name="b" type="revolute"><parent link="arm"/><child link="tip"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
        <joint name="jaw_joint" type="revolute"><parent link="tip"/><child link="jaw"/><origin xyz="0.3 0 0"/><axis xyz="0 0 1"/><limit lower="-1.6" upper="1.6" effort="10" velocity="3"/></joint>
    </robot>"#;

    fn so101_preview_config(y_offset: f64) -> ControllerConfig {
        let mut input: hebbian_rua_controller::config::ControllerConfigInput =
            serde_json::from_str(crate::TEST_CONTROLLER_CONFIG).unwrap();
        input.urdf = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../robots/so101/model/robot-soft-gripper-camera.urdf"
        )
        .into();
        input.driven_joints = [
            "shoulder_pan",
            "shoulder_lift",
            "elbow_flex",
            "wrist_flex",
            "wrist_roll",
            "gripper",
        ]
        .map(str::to_owned)
        .to_vec();
        input.tool_link = Some("gripper_frame_link".into());
        input.joint_count = 5;
        input.lower_limits = vec![-1.5; 5];
        input.upper_limits = vec![1.5; 5];
        input.joint_effort_limits = vec![10.0; 5];
        input.base_pose = Some(BasePose {
            position_meters: [0.0, y_offset, 0.0],
            yaw_radians: 0.0,
        });
        input.self_collision = Some(hebbian_rua_controller::config::SelfCollisionConfig {
            penetration_tolerance_meters: 0.01,
            allowed_collision_pairs: Vec::new(),
        });
        input.gripper = Some(hebbian_rua_controller::config::GripperLimits {
            closed_radians: 0.0,
            open_radians: 1.5,
            position_tolerance_radians: 0.02,
            contact_dwell_seconds: 0.1,
        });
        input.try_into().unwrap()
    }

    fn synthetic_jaw_config(urdf_path: &std::path::Path, y_offset: f64) -> ControllerConfig {
        let mut input: hebbian_rua_controller::config::ControllerConfigInput =
            serde_json::from_str(crate::TEST_CONTROLLER_CONFIG).unwrap();
        input.urdf = urdf_path.to_string_lossy().into_owned();
        input.driven_joints = ["a", "b", "jaw_joint"].map(str::to_owned).to_vec();
        input.tool_link = Some("tip".into());
        input.joint_count = 2;
        input.lower_limits = vec![-2.0, -2.0];
        input.upper_limits = vec![2.0, 2.0];
        input.joint_effort_limits = vec![10.0, 10.0];
        input.base_pose = Some(BasePose {
            position_meters: [0.0, y_offset, 0.0],
            yaw_radians: 0.0,
        });
        input.self_collision = Some(hebbian_rua_controller::config::SelfCollisionConfig {
            penetration_tolerance_meters: 0.003,
            allowed_collision_pairs: Vec::new(),
        });
        input.gripper = Some(hebbian_rua_controller::config::GripperLimits {
            closed_radians: 0.0,
            open_radians: 1.5,
            position_tolerance_radians: 0.02,
            contact_dwell_seconds: 0.1,
        });
        input.try_into().unwrap()
    }

    fn so101_joints(pan: f64) -> Vec<f64> {
        vec![pan, -1.0, 1.0, 0.5, 0.0]
    }

    fn sample_with(
        mode: ControlGroupMode,
        positions: Vec<f64>,
        gripper_angle: Option<f64>,
    ) -> Sample {
        let mut sample = Sample::blank();
        sample.mode = mode;
        if mode == ControlGroupMode::Holding {
            sample.hold_pose = Some(positions.clone());
        }
        sample.positions = positions;
        sample.gripper_angle = gripper_angle;
        sample
    }

    fn preview_pose_for(link: &LinkHandle, joints: &[f64]) -> PreviewPose {
        let target = link.planner().unwrap().describe(joints).unwrap();
        PreviewPose {
            position: target.position,
            orientation: Some(PoseOrientation::Quaternion {
                quaternion: target.quaternion,
            }),
            max_joint_speed: None,
            max_joint_acceleration: None,
            max_joint_jerk: None,
        }
    }

    #[tokio::test]
    async fn ik_preview_checks_stationary_enabled_and_disabled_siblings_on_the_same_controller() {
        let authority = Arc::new(MotionAuthority::new());
        let left_config = so101_preview_config(0.190_574_745);
        for (sibling_y, sibling_mode, sibling_controller, should_block) in [
            (-1.0, ControlGroupMode::Holding, "main", false),
            (-0.190_574_745, ControlGroupMode::Holding, "main", true),
            (-0.190_574_745, ControlGroupMode::Disabled, "main", true),
            (-0.190_574_745, ControlGroupMode::Moving, "main", false),
            (-0.190_574_745, ControlGroupMode::Holding, "other", false),
        ] {
            let (left, _left_endpoint) = Link::for_server_group(
                &left_config,
                Arc::clone(&authority),
                Arc::from("main"),
                PlantAccess::Commandable,
            )
            .unwrap();
            let (sibling, _sibling_endpoint) = Link::for_server_group(
                &so101_preview_config(sibling_y),
                Arc::clone(&authority),
                Arc::from(sibling_controller),
                PlantAccess::Commandable,
            )
            .unwrap();
            left.publish_sample(sample_with(
                ControlGroupMode::Holding,
                so101_joints(0.5),
                Some(0.0),
            ));
            sibling.publish_sample(sample_with(sibling_mode, so101_joints(-1.05), Some(0.0)));
            let target_pose = preview_pose_for(&left.handle(), &so101_joints(1.05));
            let runtime = JobRuntime::new(&tokio::runtime::Handle::current(), Arc::default());
            runtime.install_control_groups(
                BTreeMap::from([
                    ("left".into(), left.handle()),
                    ("sibling".into(), sibling.handle()),
                ]),
                Arc::clone(&authority),
            );
            let response = runtime
                .preview_poses(PosePreviewBatchRequest {
                    control_group: "left".into(),
                    poses: vec![PosePreviewCandidate {
                        id: uuid::Uuid::new_v4().to_string(),
                        label: None,
                        pose: target_pose,
                    }],
                })
                .await
                .unwrap();
            let answer = &response.results[0].answer;
            if should_block {
                let PreviewAnswer::Refused { reason, detail } = answer else {
                    panic!(
                        "expected blocked IK preview refusal for mode={sibling_mode:?}, controller={sibling_controller}, got {answer:?}"
                    );
                };
                assert_eq!(*reason, RejectionReason::InvalidTarget);
                assert!(
                    detail.contains("left") && detail.contains("sibling"),
                    "{detail}"
                );
            } else {
                let PreviewAnswer::Projected { projection } = answer else {
                    panic!(
                        "expected clear/skipped IK preview for mode={sibling_mode:?}, controller={sibling_controller}, got {answer:?}"
                    );
                };
                assert!(
                    matches!(
                        projection.outcome,
                        ProjectionOutcome::Projected {
                            within_tolerance: true,
                            ..
                        }
                    ),
                    "{:?}",
                    projection.outcome
                );
            }
            left.close();
            sibling.close();
        }
    }

    fn assert_preview_outcome(case_name: &str, answer: &PreviewAnswer, should_block: bool) {
        if should_block {
            let PreviewAnswer::Refused { reason, detail } = answer else {
                panic!("{case_name}: expected refusal, got {answer:?}");
            };
            assert_eq!(*reason, RejectionReason::InvalidTarget);
            assert!(
                detail.contains("left") && detail.contains("sibling"),
                "{case_name}: {detail}"
            );
        } else {
            let PreviewAnswer::Projected { projection } = answer else {
                panic!("{case_name}: expected projection, got {answer:?}");
            };
            assert!(
                matches!(
                    projection.outcome,
                    ProjectionOutcome::Projected {
                        within_tolerance: true,
                        ..
                    }
                ),
                "{case_name}: {:?}",
                projection.outcome
            );
        }
    }

    #[tokio::test]
    async fn stationary_preview_missing_moving_jaw() {
        let dir = tempfile::tempdir().unwrap();
        let urdf_path = dir.path().join("jaw_ik.urdf");
        std::fs::write(&urdf_path, SYNTHETIC_JAW_URDF).unwrap();

        let authority = Arc::new(MotionAuthority::new());
        let left_config = synthetic_jaw_config(&urdf_path, 0.0);
        for (y, jaw, blocked) in [
            (0.32, Some(0.0), false),
            (0.19, Some(0.0), true),
            (0.19, None, true),
            (0.19, Some(f64::NAN), true),
        ] {
            let sibling_config = synthetic_jaw_config(&urdf_path, y);
            let (left, _left_endpoint) = Link::for_server_group(
                &left_config,
                Arc::clone(&authority),
                Arc::from("main"),
                PlantAccess::Commandable,
            )
            .unwrap();
            let (sibling, _sibling_endpoint) = Link::for_server_group(
                &sibling_config,
                Arc::clone(&authority),
                Arc::from("main"),
                PlantAccess::Commandable,
            )
            .unwrap();
            left.publish_sample(sample_with(ControlGroupMode::Holding, vec![0.0, 0.0], jaw));
            sibling.publish_sample(sample_with(
                ControlGroupMode::Disabled,
                vec![0.0, 0.0],
                Some(0.0),
            ));
            let target_pose = preview_pose_for(&left.handle(), &[0.5, 0.0]);
            let links = BTreeMap::from([
                ("left".into(), left.handle()),
                ("sibling".into(), sibling.handle()),
            ]);
            let answer = preview_answer(&links, "left", &target_pose);
            assert_preview_outcome("moving jaw", &answer, blocked);
            left.close();
            sibling.close();
        }
    }

    #[tokio::test]
    async fn ik_preview_skips_missing_or_unavailable_sibling_feedback_and_respects_measured_jaw() {
        let dir = tempfile::tempdir().unwrap();
        let urdf_path = dir.path().join("jaw_ik.urdf");
        std::fs::write(&urdf_path, SYNTHETIC_JAW_URDF).unwrap();

        let authority = Arc::new(MotionAuthority::new());
        let left_config = synthetic_jaw_config(&urdf_path, 0.0);
        let sibling_config = synthetic_jaw_config(&urdf_path, 0.32);
        let disabled = |jaw| sample_with(ControlGroupMode::Disabled, vec![0.0, 0.0], jaw);
        let open_jaw = Some(-std::f64::consts::FRAC_PI_2);

        for (case_name, sibling_sample, mark_unavailable, should_block) in [
            ("missing_feedback", None, false, false),
            (
                "unavailable_feedback",
                Some(disabled(open_jaw)),
                true,
                false,
            ),
            ("missing_jaw_feedback", Some(disabled(None)), false, false),
            (
                "nonfinite_jaw_feedback",
                Some(disabled(Some(f64::NAN))),
                false,
                false,
            ),
            ("closed_jaw_clear", Some(disabled(Some(0.0))), false, false),
            ("open_jaw_blocked", Some(disabled(open_jaw)), false, true),
        ] {
            let (left, _left_endpoint) = Link::for_server_group(
                &left_config,
                Arc::clone(&authority),
                Arc::from("main"),
                PlantAccess::Commandable,
            )
            .unwrap();
            let (sibling, _sibling_endpoint) = Link::for_server_group(
                &sibling_config,
                Arc::clone(&authority),
                Arc::from("main"),
                PlantAccess::Commandable,
            )
            .unwrap();
            left.publish_sample(sample_with(
                ControlGroupMode::Holding,
                vec![0.0, 0.0],
                Some(0.0),
            ));
            if let Some(sample) = sibling_sample {
                sibling.publish_sample(sample);
            }
            if mark_unavailable {
                sibling.controller_unavailable("stale feedback".into());
            }
            let target_pose = preview_pose_for(&left.handle(), &[0.5, 0.0]);
            let links = BTreeMap::from([
                ("left".into(), left.handle()),
                ("sibling".into(), sibling.handle()),
            ]);
            let answer = preview_answer(&links, "left", &target_pose);
            assert_preview_outcome(case_name, &answer, should_block);
            left.close();
            sibling.close();
        }
    }

    #[tokio::test]
    async fn ik_preview_does_not_treat_standalone_links_without_a_controller_group_as_siblings() {
        let authority = Arc::new(MotionAuthority::new());
        let left_config = so101_preview_config(0.190_574_745);
        let sibling_config = so101_preview_config(-0.190_574_745);
        let (left, _left_endpoint) =
            Link::for_server(&left_config, Arc::clone(&authority)).unwrap();
        let (sibling, _sibling_endpoint) =
            Link::for_server(&sibling_config, Arc::clone(&authority)).unwrap();
        assert!(left.handle().controller_group().is_none());
        assert!(sibling.handle().controller_group().is_none());
        left.publish_sample(sample_with(
            ControlGroupMode::Holding,
            so101_joints(0.5),
            Some(0.0),
        ));
        sibling.publish_sample(sample_with(
            ControlGroupMode::Holding,
            so101_joints(-1.05),
            Some(0.0),
        ));
        let target_pose = preview_pose_for(&left.handle(), &so101_joints(1.05));
        let links = BTreeMap::from([
            ("left".into(), left.handle()),
            ("sibling".into(), sibling.handle()),
        ]);
        let answer = preview_answer(&links, "left", &target_pose);
        assert_preview_outcome("standalone_links_no_controller_group", &answer, false);
        left.close();
        sibling.close();
    }
}
