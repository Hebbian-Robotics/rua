use nalgebra::Isometry3;

use crate::config::ControllerConfig;
use crate::control_group::ReachGoal;
use crate::motion_guards::{clamp_setpoint, guard_command, load_shared_robot};
use crate::plant::Feedback;
use crate::policy::{ActiveReach, ReachStatus};

fn config() -> ControllerConfig {
    ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap()
}
fn feedback(positions: Vec<f64>) -> Feedback {
    Feedback {
        velocities: vec![0.0; positions.len()],
        efforts: vec![0.0; positions.len()],
        temperatures_celsius: vec![25.0; positions.len()],
        positions,
        ..Feedback::default()
    }
}

#[test]
fn a_policy_must_remain_still_for_the_whole_settle_dwell() {
    let goal = ReachGoal {
        target: Isometry3::identity(),
        position_tolerance_meters: 0.02,
        orientation_tolerance_radians: 0.1,
    };
    let mut reach = ActiveReach::new(goal, &crate::policy::test_policy_config("so101_pose_v1"));
    for _ in 0..10 {
        assert_eq!(
            reach.assess(&Isometry3::identity(), &[0.3; 2], 0.02),
            ReachStatus::Running
        );
    }
    for _ in 0..4 {
        assert_eq!(
            reach.assess(&Isometry3::identity(), &[0.0; 2], 0.02),
            ReachStatus::Running
        );
    }
    assert_eq!(
        reach.assess(&Isometry3::identity(), &[0.0; 2], 0.02),
        ReachStatus::Settled
    );
}
#[test]
fn the_selected_policy_refuses_an_arm_it_was_not_made_for_before_loading_a_network() {
    let policy_input = |joint_count: usize, frequency_hertz: f64| {
        let mut config = config().into_input();
        config.joint_count = joint_count;
        config.lower_limits = vec![-2.0; joint_count];
        config.upper_limits = vec![2.0; joint_count];
        config.joint_effort_limits = vec![10.0; joint_count];
        config.policy = Some(crate::policy::test_policy_config("so101_pose_v1"));
        config.frequency_hertz = frequency_hertz;
        config.driven_joints = hebbian_so101_policy::JOINT_NAMES
            .iter()
            .map(ToString::to_string)
            .collect();
        config
    };
    let policy_config =
        |joint_count, rate| ControllerConfig::try_from(policy_input(joint_count, rate));
    policy_config(5, 50.0).unwrap();
    let mut reordered = policy_input(5, 50.0);
    reordered.driven_joints.swap(0, 1);
    let wrong_order = ControllerConfig::try_from(reordered).unwrap_err();
    assert!(
        wrong_order.to_string().contains("joint order"),
        "{wrong_order:#}"
    );
    let mut transformed = policy_input(5, 50.0);
    transformed.base_pose = Some(hebbian_contracts::BasePose {
        position_meters: [0.0, 0.0, 0.1],
        yaw_radians: 0.0,
    });
    let wrong_base = ControllerConfig::try_from(transformed).unwrap_err();
    assert!(
        wrong_base.to_string().contains("untransformed base"),
        "{wrong_base:#}"
    );

    let wrong_rate = policy_config(5, 60.0).unwrap_err();
    assert!(wrong_rate.to_string().contains("50 Hz"), "{wrong_rate:#}");
    let wrong_joint_count = policy_config(6, 50.0).unwrap_err();
    assert!(
        wrong_joint_count.to_string().contains("drives 5 joints"),
        "{wrong_joint_count:#}"
    );
}
#[test]
fn a_setpoint_is_clamped_into_the_limits_and_only_recovers_inward_from_outside() {
    let config = config();
    let mut overshoot = [2.0001, -2.0001];
    clamp_setpoint(&config, &mut overshoot, &[2.0, -2.0]);
    assert_eq!(overshoot, [2.0, -2.0]);
    let previous = [-2.02, 0.0];
    for (asked, sent) in [(-2.03, -2.02), (-2.02, -2.02), (-2.015, -2.015)] {
        let mut command = [asked, 0.0];
        clamp_setpoint(&config, &mut command, &previous);
        assert_eq!(command[0], sent);
    }
    let feedback = feedback(vec![-2.01, 0.0]);
    let mut not_finite = [f64::NAN, 0.0];
    clamp_setpoint(&config, &mut not_finite, &previous);
    assert!(
        guard_command(
            &config,
            None,
            None,
            &not_finite,
            &previous,
            &feedback.positions,
            feedback.gripper_angle
        )
        .is_err()
    );
}

