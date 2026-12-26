use std::sync::atomic::AtomicBool;

use hebbian_contracts::{CommandId, CommandOutcome, RejectionReason};
use hebbian_robot_geometry::self_collision::CollisionWorkspace;
use nalgebra::Isometry3;

use super::{
    Calls, FollowWrites, ScriptedPlant, at, config, count, powered_runner, request_enable, runner,
    test_link,
};
use crate::control_group::{Now, ShortOfTarget, SynchronizedMoveMembership};
use crate::control_loop::runner::Begun;
use crate::control_loop::{InterGroupGuard, Runner, run_runner_cycles};
use crate::plant::Pacing;
use crate::self_collision::{CollisionParticipant, SelfCollisionGuard};
use hebbian_contracts::{Command, ControlGroupMode, CornerPlan, JointSpeed, Segment};

use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug)]
pub(super) struct ObservedWrite {
    pub(super) measured: Vec<f64>,
    pub(super) target: Vec<f64>,
    pub(super) accepted: bool,
}

fn models() -> CollisionParticipant {
    model_with_driven_joints(&["a".into(), "b".into()])
}

fn model_with_driven_joints(driven_joints: &[String]) -> CollisionParticipant {
    let urdf = r#"<robot name="inter-arm">
        <link name="base"/><link name="arm"/>
        <link name="tip"><collision><origin xyz="0.3 0 0"/><geometry><box size="0.08 0.08 0.08"/></geometry></collision></link>
        <joint name="a" type="revolute"><parent link="base"/><child link="arm"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
        <joint name="b" type="revolute"><parent link="arm"/><child link="tip"/><axis xyz="0 0 1"/><limit lower="-2" upper="2" effort="10" velocity="3"/></joint>
    </robot>"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inter-arm.urdf");
    std::fs::write(&path, urdf).unwrap();
    let robot = crate::robot::Robot::load(&path, driven_joints).unwrap();
    CollisionParticipant {
        guard: Arc::new(SelfCollisionGuard::new(Arc::new(robot), 0.003, &[]).unwrap()),
        base: Isometry3::identity(),
        gripper_angle: None,
    }
}

fn attach(runner: &mut Runner<'_, ScriptedPlant>, name: &str, model: &CollisionParticipant) {
    runner.name = name.to_owned();
    runner.state.core.group_collision = Some(model.clone());
    runner.state.self_collision = Some(model.guard.clone());
}

fn overlaps(
    control_group: &CollisionParticipant,
    target: &[f64],
    sibling: &CollisionParticipant,
) -> bool {
    let mut workspace = CollisionWorkspace::default();
    workspace
        .scene_collision(
            &[control_group.body(target), sibling.body(&[0.0, 0.0])],
            0.003,
        )
        .unwrap()
        .is_some_and(|hit| hit.bodies == [0, 1])
}

fn poses_overlap(
    control_group: &CollisionParticipant,
    target: &[f64],
    sibling: &CollisionParticipant,
    sibling_target: &[f64],
) -> bool {
    let mut workspace = CollisionWorkspace::default();
    workspace
        .scene_collision(
            &[control_group.body(target), sibling.body(sibling_target)],
            0.003,
        )
        .unwrap()
        .is_some_and(|hit| hit.bodies == [0, 1])
}

fn stream(id: Option<CommandId>) -> Command {
    stream_to(vec![0.8, 0.0], id)
}

fn stream_to(positions: Vec<f64>, id: Option<CommandId>) -> Command {
    let target = hebbian_contracts::LiveTarget::Joints {
        gripper_angle: None,
        positions,
    };
    match id {
        Some(command_id) => Command::UpdateLiveMotion {
            command_id,
            sequence: 1,
            target,
        },
        None => Command::StartLiveMotion {
            target,
            joint_speed: None,
        },
    }
}

#[test]
fn inter_arm_rejects_overlapping_targets_from_two_moving_arms() {
    verify_two_moving_control_groups(Duration::from_secs(1));
}

#[test]
fn inter_arm_budget_exhaustion_allows_both_moving_arms_to_write() {
    verify_two_moving_control_groups(Duration::ZERO);
}

#[test]
fn candidate_budget_miss_preserves_an_earlier_overlap_hold() {
    let config = config("candidate-budget-miss");
    let calls = std::array::from_fn::<_, 4, _>(|_| Calls::default());
    let links = calls.each_ref().map(|_| test_link(&config));
    let mut plants = calls.each_ref().map(|log| {
        let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], log);
        plant.follow_writes = Some(FollowWrites::default());
        plant
    });
    let mut runners: Vec<_> = plants
        .iter_mut()
        .zip(&links)
        .map(|(plant, link)| powered_runner(plant, &config, link))
        .collect();
    let model = models();
    let target = [0.5, 0.0];
    let mut opposite = model.clone();
    opposite.base = Isometry3::new(
        nalgebra::Vector3::new(0.52, 0.34, 0.0),
        nalgebra::Vector3::z() * std::f64::consts::PI,
    );
    assert!(poses_overlap(&model, &target, &opposite, &target));
    let mut remote = model.clone();
    remote.base = Isometry3::translation(2.0, 0.0, 0.0);
    let mut farther = model.clone();
    farther.base = Isometry3::translation(4.0, 0.0, 0.0);
    let mut prepared: Vec<_> = runners
        .iter_mut()
        .zip([&model, &opposite, &remote, &farther])
        .enumerate()
        .map(|(index, (runner, geometry))| {
            attach(runner, &format!("arm-{index}"), geometry);
            runner
                .state
                .core
                .submit(stream_to(target.to_vec(), None), Now::current())
                .unwrap();
            let Begun::Pending(pending) = runner.begin_cycle(config.control_timing.period, None)
            else {
                panic!("expected a prepared control group cycle");
            };
            let cycle = runner.prepare_cycle_checked(pending, None, |_, _, _| Ok(()));
            // WHY: The candidate-stage test uses exact targets independent of stream ramp-up.
            runner.state.next_command.copy_from_slice(&target);
            Some(cycle)
        })
        .collect();
    let budget = Duration::from_secs(1);
    let mut guard = InterGroupGuard::new(budget);
    let mut pairs = 0;
    guard.check_candidates_with_timer(&mut runners, &mut prepared, || {
        let elapsed = if pairs == 0 { Duration::ZERO } else { budget };
        pairs += 1;
        move || elapsed
    });
    assert_eq!(pairs, 2);
    assert_eq!(guard.misses.budget_cycles, 1);
    assert_eq!(guard.misses.feedback_pairs, 0);
    assert_eq!(guard.misses.geometry_pairs, 0);
    for (index, ((runner, cycle), log)) in runners.iter_mut().zip(prepared).zip(&calls).enumerate()
    {
        runner.finish_prepared_cycle(cycle.unwrap());
        let writes = log.joint_write_log.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert!(writes[0].accepted);
        if index < 2 {
            assert!(
                runner
                    .report
                    .trip
                    .as_ref()
                    .unwrap()
                    .contains("between simultaneous targets")
            );
            assert_eq!(writes[0].target, writes[0].measured);
        } else {
            assert!(runner.report.trip.is_none());
            assert_eq!(writes[0].target, target);
        }
    }
}