#[test]
fn a_record_reports_the_tool_in_the_world_frame_targets_are_planned_in() {
    let urdf = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("robots/so101/model/robot.urdf");
    let mut text: serde_json::Value = serde_json::from_str(crate::config::TEST_CONFIG).unwrap();
    text["urdf"] = serde_json::json!(urdf);
    text["driven_joints"] = serde_json::json!([
        "shoulder_pan",
        "shoulder_lift",
        "elbow_flex",
        "wrist_flex",
        "wrist_roll"
    ]);
    text["tool_link"] = serde_json::json!("gripper_frame_link");
    text["base_pose"] =
        serde_json::json!({"position_meters": [0.3, -0.2, 0.05], "yaw_radians": 0.8});
    text["joint_count"] = serde_json::json!(5);
    text["lower_limits"] = serde_json::json!(vec![-1.5; 5]);
    text["upper_limits"] = serde_json::json!(vec![1.5; 5]);
    text["joint_effort_limits"] = serde_json::json!(vec![10.0; 5]);
    let config = ControllerConfig::parse(&text.to_string()).unwrap();
    let robot = load_shared_robot(&config).unwrap();
    let tool = super::tool_pose::ToolPose::new(&config, robot.as_ref())
        .unwrap()
        .unwrap();
    let planner = crate::planning::Planner::for_control_group(&config)
        .unwrap()
        .unwrap();
    let joints = vec![0.3, -0.6, 0.9, 0.2, 0.4];
    let (recorded_position, _) = tool.pose(&feedback(joints.clone())).unwrap();
    let planned_position = planner.describe(&joints).unwrap().position;
    let gap: f64 = recorded_position
        .iter()
        .zip(planned_position)
        .map(|(a, b)| (a - b).powi(2))
        .sum::<f64>()
        .sqrt();
    assert!(gap < 1e-12, "the record and the plan disagree by {gap} m");
}

#[test]
fn combined_motion_and_opening_both_complete() {
    let _ = complete_combined_motion_and_opening();
}

#[test]
#[ignore = "Wall-clock performance requires an idle host and a release build"]
fn combined_motion_and_opening_meet_the_motor_cycle_deadline() {
    let (longest_cycle, deadline) = complete_combined_motion_and_opening();
    assert!(
        longest_cycle < deadline,
        "longest combined motor cycle {longest_cycle:?} exceeded {deadline:?}"
    );
}