fn verify_two_moving_control_groups(budget: Duration) {
    let config = config("cross-targets");
    let left_link = test_link(&config);
    let right_link = test_link(&config);
    let left_calls = Calls::default();
    let right_calls = Calls::default();
    let mut left_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &left_calls);
    let mut right_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &right_calls);
    left_plant.follow_writes = Some(FollowWrites {
        delay_target_one_write: true,
        ..FollowWrites::default()
    });
    right_plant.follow_writes = Some(FollowWrites {
        delay_target_one_write: true,
        ..FollowWrites::default()
    });
    let mut left = powered_runner(&mut left_plant, &config, &left_link);
    let mut right = powered_runner(&mut right_plant, &config, &right_link);
    let left_model = models();
    let target = [0.5, 0.0];
    let mut right_model = left_model.clone();
    right_model.base = Isometry3::new(
        nalgebra::Vector3::new(0.52, 0.34, 0.0),
        nalgebra::Vector3::z() * std::f64::consts::PI,
    );
    attach(&mut left, "left", &left_model);
    attach(&mut right, "right", &right_model);

    let left_id = left
        .state
        .core
        .submit(stream_to(target.to_vec(), None), Now::current())
        .unwrap()
        .command_id;
    let right_id = right
        .state
        .core
        .submit(stream_to(target.to_vec(), None), Now::current())
        .unwrap()
        .command_id;
    assert!(!poses_overlap(
        &left_model,
        &[0.0, 0.0],
        &right_model,
        &[0.0, 0.0]
    ));
    assert!(!poses_overlap(
        &left_model,
        &target,
        &right_model,
        &[0.0, 0.0]
    ));
    assert!(!poses_overlap(
        &left_model,
        &[0.0, 0.0],
        &right_model,
        &target
    ));
    assert!(poses_overlap(&left_model, &target, &right_model, &target));

    let mut runners = vec![left, right];
    let mut guard = InterGroupGuard::new(budget);
    run(&mut runners, &mut guard);

    let left_writes = left_calls.joint_write_log.lock().unwrap();
    let right_writes = right_calls.joint_write_log.lock().unwrap();
    assert_eq!(left_writes.len(), right_writes.len());
    assert!(!left_writes.is_empty());
    assert_eq!(guard.misses.feedback_pairs, 0);
    if budget.is_zero() {
        assert!(guard.misses.budget_cycles > 1);
        assert!(guard.misses.budget_cycles <= left_writes.len() as u64);
        for (runner, writes) in runners.iter().zip([&left_writes, &right_writes]) {
            assert!(runner.report.trip.is_none());
            assert!(writes.iter().all(|write| write.accepted));
            assert!((writes.last().unwrap().target[0] - target[0]).abs() < 1e-9);
        }
        return;
    }
    for (index, command_id) in [left_id, right_id].iter().enumerate() {
        let receipt = runners[index].state.core.record(command_id).unwrap();
        assert_eq!(receipt.outcome(), Some(CommandOutcome::Tripped));
        assert!(
            receipt
                .detail()
                .unwrap()
                .contains("between simultaneous targets")
        );
    }
    assert!(
        left_writes
            .iter()
            .zip(right_writes.iter())
            .all(|(left, right)| {
                !poses_overlap(&left_model, &left.target, &right_model, &right.target)
            }),
        "a pair of overlapping control group targets was written"
    );
}

fn run(runners: &mut [Runner<'_, ScriptedPlant>], guard: &mut InterGroupGuard) {
    run_runner_cycles(
        runners,
        Some(Duration::from_millis(1800)),
        &AtomicBool::new(false),
        None,
        Some(guard),
    );
}

#[test]
fn inter_arm_uses_fresh_feedback_while_a_sibling_enables() {
    verify_enabling_sibling(false);
}

#[test]
fn inter_arm_skips_the_pair_if_a_sibling_enable_observation_fails() {
    verify_enabling_sibling(true);
}

fn verify_enabling_sibling(fail_read: bool) {
    let config = config(if fail_read {
        "enable-read-failure"
    } else {
        "enable-fresh"
    });
    let left_link = test_link(&config);
    let right_link = test_link(&config);
    let left_calls = Calls::default();
    let right_calls = Calls::default();
    let mut left_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &left_calls);
    let mut right_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &right_calls);
    left_plant.follow_writes = Some(FollowWrites::default());
    let mut left = powered_runner(&mut left_plant, &config, &left_link);
    let mut right = runner(&mut right_plant, &config, &right_link);
    let left_model = models();
    let mut right_model = left_model.clone();
    right_model.base = Isometry3::translation(1.0, 1.0, 0.0);
    attach(&mut left, "left", &left_model);
    attach(&mut right, "right", &right_model);

    let enable_id = request_enable(&mut right);
    right.begin_cycle(config.control_timing.period, None);
    assert!(right.startup_hold.is_some());
    assert!(right.state.core.record(&enable_id).unwrap().is_pending());
    right.plant.unanswered_reads = u32::from(fail_read);
    left.state
        .core
        .submit(stream(None), Now::current())
        .unwrap();
    let mut runners = vec![left, right];
    let mut guard = InterGroupGuard::new(Duration::from_secs(1));
    run(&mut runners, &mut guard);

    let enable = runners[1].state.core.record(&enable_id).unwrap();
    let writes = left_calls.joint_write_log.lock().unwrap();
    assert!(!writes.is_empty());
    assert!(writes.iter().all(|write| write.accepted));
    if fail_read {
        assert_eq!(enable.outcome(), Some(CommandOutcome::Failed));
        assert_eq!(guard.misses.feedback_pairs, 1);
    } else {
        assert_eq!(enable.outcome(), Some(CommandOutcome::Completed));
        assert_eq!(guard.misses.feedback_pairs, 0);
    }
    assert!(runners[0].report.trip.is_none());
    assert!((writes.last().unwrap().target[0] - 0.8).abs() < 1e-9);
}