fn complete_combined_motion_and_opening() -> (std::time::Duration, std::time::Duration) {
    use crate::control_group::Now;
    use crate::plant::NoPhysicsStandIn;
    use hebbian_contracts::{Command, CommandOutcome, PoseOrientation, Waypoint};
    use std::time::{Duration, Instant};

    let config = combined_motion_config();
    let initial = vec![0.0, -0.5, 0.5, 0.5, 0.0];
    let mut destination = initial.clone();
    destination[0] = 0.15;
    let planner = crate::planning::Planner::for_control_group(&config)
        .unwrap()
        .unwrap();
    let pose = planner.describe(&destination).unwrap();
    let motion = planner
        .plan(
            &initial,
            &[Waypoint::Pose {
                position: pose.position,
                orientation: PoseOrientation::Quaternion {
                    quaternion: pose.quaternion,
                },
            }],
            Some(hebbian_contracts::JointSpeed::new(1.0).unwrap()),
            None,
        )
        .unwrap();
    let mut plant = NoPhysicsStandIn::at(initial.clone(), 0.0).with_gripper(0.0);
    let (_link, endpoint) = test_link(&config);
    let mut endpoint = Some(endpoint);
    let mut runner = super::runner_for(
        "arm",
        &mut plant,
        &mut endpoint,
        &config,
        Some(std::path::Path::new(&config.trace_directory)),
        super::TrajectoryTracking::default(),
    )
    .ok()
    .unwrap();
    runner.state.power_up(&initial, Some(0.0));
    runner.state.core.enabled(&initial, None, Now::current());
    let movement = runner
        .state
        .core
        .submit(
            Command::Move {
                label: "combined".into(),
                plan: motion.plan,
                joint_speed: hebbian_contracts::JointSpeed::new(1.0).unwrap(),
                path_limited: None,
                pose_limited: None,
            },
            Now::current(),
        )
        .unwrap();
    let opening = runner
        .state
        .core
        .submit(
            Command::SetGripper {
                angle: hebbian_contracts::JawAngle::try_from(1.5).unwrap(),
                joint_speed: Some(hebbian_contracts::JointSpeed::new(1.0).unwrap()),
            },
            Now::current(),
        )
        .unwrap();
    let mut longest_cycle = Duration::ZERO;
    for _ in 0..250 {
        let began = Instant::now();
        let super::runner::Begun::Pending(pending) =
            runner.begin_cycle(Duration::from_millis(20), None)
        else {
            panic!("expected a powered control cycle");
        };
        runner.finish_cycle(pending, None);
        longest_cycle = longest_cycle.max(began.elapsed());
    }
    eprintln!("longest combined motor cycle: {longest_cycle:?}");
    for record in [movement, opening] {
        assert_eq!(
            runner
                .state
                .core
                .record(&record.command_id)
                .unwrap()
                .outcome(),
            Some(CommandOutcome::Completed)
        );
    }
    assert!((runner.read_plant_feedback().unwrap().gripper_angle.unwrap() - 1.5).abs() < 0.01);
    (
        longest_cycle,
        Duration::from_secs_f64(config.loop_deadline_seconds),
    )
}

fn combined_motion_config() -> ControllerConfig {
    crate::test_support::so101_config(&serde_json::json!({
        "frequency_hertz": 50.0,
        "loop_deadline_seconds": 0.2,
        "surface_guard": {"surface_height_meters": 0.0, "leeway_meters": 0.01},
        "self_collision": {"penetration_tolerance_meters": 0.01},
        "gripper": {
            "closed_radians": 0.0,
            "open_radians": 1.5,
            "position_tolerance_radians": 0.03,
            "contact_dwell_seconds": 0.2
        },
        "trace_directory": std::env::temp_dir()
            .join(format!("combined-motion-{}", std::process::id()))
    }))
}