#[derive(Clone, Copy)]
enum Scenario {
    Clear,
    Clash,
    FailedHold,
    ExpiredBudget,
    ReadFailure,
    ReadFailureThenClash,
    GeometryFailure,
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep the matched controller inputs and write assertions together."
)]
fn verify_stream(case: Scenario) {
    let tag = match case {
        Scenario::Clear => "clear",
        Scenario::Clash => "blocked",
        Scenario::FailedHold => "failed-hold",
        Scenario::ExpiredBudget => "expired-budget",
        Scenario::ReadFailure => "missing-read",
        Scenario::ReadFailureThenClash => "missing-read-then-clash",
        Scenario::GeometryFailure => "invalid-geometry",
    };
    let config = config(tag);
    let left_link = test_link(&config);
    let right_link = test_link(&config);
    let left_calls = Calls::default();
    let right_calls = Calls::default();
    let mut left_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &left_calls);
    let mut right_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &right_calls);
    left_plant.follow_writes = Some(FollowWrites {
        delay_target_one_write: matches!(case, Scenario::Clear | Scenario::Clash),
        fail_first_advanced_hold: matches!(case, Scenario::FailedHold),
        ..FollowWrites::default()
    });
    let mut left = powered_runner(&mut left_plant, &config, &left_link);
    let mut right = runner(&mut right_plant, &config, &right_link);
    assert_eq!(right.state.core.mode(), ControlGroupMode::Disabled);
    let left_model = models();
    let mut right_model = left_model.clone();
    let clear = matches!(case, Scenario::Clear | Scenario::ReadFailure);
    right_model.base = if clear {
        Isometry3::translation(1.0, 1.0, 0.0)
    } else {
        Isometry3::translation(-0.091, 0.215, 0.0)
    };
    assert!(!overlaps(&left_model, &[0.0, 0.0], &right_model));
    if !clear {
        assert!(overlaps(&left_model, &[0.55, 0.0], &right_model));
    }
    attach(&mut left, "left", &left_model);
    attach(&mut right, "right", &right_model);
    if matches!(case, Scenario::GeometryFailure) {
        right.state.core.group_collision = Some(model_with_driven_joints(&["a".into()]));
    }
    let stale_link = test_link(&config);
    let stale_calls = Calls::default();
    let mut stale_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &stale_calls);
    let mut stale = runner(&mut stale_plant, &config, &stale_link);
    let mut stale_model = left_model.clone();
    stale_model.base = Isometry3::translation(2.0, 2.0, 0.0);
    attach(&mut stale, "stale", &stale_model);
    stale.plant.unanswered_reads = u32::MAX;
    let stream_id = left
        .state
        .core
        .submit(stream(None), Now::current())
        .unwrap()
        .command_id;
    let mut runners = vec![left];
    let misses_feedback = matches!(case, Scenario::ReadFailure | Scenario::ReadFailureThenClash);
    if misses_feedback {
        runners.push(stale);
    }
    runners.push(right);
    let mut guard = if matches!(case, Scenario::ExpiredBudget) {
        InterGroupGuard::new(Duration::ZERO)
    } else {
        InterGroupGuard::new(Duration::from_secs(1))
    };
    run(&mut runners, &mut guard);
    assert_eq!(
        guard.misses.geometry_pairs,
        u64::from(matches!(case, Scenario::GeometryFailure))
    );
    assert_eq!(
        runners.last().unwrap().state.core.mode(),
        ControlGroupMode::Disabled
    );
    let left = &mut runners[0];
    assert_eq!(count(&right_calls.position_writes), 0);
    assert_eq!(count(&right_calls.gripper_writes), 0);
    let writes = left_calls.joint_write_log.lock().unwrap();
    assert_eq!(guard.misses.feedback_pairs > 0, misses_feedback);
    assert_eq!(
        guard.misses.budget_cycles > 0,
        matches!(case, Scenario::ExpiredBudget)
    );
    if matches!(case, Scenario::GeometryFailure) {
        let receipt = left.state.core.record(&stream_id).unwrap();
        assert_eq!(receipt.outcome(), Some(CommandOutcome::Tripped));
        assert!(receipt.detail().unwrap().contains("geometry check failed"));
        assert!(!writes.is_empty());
        assert!(
            writes
                .iter()
                .all(|write| write.accepted && write.target == write.measured)
        );
        return;
    }

    assert!(writes.iter().any(|write| write.target[0] > 0.4));
    if clear || matches!(case, Scenario::ExpiredBudget) {
        assert!(left.report.trip.is_none(), "{:?}", left.report.trip);
        assert!(writes.iter().all(|write| write.accepted));
        let final_target = writes.last().unwrap().target[0];
        assert!(
            (final_target - 0.8).abs() < 1e-9,
            "last target {final_target}"
        );
        if clear {
            assert!(
                writes
                    .iter()
                    .all(|write| !overlaps(&left_model, &write.target, &right_model))
            );
        }
        return;
    }

    let receipt = left.state.core.record(&stream_id).unwrap();
    assert_eq!(receipt.outcome(), Some(CommandOutcome::Tripped));
    let detail = receipt.detail().unwrap();
    let candidate_json = detail
        .strip_prefix("Inter-group overlap between left:tip and right:tip at ")
        .unwrap();
    let rejected: Vec<f64> = serde_json::from_str(candidate_json).unwrap();
    assert!(overlaps(&left_model, &rejected, &right_model));
    assert!(
        writes
            .iter()
            .all(|write| !overlaps(&left_model, &write.target, &right_model))
    );
    let trip_write_index = writes
        .iter()
        .position(|write| write.measured == write.target && write.target[0] > 0.4)
        .unwrap();
    let trip_write = &writes[trip_write_index];
    assert!(writes.len() > trip_write_index + 6);
    assert_eq!(trip_write.accepted, !matches!(case, Scenario::FailedHold));
    assert!(
        writes[trip_write_index + 1..]
            .iter()
            .all(|write| { write.accepted && write.target == trip_write.measured })
    );
    let old_update = left
        .state
        .core
        .submit(stream(Some(stream_id)), Now::current())
        .unwrap_err();
    assert_eq!(old_update.reason, RejectionReason::StreamEnded);
    eprintln!(
        "{tag}: rejected={rejected:?}, hold={:?}, first hold accepted={}, later holds={}, old stream={:?}, missed feedback={}",
        trip_write.measured,
        trip_write.accepted,
        writes.len() - trip_write_index - 1,
        old_update.reason,
        guard.misses.feedback_pairs,
    );

    let held = trip_write.measured.clone();
    let write_count = writes.len();
    drop(writes);
    run_runner_cycles(
        &mut runners,
        Some(Duration::from_millis(90)),
        &AtomicBool::new(false),
        None,
        Some(&mut guard),
    );
    let writes = left_calls.joint_write_log.lock().unwrap();
    assert!(writes.len() > write_count);
    assert!(
        writes[write_count..]
            .iter()
            .all(|write| write.accepted && write.target == held)
    );
    eprintln!(
        "{tag}: {} further hold writes after the rejected stream update",
        writes.len() - write_count
    );
}