#[test]
fn admission_yields_at_its_budget_and_resumes_with_the_next_control_group() {
    use crate::control_group_requests::control_group_channel;
    use crate::plant::NoPhysicsStandIn;
    use hebbian_contracts::Command;
    use std::time::Duration;
    let mut config = config().into_input();
    config.trace_directory = std::env::temp_dir()
        .join("admission-budget-traces")
        .to_string_lossy()
        .into_owned();
    let config = ControllerConfig::try_from(config).unwrap();
    let mut left_plant = NoPhysicsStandIn::at(vec![0.0; 2], 0.0);
    let mut right_plant = NoPhysicsStandIn::at(vec![0.0; 2], 0.0);
    let (_left_link, left_endpoint) = test_link(&config);
    let mut left_endpoint = Some(left_endpoint);
    let (_right_link, right_endpoint) = test_link(&config);
    let mut right_endpoint = Some(right_endpoint);
    let mut runners = vec![
        super::runner_for(
            "left",
            &mut left_plant,
            &mut left_endpoint,
            &config,
            Some(std::path::Path::new(&config.trace_directory)),
            super::TrajectoryTracking::default(),
        )
        .ok()
        .unwrap(),
        super::runner_for(
            "right",
            &mut right_plant,
            &mut right_endpoint,
            &config,
            Some(std::path::Path::new(&config.trace_directory)),
            super::TrajectoryTracking::default(),
        )
        .ok()
        .unwrap(),
    ];
    let (left_handle, left_inbox) = control_group_channel();
    let (right_handle, right_inbox) = control_group_channel();
    runners[0].inbox = left_inbox;
    runners[1].inbox = right_inbox;
    let left_first = left_handle
        .submit_unawaited(Command::Enable, 0, None)
        .unwrap();
    let left_second = left_handle
        .submit_unawaited(Command::Enable, 0, None)
        .unwrap();
    let right_first = right_handle
        .submit_unawaited(Command::Enable, 0, None)
        .unwrap();
    let mut next_request_control_group = 0;
    let mut clearance = super::GroupClearanceWorker::new();
    super::serve_requests(
        &mut runners,
        Duration::ZERO,
        &mut next_request_control_group,
        &mut clearance,
    );
    assert!(left_first.try_recv().unwrap().is_ok());
    assert!(left_second.try_recv().is_err());
    assert!(right_first.try_recv().is_err());
    super::serve_requests(
        &mut runners,
        Duration::ZERO,
        &mut next_request_control_group,
        &mut clearance,
    );
    assert!(right_first.try_recv().unwrap().is_ok());
    assert!(left_second.try_recv().is_err());
    super::serve_requests(
        &mut runners,
        Duration::from_secs(1),
        &mut next_request_control_group,
        &mut clearance,
    );
    assert_eq!(
        left_second.try_recv().unwrap().unwrap_err().reason,
        hebbian_contracts::RejectionReason::ControlGroupBusy
    );
    for runner in runners {
        let _ = runner.trace.map(crate::trace::TraceWriter::finish);
    }
}

#[test]
fn synchronized_moves_share_progress_and_complete_on_the_same_step() {
    use super::group::ActiveGroup;
    use crate::corner_path::MotionEnd;
    use hebbian_contracts::CornerPlan;
    use serde_json::json;

    let config = config();
    let plan = |target| -> CornerPlan {
        serde_json::from_value(json!({
            "peak_speed": 1.0,
            "segments": [{"label": "target", "corners": [[0.0, 0.0], target]}]
        }))
        .unwrap()
    };
    let left_plan = plan([0.6, 0.0]);
    let mut right_plan = plan([0.0, -0.3]);
    right_plan.peak_speed = 0.2;
    let left_plan = crate::corner_path::ValidatedPlan::new(left_plan, 2).unwrap();
    let right_plan = crate::corner_path::ValidatedPlan::new(right_plan, 2).unwrap();
    let mut group = ActiveGroup::form(
        &"group".into(),
        vec![0, 1],
        &[&left_plan, &right_plan],
        &[&config, &config],
    )
    .unwrap();
    let mut measured = vec![0.0; 4];
    let mut saw_intermediate_progress = false;
    // WHY: Advance simulated control time directly; host scheduling cannot change
    // either control group's progress or which step completes the motion.
    for _ in 0..1000 {
        let shares = group.step(&measured, 0.01, 1.0, false).unwrap();
        let left = &shares[0];
        let right = &shares[1];
        assert!(
            shares
                .iter()
                .flat_map(|share| &share.reference.velocities)
                .all(|speed| speed.abs() <= 0.2 + 1e-9)
        );
        let left_progress = left.reference.positions[0] / 0.6;
        let right_progress = right.reference.positions[1] / -0.3;
        assert!((left_progress - right_progress).abs() < 1e-10);
        assert_eq!(left.progress.end, right.progress.end);
        let first_intermediate_step =
            !saw_intermediate_progress && left_progress > 0.1 && left_progress < 0.9;
        saw_intermediate_progress |= first_intermediate_step;
        if left.progress.end == Some(MotionEnd::Reached) {
            assert!(saw_intermediate_progress);
            assert_eq!(left.progress.final_pose, vec![0.6, 0.0]);
            assert_eq!(right.progress.final_pose, vec![0.0, -0.3]);
            return;
        }
        assert_eq!(left.progress.end, None);
        measured = shares
            .iter()
            .flat_map(|share| share.reference.positions.iter().copied())
            .collect();
        group.confirm_step();
    }
    panic!("the grouped motion did not complete in 10 simulated seconds");
}