fn group_move(
    control_group: &mut Runner<'_, ScriptedPlant>,
    membership: &SynchronizedMoveMembership,
) -> CommandId {
    control_group
        .state
        .core
        .submit_move(
            "group move",
            CornerPlan {
                peak_speed: 0.8,
                trajectory_limits: None,
                segments: vec![Segment {
                    initial_gripper_angle: None,
                    final_gripper_angle: None,
                    pass_through: None,
                    label: "target".to_owned(),
                    corners: vec![vec![0.0, 0.0], vec![0.7, 0.0]],
                    minimum_duration_seconds: None,
                    destination_position: None,
                    destination_quaternion: None,
                }],
            },
            JointSpeed::new(0.8).unwrap(),
            ShortOfTarget::default(),
            Some(membership.clone()),
            Now::current(),
        )
        .unwrap()
        .command_id
}

#[test]
fn inter_arm_blocks_a_stream_and_keeps_the_clear_control() {
    verify_stream(Scenario::Clash);
    verify_stream(Scenario::Clear);
}

#[test]
fn inter_arm_retries_the_hold_after_a_write_failure() {
    verify_stream(Scenario::FailedHold);
}

#[test]
fn inter_arm_continues_writes_when_the_check_budget_is_exhausted() {
    verify_stream(Scenario::ExpiredBudget);
}

#[test]
fn inter_arm_continues_writes_when_sibling_feedback_is_missing() {
    verify_stream(Scenario::ReadFailure);
}