#[test]
fn grouped_settling_tracks_each_members_dwell_and_drift_until_jaw_confirmation() {
    use super::group::ActiveGroup;
    use crate::corner_path::{MotionEnd, ValidatedPlan};

    let member = |tolerance, dwell, timeout| {
        let mut input = config().into_input();
        input.motion.settled_error_radians = tolerance;
        input.motion.settle_dwell_seconds = dwell;
        input.motion.settle_timeout_seconds = timeout;
        ControllerConfig::try_from(input).unwrap()
    };
    let loose = member(0.08, 0.01, 0.02);
    let strict = member(0.01, 0.03, 0.10);
    let hold = ValidatedPlan::new(
        serde_json::from_value(serde_json::json!({
            "peak_speed": 1.0,
            "segments": [{"label": "hold", "corners": [[0.0, 0.0], [0.0, 0.0]]}]
        }))
        .unwrap(),
        2,
    )
    .unwrap();
    let form = || {
        ActiveGroup::form(
            &"group".into(),
            vec![0, 1],
            &[&hold, &hold],
            &[&loose, &strict],
        )
        .unwrap()
    };
    let settled = [0.04, 0.0, 0.0, 0.0];
    let drifted = [0.04, 0.0, 0.04, 0.0];
    for recovers in [true, false] {
        let mut group = form();
        // INVARIANT: The loose member is in tolerance throughout, even past its own deadline.
        for _ in 0..5 {
            let shares = group.step(&settled, 0.01, 1.0, true).unwrap();
            assert!(
                shares
                    .iter()
                    .all(|share| share.progress.end.is_none()
                        && share.progress.checkpoints.is_empty())
            );
        }
        assert!(
            group.step(&drifted, 0.01, 1.0, true).unwrap()[1]
                .progress
                .end
                .is_none()
        );
        let measured = if recovers { &settled } else { &drifted };
        for _ in 0..2 {
            assert!(
                group.step(measured, 0.01, 1.0, false).unwrap()[1]
                    .progress
                    .end
                    .is_none()
            );
        }
        let end = if recovers {
            MotionEnd::Reached
        } else {
            MotionEnd::StoppedShort
        };
        let interval = if recovers { 0.01 } else { 0.04 };
        let shares = group.step(measured, interval, 1.0, false).unwrap();
        for (share, joints) in shares.iter().zip(measured.as_chunks::<2>().0) {
            assert_eq!(share.progress.end, Some(end));
            assert_eq!(share.progress.checkpoints[0].measured_joints, joints);
        }
    }
}

fn test_link(
    config: &ControllerConfig,
) -> (
    crate::control_link::Link,
    crate::controller_endpoint::ControllerEndpoint,
) {
    crate::control_link::Link::new(
        config,
        std::sync::Arc::new(crate::motion_authority::MotionAuthority::new()),
    )
    .unwrap()
}

fn synthetic_sibling_config(dir: &std::path::Path, x: f64, y: f64) -> ControllerConfig {
    let urdf_path = dir.join("sibling.urdf");
    if !urdf_path.exists() {
        let urdf = r#"<robot name="test">
            <link name="base"/><link name="arm"/>
            <link name="tip"><collision><origin xyz="0.3 0 0"/><geometry><box size="0.08 0.08 0.08"/></geometry></collision></link>
            <joint name="a" type="revolute"><parent link="base"/><child link="arm"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
            <joint name="b" type="revolute"><parent link="arm"/><child link="tip"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
        </robot>"#;
        std::fs::write(&urdf_path, urdf).unwrap();
    }
    let mut input = config().into_input();
    input.urdf = urdf_path.to_string_lossy().into_owned();
    input.driven_joints = vec!["a".into(), "b".into()];
    input.base_pose = Some(hebbian_contracts::BasePose {
        position_meters: [x, y, 0.0],
        yaw_radians: 0.0,
    });
    input.self_collision = Some(crate::config::SelfCollisionConfig {
        penetration_tolerance_meters: 0.003,
        allowed_collision_pairs: Vec::new(),
    });
    input.trace_directory = dir.join("traces").to_string_lossy().into_owned();
    ControllerConfig::try_from(input).unwrap()
}

fn direct_move_command(target: [f64; 2]) -> hebbian_contracts::Command {
    hebbian_contracts::Command::Move {
        label: "direct_move".into(),
        plan: hebbian_contracts::CornerPlan {
            segments: vec![hebbian_contracts::Segment {
                initial_gripper_angle: None,
                final_gripper_angle: None,
                pass_through: None,
                label: "go".into(),
                corners: vec![vec![0.0, 0.0], target.to_vec()],
                minimum_duration_seconds: None,
                destination_position: None,
                destination_quaternion: None,
            }],
            peak_speed: 1.0,
            trajectory_limits: None,
        },
        joint_speed: hebbian_contracts::JointSpeed::new(1.0).unwrap(),
        path_limited: None,
        pose_limited: None,
    }
}

#[test]
fn serve_requests_checks_direct_moves_against_stationary_siblings_off_the_motor_thread() {
    use crate::control_group::Now;
    use crate::control_group_requests::control_group_channel;
    use crate::plant::NoPhysicsStandIn;
    use hebbian_contracts::RejectionReason;
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    for blocked in [false, true] {
        let left_config = synthetic_sibling_config(dir.path(), 0.0, 0.0);
        let sibling_config = if blocked {
            synthetic_sibling_config(dir.path(), -0.091, 0.215)
        } else {
            synthetic_sibling_config(dir.path(), 4.0, 0.0)
        };
        let mut left_plant = NoPhysicsStandIn::at(vec![0.0, 0.0], 0.0);
        let mut sibling_plant = NoPhysicsStandIn::at(vec![0.0, 0.0], 0.0);
        let (_left_link, left_endpoint) = test_link(&left_config);
        let mut left_endpoint = Some(left_endpoint);
        let (_sibling_link, sibling_endpoint) = test_link(&sibling_config);
        let mut sibling_endpoint = Some(sibling_endpoint);
        let mut runners = vec![
            super::runner_for(
                "left",
                &mut left_plant,
                &mut left_endpoint,
                &left_config,
                Some(std::path::Path::new(&left_config.trace_directory)),
                super::TrajectoryTracking::default(),
            )
            .ok()
            .unwrap(),
            super::runner_for(
                "sibling",
                &mut sibling_plant,
                &mut sibling_endpoint,
                &sibling_config,
                Some(std::path::Path::new(&sibling_config.trace_directory)),
                super::TrajectoryTracking::default(),
            )
            .ok()
            .unwrap(),
        ];
        let now = Now::current();
        runners[0].state.core.enabled(&[0.0, 0.0], None, now);
        runners[1].state.core.observe(now, &[0.0, 0.0], None, None);
        let (left_handle, left_inbox) = control_group_channel();
        runners[0].inbox = left_inbox;
        let answer = left_handle
            .submit_unawaited(direct_move_command([0.55, 0.0]), 0, None)
            .unwrap();
        let mut next_request_control_group = 0;
        let mut clearance = super::GroupClearanceWorker::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let outcome = loop {
            super::serve_requests(
                &mut runners,
                Duration::from_millis(5),
                &mut next_request_control_group,
                &mut clearance,
            );
            if let Ok(result) = answer.try_recv() {
                break result;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        };
        if blocked {
            let refusal = outcome.expect_err("blocked direct move must be refused");
            assert_eq!(refusal.reason, RejectionReason::InvalidTarget);
            assert!(refusal.detail.contains("left") && refusal.detail.contains("sibling"));
            assert!(runners[0].state.core.next_job().is_none());
        } else {
            assert!(outcome.is_ok(), "{outcome:?}");
            assert!(runners[0].state.core.next_job().is_some());
        }
        for runner in runners {
            let _ = runner.trace.map(crate::trace::TraceWriter::finish);
        }
    }
}