#[test]
fn inter_arm_checks_other_pairs_when_sibling_feedback_is_missing() {
    verify_stream(Scenario::ReadFailureThenClash);
}

#[test]
fn inter_group_holds_when_geometry_fails() {
    verify_stream(Scenario::GeometryFailure);
}

#[test]
fn inter_arm_coordinated_peer_brakes_after_the_clash_cycle() {
    let config = config("group-inter-arm");
    let left_link = test_link(&config);
    let right_link = test_link(&config);
    let obstacle_link = test_link(&config);
    let left_calls = Calls::default();
    let right_calls = Calls::default();
    let obstacle_calls = Calls::default();
    let mut left_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &left_calls);
    let mut right_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &right_calls);
    let mut obstacle_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &obstacle_calls);
    // WHY: Advance the coordinated move by one nominal step per read so a host scheduling
    // delay cannot trip both control groups before the simulated collision.
    for plant in [&mut left_plant, &mut right_plant, &mut obstacle_plant] {
        plant.pacing = Pacing::RepliesAtClockSpeed;
    }
    left_plant.follow_writes = Some(FollowWrites::default());
    right_plant.follow_writes = Some(FollowWrites::default());
    let mut left = powered_runner(&mut left_plant, &config, &left_link);
    let mut right = powered_runner(&mut right_plant, &config, &right_link);
    let mut obstacle = runner(&mut obstacle_plant, &config, &obstacle_link);
    let left_model = models();
    let mut right_model = left_model.clone();
    let mut obstacle_model = left_model.clone();
    right_model.base = Isometry3::translation(1.0, 1.0, 0.0);
    obstacle_model.base = Isometry3::translation(-0.091, 0.215, 0.0);
    attach(&mut left, "left", &left_model);
    attach(&mut right, "right", &right_model);
    attach(&mut obstacle, "obstacle", &obstacle_model);
    let membership = SynchronizedMoveMembership {
        id: "guard".into(),
        control_groups: vec!["left".to_owned(), "right".to_owned()],
    };
    let left_id = group_move(&mut left, &membership);
    let right_id = group_move(&mut right, &membership);
    let mut runners = vec![left, right, obstacle];
    let mut guard = InterGroupGuard::new(Duration::from_secs(1));
    run(&mut runners, &mut guard);
    assert_eq!(guard.misses.geometry_pairs, 0);

    let left = runners[0].state.core.record(&left_id).unwrap();
    let right = runners[1].state.core.record(&right_id).unwrap();
    assert_eq!(left.outcome(), Some(CommandOutcome::Tripped));
    assert_eq!(right.outcome(), Some(CommandOutcome::Stopped));
    assert!(left.detail().unwrap().contains("left:tip and obstacle:tip"));
    assert!(
        right
            .detail()
            .unwrap()
            .contains("left:tip and obstacle:tip")
    );
    assert_eq!(count(&obstacle_calls.position_writes), 0);
    assert_eq!(guard.misses.budget_cycles, 0);
    assert_eq!(guard.misses.feedback_pairs, 0);

    let left_writes = left_calls.joint_write_log.lock().unwrap();
    let right_writes = right_calls.joint_write_log.lock().unwrap();
    assert!(
        left_writes
            .iter()
            .all(|write| !overlaps(&left_model, &write.target, &obstacle_model))
    );
    let clash = left_writes
        .iter()
        .position(|write| write.target == write.measured && write.target[0] > 0.4)
        .unwrap();
    assert!(
        left_writes[clash..]
            .iter()
            .all(|write| write.target == left_writes[clash].target)
    );
    assert_eq!(left_writes.len(), right_writes.len());
    assert!(right_writes.len() > clash + 6);
    assert!(right_writes[clash].target[0] > right_writes[clash - 1].target[0]);
    assert!(right_writes[clash + 1].target[0] > right_writes[clash].target[0]);
    let rest = right_writes.last().unwrap().target[0];
    assert!(rest < 0.7);
    assert!(
        right_writes[right_writes.len() - 6..]
            .iter()
            .all(|write| (write.target[0] - rest).abs() < 1e-9)
    );
    eprintln!(
        "group: clash peer target {:.6}, next brake target {:.6}, eventual peer hold {rest:.6}; affected member held from the clash cycle",
        right_writes[clash].target[0],
        right_writes[clash + 1].target[0]
    );
}
