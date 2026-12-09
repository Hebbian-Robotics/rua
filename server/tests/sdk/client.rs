use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hebbian_rua::contracts::{
    ArmCommand, CommandOutcome, CompilationOutcome, ExecutionFailure, GripperResult, Job,
    JobMoveGoal, JobRunPhase, JobStep, LeaseHolder, PoseOrientation, PosePreviewBatchRequest,
    PosePreviewCandidate, PreviewAnswer, PreviewPose, ProjectionOutcome, RejectionReason, RunEvent,
    TraceContext,
};
use hebbian_rua::{
    CommandOptions, ConnectOptions, Error, HistoryTool, LeaseRequest, RobotToolCall,
    RobotToolOutcome, RobotTools, RuaClient, RunUpdate,
};
use hebbian_rua_core::plant::{Feedback, NoPhysicsStandIn, Pacing, Plant, PlantWritePermit};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

use super::simulated_server::{ARM, REST, SimulatedServer};

#[tokio::test(flavor = "multi_thread")]
async fn history_tool_searches_and_inspects_saved_jobs() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("save history"))).await??;
    within(client.enable(ARM)).await??;
    let execution = within(lease.start_job_execution(
        Job {
            steps: vec![JobStep::single(
                ARM,
                ArmCommand::Move {
                    at_seconds: None,
                    max_joint_speed: None,
                    max_joint_acceleration: None,
                    max_joint_jerk: None,
                    goal: JobMoveGoal::Joints {
                        joints: REST.to_vec(),
                        max_joint_speed: None,
                    },
                    waypoints: Vec::new(),
                    gripper_opening: None,
                },
            )],
            expected_revisions: BTreeMap::new(),
        },
        Vec::new(),
        "Inspect quartzneedle".into(),
    ))
    .await??;
    let run = within(execution.wait()).await??;
    lease.return_lease().await?;
    let history = HistoryTool::new(client);
    let definition = history.definition();
    assert!(definition.parameters.get("$schema").is_none());
    assert!(definition.parameters.get("$defs").is_none());
    assert!(definition.parameters["properties"]["run_id"]["anyOf"].is_array());
    let call = |arguments| RobotToolCall {
        id: "lookup".into(),
        name: definition.name.into(),
        arguments,
    };
    let search = history
        .execute(call(json!({"search": {"text": "quartzneedle"}})))
        .await;
    assert_eq!(search.data()["jobs"][0]["run_id"], run.id);
    let trace = history.execute(call(json!({"run_id": run.id}))).await;
    assert_eq!(trace.data()["run"]["phase"]["state"], "completed");
    assert_eq!(
        trace.data()["submission"]["purpose"],
        "Inspect quartzneedle"
    );
    for arguments in [
        json!({}),
        json!({"search": {}, "run_id": run.id}),
        json!({"run_id": ""}),
    ] {
        let invalid = history.execute(call(arguments)).await;
        assert!(matches!(invalid.outcome, RobotToolOutcome::InvalidInput(_)));
    }
    let missing = history
        .execute(call(json!({"run_id": "missing-run"})))
        .await;
    assert!(matches!(
        missing.outcome,
        RobotToolOutcome::Failed(Error::Http { status: 404, .. })
    ));
    Ok(())
}

struct ObstructedJawPlant {
    inner: NoPhysicsStandIn,
    blocked_at: Arc<Mutex<Option<f64>>>,
}

impl Plant for ObstructedJawPlant {
    fn pacing(&self) -> Pacing {
        self.inner.pacing()
    }

    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        self.inner.read_feedback_into(feedback)
    }

    fn command(
        &mut self,
        permit: &PlantWritePermit,
        positions: &[f64],
        seconds: f64,
    ) -> anyhow::Result<()> {
        self.inner.command(permit, positions, seconds)
    }

    fn command_gripper(&mut self, permit: &PlantWritePermit, angle: f64) -> anyhow::Result<()> {
        self.inner.command_gripper(
            permit,
            self.blocked_at
                .lock()
                .unwrap()
                .map_or(angle, |blocked_at| angle.max(blocked_at)),
        )
    }

    fn preflight(&mut self) -> anyhow::Result<()> {
        self.inner.preflight()
    }

    fn enable(&mut self, permit: &PlantWritePermit) -> anyhow::Result<()> {
        self.inner.enable(permit)
    }

    fn release(&mut self, permit: &PlantWritePermit) -> anyhow::Result<()> {
        self.inner.release(permit)
    }
}

struct TestServer {
    runtime: SimulatedServer,
    jaw_obstruction: Arc<Mutex<Option<f64>>>,
}

impl TestServer {
    async fn start() -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_with_jaw_blocked_at(None).await
    }

    async fn start_with_jaw_blocked_at(
        blocked_at: Option<f64>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_with_arms(&[ARM], blocked_at).await
    }

    async fn start_with_arms(
        arm_names: &[&str],
        blocked_at: Option<f64>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let initial_jaw_angle = if blocked_at.is_some() { 1.0 } else { 0.0 };
        Self::start_with_media(arm_names, initial_jaw_angle, blocked_at, None).await
    }

    async fn start_with_media(
        arm_names: &[&str],
        initial_jaw_angle: f64,
        blocked_at: Option<f64>,
        media_address: Option<std::net::SocketAddr>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let jaw_obstruction = Arc::new(Mutex::new(blocked_at));
        let plant_obstruction = Arc::clone(&jaw_obstruction);
        let runtime = SimulatedServer::start(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots"),
            arm_names,
            move || ObstructedJawPlant {
                inner: NoPhysicsStandIn::at(REST.to_vec(), 0.02).with_gripper(initial_jaw_angle),
                blocked_at: Arc::clone(&plant_obstruction),
            },
            stub_server_routes(),
            media_address,
        )
        .await?;
        Ok(Self {
            runtime,
            jaw_obstruction,
        })
    }
}
impl std::ops::Deref for TestServer {
    type Target = SimulatedServer;
    fn deref(&self) -> &Self::Target {
        &self.runtime
    }
}

fn agent(label: &str) -> LeaseRequest {
    LeaseRequest::new(LeaseHolder::Agent, label)
}

async fn within<T>(future: impl Future<Output = T>) -> Result<T, tokio::time::error::Elapsed> {
    tokio::time::timeout(Duration::from_secs(20), future).await
}

#[tokio::test(flavor = "multi_thread")]
async fn state_lists_the_arm_and_no_holder() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let state = within(client.state()).await??;
    assert_eq!(state.joint_names.len(), 5);
    assert_eq!(
        state
            .arms
            .iter()
            .map(|arm| arm.arm.as_str())
            .collect::<Vec<_>>(),
        [ARM]
    );
    assert!(state.lease.is_none());
    let description = within(client.describe_robot()).await??;
    let configured_arm = &description.arms[ARM];
    assert_eq!(configured_arm.joint_count, 5);
    assert!(configured_arm.supports_joint_moves);
    assert!(configured_arm.supports_pose_moves);
    assert!(configured_arm.has_gripper);
    drop(client);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn connecting_to_nothing_is_a_connection_error() -> TestResult {
    let result = RuaClient::connect("http://127.0.0.1:1").await;
    assert!(matches!(result, Err(Error::Connection(_))));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_lease_is_exclusive_revoked_and_returned() -> TestResult {
    let server = TestServer::start().await?;
    let first = server.connect().await?;
    let second = server.connect().await?;
    let mut lease_lost = first.lease_lost();

    let guard = within(first.acquire_lease(agent("first"))).await??;
    assert_eq!(guard.status().label, "first");
    let Err(Error::Connection(detail)) = within(first.acquire_lease(agent("overlapping"))).await?
    else {
        return Err("the same client must refuse a second lease while holding one".into());
    };
    assert!(detail.contains("already holds or is acquiring"));
    let Err(Error::LeaseHeldElsewhere(Some(holder))) =
        within(second.acquire_lease(agent("second"))).await?
    else {
        return Err("a second claim must be refused with the holder".into());
    };
    assert_eq!(holder.label, "first");

    within(second.revoke_lease()).await??;
    within(guard.lost()).await?;
    within(lease_lost.wait_for(|lost| *lost)).await??;

    let new_guard = within(first.acquire_lease(agent("again"))).await??;
    assert!(!*lease_lost.borrow());
    within(guard.lost()).await?;
    let stale_tools = RobotTools::new(&guard, ARM).with_operations(
        &[hebbian_rua::contracts::RobotToolOperation::SetGripper]
            .into_iter()
            .collect(),
    );
    let stale_gripper = within(stale_tools.execute(
        RobotToolCall {
            id: "stale".into(),
            name: "set_arm_gripper".into(),
            arguments: json!({"arm": ARM, "opening": 0.5}),
        },
        CommandOptions::default(),
    ))
    .await??;
    assert!(matches!(
        stale_gripper.outcome,
        RobotToolOutcome::Refused {
            reason: RejectionReason::LeaseHeldElsewhere,
            ..
        }
    ));
    within(new_guard.return_lease()).await??;
    let guard = within(second.acquire_lease(agent("returned"))).await??;
    within(guard.return_lease()).await??;

    let guard = within(first.acquire_lease(agent("drop"))).await??;
    drop(guard);
    within(async {
        loop {
            match second.acquire_lease(agent("next")).await {
                Err(Error::LeaseHeldElsewhere(_)) => tokio::task::yield_now().await,
                other => break other,
            }
        }
    })
    .await??;
    drop((first, second));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn retrying_revocation_does_not_revoke_a_replacement_lease() -> TestResult {
    let server = TestServer::start().await?;
    let holder = server.connect().await?;
    let original = within(holder.acquire_lease(agent("original"))).await??;
    let http = reqwest::Client::new();
    let instance: serde_json::Value = http
        .get(format!("{}/instance", server.url))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let revocation = json!({
        "request_id": uuid::Uuid::new_v4().to_string(),
        "server_instance_id": instance["id"],
    });
    let revoke_url = format!("{}/leases/revoke", server.url);
    http.post(&revoke_url)
        .json(&revocation)
        .send()
        .await?
        .error_for_status()?;
    within(original.lost()).await?;

    let replacement = server.connect().await?;
    let replacement_guard = within(replacement.acquire_lease(agent("replacement"))).await??;
    http.post(&revoke_url)
        .json(&revocation)
        .send()
        .await?
        .error_for_status()?;
    let attempted = server.connect().await?;
    assert!(matches!(
        within(attempted.acquire_lease(agent("later"))).await?,
        Err(Error::LeaseHeldElsewhere(Some(status))) if status.label == "replacement"
    ));
    within(replacement_guard.return_lease()).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_joint_move_completes_and_the_arm_rests_at_the_target() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("test"))).await??;

    within(client.enable(ARM)).await??;
    let record = within(lease.move_to_joints(ARM, vec![0.3, -0.4, 0.6, 0.1, 0.0], None)).await??;
    assert_eq!(record.outcome(), Some(CommandOutcome::Completed));

    let state = within(client.state()).await??;
    let arm = &state.arms[0];
    assert!((arm.measured_joints[0] - 0.3).abs() < 0.05);
    assert!((arm.measured_joints[1] + 0.4).abs() < 0.05);
    drop((lease, client));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_commands_surface_their_reason() -> TestResult {
    let server = TestServer::start().await?;
    let holder = server.connect().await?;
    let other = server.connect().await?;

    // WHY: The lease does not need the arm powered; a move on a disabled arm is refused with the way on.
    let lease = within(holder.acquire_lease(agent("holder"))).await??;
    let Err(Error::Refused { reason, detail }) =
        within(lease.move_to_joints(ARM, vec![0.1, -0.5, 0.5, 0.0, 0.0], None)).await?
    else {
        return Err("a move before enable must be refused".into());
    };
    assert_eq!(reason, RejectionReason::NotEnabled);
    assert!(detail.contains("enable"), "{detail}");

    assert!(matches!(
        within(other.acquire_lease(agent("other"))).await?,
        Err(Error::LeaseHeldElsewhere(_))
    ));

    within(holder.enable(ARM)).await??;
    let Err(Error::Refused { reason, .. }) =
        within(lease.move_to_joints(ARM, vec![0.1], None)).await?
    else {
        return Err("the wrong joint count must be refused".into());
    };
    assert_eq!(reason, RejectionReason::InvalidTarget);
    drop((lease, holder, other));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_move_is_an_incomplete_error() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("test"))).await??;
    within(client.enable(ARM)).await??;

    let stopper = server.connect().await?;
    let moving = lease.move_to_joints(ARM, vec![1.0, -0.5, 0.5, 0.0, 0.0], Some(0.05.try_into()?));
    let stopping = async {
        loop {
            let state = stopper.state().await?;
            if state.arms[0].active_command.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        stopper.stop(ARM).await
    };
    let (moved, stop_sent) = Box::pin(within(async { tokio::join!(moving, stopping) })).await?;
    stop_sent?;
    let Err(Error::Incomplete { outcome, .. }) = moved else {
        return Err("the move must end incomplete".into());
    };
    assert_eq!(outcome, CommandOutcome::Stopped);
    drop((lease, client, stopper));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_command_does_not_stop_the_holders_motion() -> TestResult {
    let server = TestServer::start().await?;
    let former = server.connect().await?;
    let holder = server.connect().await?;
    let former_lease = within(former.acquire_lease(agent("former"))).await??;
    within(former.enable(ARM)).await??;
    let lease = within(holder.take_lease(agent("holder"))).await??;

    // WHY: The holder starts a slow move that is still under way when the former holder's
    // guard, whose lease was taken, probes.
    let moving = lease.move_to_joints(ARM, vec![1.0, -0.5, 0.5, 0.0, 0.0], Some(0.05.try_into()?));
    let probing = async {
        former
            .wait_for_state(|state| state.arms[0].active_command.is_some())
            .await?;
        // WHY: A refused command moved nothing, so it must not send the stop a dropped command
        // sends: a stop is accepted from anyone and would cut short the holder's motion.
        let probe = former_lease
            .move_to_joints(ARM, vec![0.1, -0.5, 0.5, 0.0, 0.0], None)
            .await;
        assert!(matches!(probe, Err(Error::Refused { .. })), "{probe:?}");
        // CONSTRAINT: The server handles one connection's messages in order, so once this answer is
        // back any stop sent before it has been handled.
        let tool = former.state().await?.arms[0]
            .tool
            .clone()
            .ok_or("the arm reports no tool pose")?;
        former
            .preview_pose(
                ARM,
                PreviewPose {
                    max_joint_speed: None,
                    max_joint_acceleration: None,
                    max_joint_jerk: None,
                    position: tool.position,
                    orientation: None,
                },
            )
            .await?;
        let ended = tokio::time::timeout(
            Duration::from_millis(300),
            former.wait_for_state(|state| state.arms[0].active_command.is_none()),
        )
        .await;
        assert!(ended.is_err(), "the holder's move was cut short");
        holder.stop(ARM).await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let (moved, probed) = Box::pin(within(async { tokio::join!(moving, probing) })).await?;
    probed?;
    assert!(matches!(moved, Err(Error::Incomplete { .. })));
    drop((former_lease, lease, former, holder));
    Ok(())
}

fn joint_sequence_step(joints: Vec<f64>, at_seconds: Option<f64>) -> JobStep {
    JobStep::single(
        ARM,
        ArmCommand::Move {
            at_seconds,
            max_joint_acceleration: None,
            max_joint_jerk: None,
            waypoints: vec![],
            goal: JobMoveGoal::Joints {
                joints,
                max_joint_speed: None,
            },
            gripper_opening: None,
            max_joint_speed: None,
        },
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn compiled_job_can_run_and_continue_under_a_live_lease() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let source = Job {
        steps: vec![
            joint_sequence_step(vec![0.2, -0.5, 0.5, 0.0, 0.0], None),
            joint_sequence_step(vec![-0.2, -0.5, 0.5, 0.0, 0.0], None),
        ],
        expected_revisions: BTreeMap::default(),
    };
    let CompilationOutcome::Compiled { artifact } = within(client.compile_job(&source)).await??
    else {
        return Err("valid source failed compilation".into());
    };
    let state = client.get_state().await?;
    assert!(state.lease.is_none());
    assert!(state.arms.iter().all(|arm| arm.active_command.is_none()));
    let inspection = client
        .inspect_compiled_job(&artifact.compilation_id)
        .await?;
    assert_eq!(inspection.source, source);

    let lease = within(client.acquire_lease(agent("test"))).await??;
    let disabled = within(lease.run_compiled_job(
        &artifact.compilation_id,
        BTreeMap::new(),
        "Verify robot execution".into(),
    ))
    .await??;
    assert!(matches!(
        disabled.phase,
        JobRunPhase::Stopped {
            failure: hebbian_rua::contracts::ExecutionFailure::Preparation {
                step: 0,
                reason: RejectionReason::NotEnabled,
                ..
            }
        }
    ));
    assert_eq!(disabled.steps.len(), 0);
    within(client.enable(ARM)).await??;
    let explicit = within(lease.run_compiled_job(
        &artifact.compilation_id,
        BTreeMap::new(),
        "Verify robot execution".into(),
    ))
    .await??;
    assert_eq!(explicit.phase, JobRunPhase::Completed);
    assert_eq!(explicit.steps.len(), 2);
    assert_eq!(
        explicit.steps[1][0].record.destination_joints(),
        Some([-0.2, -0.5, 0.5, 0.0, 0.0].as_slice())
    );
    let mut revised_source = source;
    revised_source
        .steps
        .push(joint_sequence_step(vec![0.1, -0.5, 0.5, 0.0, 0.0], None));
    let CompilationOutcome::Compiled { artifact: revised } =
        client.compile_job(&revised_source).await?
    else {
        return Err("appended program failed compilation".into());
    };
    let continuation = hebbian_rua::contracts::JobContinuation {
        prior_job_run_id: explicit.id.clone(),
        next_step: 2,
    };
    let continuation_id = lease
        .continue_compiled_job(
            &revised.compilation_id,
            BTreeMap::new(),
            continuation.clone(),
            "Verify robot execution".into(),
        )
        .await?;
    let continued = within(client.wait_for_job_run(&continuation_id)).await??;
    assert_eq!(continued.phase, JobRunPhase::Completed);
    assert_eq!(continued.continuation, Some(continuation));
    assert_eq!(continued.steps.len(), 1);
    assert_eq!(
        continued.steps[0][0].record.destination_joints(),
        Some([0.1, -0.5, 0.5, 0.0, 0.0].as_slice())
    );
    let repeated = lease
        .continue_compiled_job(
            &revised.compilation_id,
            BTreeMap::new(),
            hebbian_rua::contracts::JobContinuation {
                prior_job_run_id: explicit.id.clone(),
                next_step: 1,
            },
            "Verify robot execution".into(),
        )
        .await;
    assert!(matches!(repeated, Err(Error::Http { status: 409, .. })));
    assert_ne!(disabled.id, explicit.id);
    drop((lease, client));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn rehome_job_uses_the_pose_saved_when_the_arm_was_enabled() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("rehome job"))).await??;
    within(client.enable(ARM)).await??;
    let saved_home = client.state().await?.arms.remove(0).measured_joints;
    within(lease.move_to_joints(ARM, vec![0.2, -0.5, 0.5, 0.0, 0.0], None)).await??;
    let rehomed = within(lease.run_job(
        Job {
            steps: vec![JobStep::single(
                ARM,
                ArmCommand::Rehome {
                    kind: hebbian_rua::contracts::RehomeKind::Rehome,
                },
            )],
            expected_revisions: BTreeMap::new(),
        },
        "Verify robot execution".into(),
    ))
    .await??;
    assert_eq!(rehomed.phase, JobRunPhase::Completed);
    let [home_step] = rehomed.steps.as_slice() else {
        return Err("expected one completed home step".into());
    };
    assert_eq!(
        home_step[0].record.destination_joints(),
        Some(saved_home.as_slice())
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn joint_stream_job_accepts_live_targets_and_cancels_under_its_lease() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("manual stream job"))).await??;
    within(client.enable(ARM)).await??;
    let source = Job {
        steps: vec![JobStep::single(
            ARM,
            ArmCommand::JointStream {
                kind: hebbian_rua::contracts::JointStreamKind::JointStream,
                joints: REST.to_vec(),
                gripper_opening: None,
                max_joint_speed: None,
            },
        )],
        expected_revisions: BTreeMap::new(),
    };
    let execution = within(lease.start_job_execution(
        source.clone(),
        Vec::new(),
        "Verify robot execution".into(),
    ))
    .await??;
    let run_id = uuid::Uuid::parse_str(execution.id())?;
    let goal = vec![0.2, -0.5, 0.5, 0.0, 0.0];
    let update = within(lease.update_stream_goal(run_id, 1, goal.clone(), None, None)).await??;
    let [entry] = update.as_slice() else {
        return Err("expected one stream command record".into());
    };
    assert!(matches!(
        &entry.record.command,
        hebbian_rua::contracts::RecordedCommand::JointStream { goal_joints, .. }
            if *goal_joints == goal
    ));
    let stale = lease
        .update_stream_goal(run_id, 1, REST.to_vec(), None, None)
        .await;
    assert!(matches!(
        stale,
        Err(Error::Refused {
            reason: RejectionReason::InvalidTarget,
            ..
        })
    ));
    within(lease.cancel_operation(run_id)).await??;
    let run = within(execution.wait()).await??;
    assert!(matches!(
        run.phase,
        JobRunPhase::Stopped {
            failure: ExecutionFailure::Cancellation { .. }
        }
    ));
    let released = within(lease.start_job_execution(
        source.clone(),
        Vec::new(),
        "Verify robot execution".into(),
    ))
    .await??;
    let released_id = uuid::Uuid::parse_str(released.id())?;
    within(lease.update_stream_goal(released_id, 1, goal, None, None)).await??;
    within(lease.finish_stream(released_id)).await??;
    let run = within(released.wait()).await??;
    assert_eq!(run.phase, JobRunPhase::Completed);
    assert_eq!(run.steps[0][0].record.detail(), Some("Stream released"));
    let handed_off =
        within(lease.start_job_execution(source, Vec::new(), "Verify robot execution".into()))
            .await??;
    let handed_off_id = uuid::Uuid::parse_str(handed_off.id())?;
    let other_client = server.connect().await?;
    let replacement = within(other_client.take_lease(agent("replacement"))).await??;
    let rejected = replacement
        .update_stream_goal(handed_off_id, 1, REST.to_vec(), None, None)
        .await;
    assert!(matches!(
        rejected,
        Err(Error::Refused {
            reason: RejectionReason::StreamEnded | RejectionReason::LeaseHeldElsewhere,
            ..
        })
    ));
    let run = within(handed_off.wait()).await??;
    assert!(matches!(run.phase, JobRunPhase::Stopped { .. }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn source_job_can_acknowledge_controller_admission_before_motion_finishes() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(ARM)).await??;
    let transport = reqwest::Client::new();
    let instance = client.get_server_instance().await?;
    let grant: hebbian_rua::contracts::LeaseGrant = transport
        .post(format!("{}/leases", server.url))
        .json(&json!({
            "request_id": uuid::Uuid::new_v4(),
            "server_instance_id": instance.id,
            "take": false,
            "request": { "holder": "manual", "label": "manual job" },
        }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let target = vec![0.8, -0.5, 0.5, 0.0, 0.0];
    let id = uuid::Uuid::new_v4();
    transport
        .post(format!("{}/jobs", server.url))
        .json(&hebbian_rua::contracts::StartJobRequest {
            purpose: "Verify robot execution".into(),
            trace_context: None,
            request_id: id.to_string(),
            server_instance_id: instance.id,
            lease_token: grant.lease_token,
            job: Job {
                steps: vec![joint_sequence_step(target.clone(), Some(2.0))],
                expected_revisions: BTreeMap::new(),
            },
            capture_cameras: Vec::new(),
            await_first_admission: true,
            demonstration_label: None,
        })
        .send()
        .await?
        .error_for_status()?;
    let active: hebbian_rua::contracts::OperationStatus = transport
        .get(format!("{}/operations/{id}", server.url))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let hebbian_rua::contracts::OperationStatus::Active { records } = active else {
        return Err("job response preceded controller admission".into());
    };
    assert_eq!(
        records[0].record.destination_joints(),
        Some(target.as_slice())
    );
    client.cancel_job_run(&id.to_string()).await?;
    within(client.wait_for_job_run(&id.to_string())).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn continuing_with_revised_remaining_steps_preserves_the_attempted_prefix() -> TestResult {
    let prefix_arm = "prefix_arm";
    let server = TestServer::start_with_arms(&[prefix_arm, ARM], None).await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("revise remaining steps"))).await??;
    within(client.enable(prefix_arm)).await??;
    within(client.enable(ARM)).await??;
    let first = JobStep::single(
        prefix_arm,
        ArmCommand::Gripper {
            gripper_opening: 0.3,
            max_joint_speed: None,
        },
    );
    let invalid = joint_sequence_step(vec![100.0, -0.5, 0.5, 0.0, 0.0], None);
    let program = |steps| Job {
        steps,
        expected_revisions: BTreeMap::new(),
    };
    let stopped = within(lease.run_job(
        program(vec![first.clone(), invalid.clone()]),
        "Verify robot execution".into(),
    ))
    .await??;
    assert_eq!(stopped.steps.len(), 1);
    assert_eq!(stopped.steps[0][0].arm, prefix_arm);
    assert!(matches!(
        stopped.phase,
        JobRunPhase::Stopped {
            failure: ExecutionFailure::Preparation { step: 1, .. }
        }
    ));
    within(lease.set_gripper(prefix_arm, 0.75.try_into()?, None)).await??;

    let invalid_revision = within(lease.continue_job_execution(
        &stopped.id,
        program(vec![invalid]),
        Vec::new(),
        "Verify robot execution".into(),
    ))
    .await??;
    let rejected = within(invalid_revision.wait()).await??;
    assert_eq!(rejected.steps.len(), 0, "{rejected:?}");
    assert!(matches!(
        rejected.phase,
        JobRunPhase::Stopped {
            failure: ExecutionFailure::Preparation { step: 1, .. }
        }
    ));

    let replacement = joint_sequence_step(vec![-0.2, -0.5, 0.5, 0.0, 0.0], None);
    let prior_reference = format!("{}~{}", invalid_revision.server_instance_id(), rejected.id);
    let execution = within(lease.continue_job_execution(
        &prior_reference,
        program(vec![replacement.clone()]),
        Vec::new(),
        "Verify robot execution".into(),
    ))
    .await??;
    let completed = within(execution.wait()).await??;
    assert_eq!(completed.phase, JobRunPhase::Completed);
    assert_eq!(completed.arms, vec![ARM]);
    assert_eq!(completed.requested_steps, vec![first, replacement]);
    assert_eq!(
        completed.continuation,
        Some(hebbian_contracts::JobContinuation {
            prior_job_run_id: rejected.id,
            next_step: 1,
        })
    );
    assert_eq!(completed.steps.len(), 1);
    assert_eq!(
        completed.steps[0][0].record.destination_joints(),
        Some([-0.2, -0.5, 0.5, 0.0, 0.0].as_slice())
    );
    let state = client.get_state().await?;
    let opening = state
        .arms
        .iter()
        .find(|arm| arm.arm == prefix_arm)
        .and_then(|arm| arm.gripper_opening);
    assert!(opening.is_some_and(|opening| (opening - 0.75).abs() < 0.02));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn imported_compilations_rebuild_source_without_trusting_saved_operations() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let source = Job {
        steps: vec![JobStep::single(
            ARM,
            ArmCommand::Gripper {
                gripper_opening: 0.8,
                max_joint_speed: None,
            },
        )],
        expected_revisions: BTreeMap::new(),
    };
    let CompilationOutcome::Compiled { artifact } = client.compile_job(&source).await? else {
        return Err("valid source failed compilation".into());
    };
    let mut exported = *artifact;
    exported.compiler_version = "previous-compiler".into();
    exported.server_instance_id = "another-server".into();
    exported.compiled.steps.clear();
    exported.targets.clear();
    let CompilationOutcome::Compiled { artifact: imported } =
        client.import_compiled_job(&exported).await?
    else {
        return Err("valid exported source failed import".into());
    };
    assert_ne!(imported.compilation_id, exported.compilation_id);
    assert_eq!(imported.source, source);
    assert_eq!(imported.compiled.steps.len(), 1);
    assert_eq!(
        imported.compiled.steps[0][ARM].action,
        hebbian_rua::contracts::CompiledArmCommand::Gripper {
            opening: 0.8.try_into().unwrap(),
            max_joint_speed: None,
        }
    );
    assert!(client.get_state().await?.lease.is_none());
    assert_eq!(exported.schema_version, 3);
    let mut legacy = serde_json::to_value(&exported)?;
    legacy["schema_version"] = json!(1);
    legacy["source"]["steps"][0]["arms"][ARM]["goal"] = serde_json::Value::Null;
    let rejected = reqwest::Client::new()
        .post(format!("{}/jobs/compiled/import", server.url))
        .json(&legacy)
        .send()
        .await?;
    assert_eq!(rejected.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        rejected
            .text()
            .await?
            .contains("Unsupported compilation schema")
    );
    Ok(())
}

async fn completed_instance_job(
    client: &RuaClient,
    instance_id: &str,
    job_id: &str,
) -> Result<hebbian_rua::contracts::JobRun, Box<dyn std::error::Error>> {
    Ok(
        within(client.wait_instance_job_run_completion(instance_id, job_id))
            .await??
            .ok_or("compiled execution did not finish")?,
    )
}

async fn assert_job_cancel_rejects_stale_instance(client: &RuaClient, job_run_id: &str) {
    let stale_instance = uuid::Uuid::new_v4().to_string();
    assert!(matches!(
        client
            .cancel_instance_job_run(&stale_instance, job_run_id)
            .await,
        Err(hebbian_rua::Error::Http { status: 409, .. })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn compiled_submission_retries_share_one_physical_execution() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let source = Job {
        steps: vec![JobStep::single(
            ARM,
            ArmCommand::Gripper {
                gripper_opening: 0.8,
                max_joint_speed: None,
            },
        )],
        expected_revisions: BTreeMap::new(),
    };
    let CompilationOutcome::Compiled { artifact } = client.compile_job(&source).await? else {
        return Err("valid source failed compilation".into());
    };
    within(client.enable(ARM)).await??;
    let transport = reqwest::Client::new();
    let instance = client.get_server_instance().await?;
    let grant: hebbian_rua::contracts::LeaseGrant = transport
        .post(format!("{}/leases", server.url))
        .json(&json!({
            "request_id": uuid::Uuid::new_v4().to_string(),
            "server_instance_id": instance.id,
            "take": false,
            "request": {
                "holder": "agent",
                "label": "submission-retry-test",
                "required_cameras": [],
                "on_interruption": "wait_for_approval",
            }
        }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let submission = hebbian_rua::contracts::RunCompiledJobRequest {
        purpose: "Verify robot execution".into(),
        trace_context: None,
        continuation: None,
        request_id: uuid::Uuid::new_v4().to_string(),
        server_instance_id: instance.id,
        compilation_id: artifact.compilation_id,
        lease_token: grant.lease_token,
        expected_revisions: BTreeMap::new(),
    };
    let submit = || {
        transport
            .post(format!("{}/jobs/compiled/run", server.url))
            .json(&submission)
            .send()
    };
    let (first, retry) = tokio::join!(submit(), submit());
    let first_id: String = first?.error_for_status()?.json().await?;
    let retry_id: String = retry?.error_for_status()?.json().await?;
    assert_eq!(first_id, submission.request_id);
    assert_eq!(first_id, retry_id);
    let completed =
        completed_instance_job(&client, &submission.server_instance_id, &first_id).await?;
    assert_job_cancel_rejects_stale_instance(&client, &first_id).await;
    assert_eq!(completed.phase, JobRunPhase::Completed);
    assert_eq!(completed.steps.len(), 1);
    let command_id = completed.steps[0][0].record.command_id.clone();

    let retried_id: String = submit().await?.error_for_status()?.json().await?;
    assert_eq!(retried_id, first_id);
    let after_retry = client
        .inspect_instance_run(&submission.server_instance_id, &retried_id)
        .await?;
    assert_eq!(after_retry.steps[0][0].record.command_id, command_id);

    let reused_for_command = transport
        .post(format!("{}/commands", server.url))
        .json(&json!({
            "operation_id": submission.request_id,
            "server_instance_id": submission.server_instance_id,
            "lease_token": submission.lease_token,
            "arm": ARM,
            "command": { "kind": "disable" },
        }))
        .send()
        .await?;
    assert_eq!(reused_for_command.status(), reqwest::StatusCode::CONFLICT);

    assert_cancelled_program_cannot_start(&transport, &server.url, &client, &submission).await?;

    let mut conflicting = submission;
    conflicting.compilation_id = uuid::Uuid::new_v4().to_string();
    let refused = transport
        .post(format!("{}/jobs/compiled/run", server.url))
        .json(&conflicting)
        .send()
        .await?;
    assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
    assert!(refused.text().await?.contains("different work"));
    let missing = transport
        .get(format!(
            "{}/jobs/compiled/{}",
            server.url, conflicting.compilation_id
        ))
        .send()
        .await?;
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    Ok(())
}

async fn assert_cancelled_program_cannot_start(
    transport: &reqwest::Client,
    server_url: &str,
    client: &RuaClient,
    submission: &hebbian_rua::contracts::RunCompiledJobRequest,
) -> TestResult {
    let mut cancelled = submission.clone();
    cancelled.request_id = uuid::Uuid::new_v4().to_string();
    let cancellation = transport
        .post(format!(
            "{server_url}/operations/{}/cancel",
            cancelled.request_id
        ))
        .json(&json!({
            "server_instance_id": cancelled.server_instance_id,
            "lease_token": cancelled.lease_token,
        }))
        .send()
        .await?;
    assert_eq!(cancellation.status(), reqwest::StatusCode::NO_CONTENT);
    let cancelled_submission = transport
        .post(format!("{server_url}/jobs/compiled/run"))
        .json(&cancelled)
        .send()
        .await?;
    assert_eq!(cancelled_submission.status(), reqwest::StatusCode::CONFLICT);
    assert!(
        cancelled_submission
            .text()
            .await?
            .contains("cancelled before admission")
    );
    assert!(matches!(
        client.inspect_run(&cancelled.request_id).await,
        Err(Error::Http { status: 404, .. })
    ));

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preview_answers_without_moving_the_arm() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let without_lease = client
        .preview_poses(&PosePreviewBatchRequest {
            arm: "unknown".into(),
            poses: vec![PosePreviewCandidate {
                id: uuid::Uuid::new_v4().to_string(),
                label: None,
                pose: PreviewPose {
                    max_joint_speed: None,
                    max_joint_acceleration: None,
                    max_joint_jerk: None,
                    position: [0.0; 3],
                    orientation: None,
                },
            }],
        })
        .await?;
    assert!(matches!(
        without_lease.results[0].answer,
        PreviewAnswer::Refused { .. }
    ));
    let _lease = within(client.acquire_lease(agent("test"))).await??;
    within(client.enable(ARM)).await??;
    let before = within(client.state()).await??.arms.remove(0);
    let reachable = PreviewPose {
        max_joint_speed: None,
        max_joint_acceleration: None,
        max_joint_jerk: None,
        position: before
            .tool
            .as_ref()
            .ok_or("the arm reports no tool pose")?
            .position,
        orientation: None,
    };
    let (valid_preview, unknown_arm_preview) = tokio::join!(
        client.preview_pose(ARM, reachable.clone()),
        client.preview_pose("unknown", reachable.clone()),
    );
    assert!(valid_preview.is_ok());
    assert!(matches!(unknown_arm_preview, Err(Error::Refused { .. })));

    assert_http_pose_preview_batch(&client, reachable).await?;

    within(client.preview_pose(
        ARM,
        PreviewPose {
            max_joint_speed: None,
            max_joint_acceleration: None,
            max_joint_jerk: None,
            position: [50.0, 50.0, 50.0],
            orientation: None,
        },
    ))
    .await??;
    let after = within(client.state()).await??.arms.remove(0);
    assert_eq!(after.mode, before.mode);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn per_move_caps_are_resolved_the_same_in_preview_and_execution() -> TestResult {
    use hebbian_rua::contracts::{EffectiveMotionLimits, RecordedCommand};

    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("motion limits"))).await??;
    within(client.enable(ARM)).await??;
    let state = within(client.state()).await??;
    let arm = &state.arms[0];
    let tool = arm.tool.as_ref().ok_or("expected tool feedback")?;
    let requested = PreviewPose {
        position: tool.position,
        orientation: None,
        max_joint_speed: Some(0.4.try_into()?),
        max_joint_acceleration: Some(0.7),
        max_joint_jerk: Some(2.0),
    };
    let preview = within(client.preview_pose(ARM, requested.clone())).await??;
    let expected = EffectiveMotionLimits {
        max_joint_speed: 0.4,
        max_joint_acceleration: 0.7,
        max_joint_jerk: 2.0,
    };
    assert_eq!(preview.effective_motion_limits, Some(expected));

    let mut target = arm.measured_joints.clone();
    target[0] += 0.05;
    let invalid = client
        .preview_pose(
            ARM,
            PreviewPose {
                max_joint_jerk: Some(1e6),
                ..requested
            },
        )
        .await;
    assert!(matches!(
        invalid,
        Err(Error::Refused {
            reason: RejectionReason::InvalidTarget,
            ..
        })
    ));
    let rejected = lease
        .move_to_joints_with(
            ARM,
            target.clone(),
            requested.max_joint_speed,
            CommandOptions {
                max_joint_jerk: Some(1e6),
                ..CommandOptions::default()
            },
        )
        .await;
    assert!(matches!(
        rejected,
        Err(Error::Refused {
            reason: RejectionReason::InvalidTarget,
            ..
        })
    ));

    let record = within(lease.move_to_joints_with(
        ARM,
        target,
        requested.max_joint_speed,
        CommandOptions {
            max_joint_acceleration: requested.max_joint_acceleration,
            max_joint_jerk: requested.max_joint_jerk,
            ..CommandOptions::default()
        },
    ))
    .await??;
    let RecordedCommand::Move {
        effective_motion_limits,
        ..
    } = record.command
    else {
        return Err("expected a move record".into());
    };
    assert_eq!(effective_motion_limits, Some(expected));
    Ok(())
}

async fn assert_http_pose_preview_batch(client: &RuaClient, reachable: PreviewPose) -> TestResult {
    let candidates = [
        "00000000-0000-4000-8000-000000000001",
        "00000000-0000-4000-8000-000000000002",
    ];
    let batch = within(
        client.preview_poses(&PosePreviewBatchRequest {
            arm: ARM.into(),
            poses: candidates
                .iter()
                .enumerate()
                .map(|(index, id)| PosePreviewCandidate {
                    id: (*id).to_owned(),
                    label: (index == 0).then(|| "approach".into()),
                    pose: if index == 1 {
                        PreviewPose {
                            max_joint_speed: None,
                            max_joint_acceleration: None,
                            max_joint_jerk: None,
                            position: [0.2, 0.0, 0.2],
                            orientation: Some(PoseOrientation::Quaternion {
                                quaternion: [0.0; 4],
                            }),
                        }
                    } else {
                        reachable.clone()
                    },
                })
                .collect(),
        }),
    )
    .await??;
    assert_eq!(
        batch
            .results
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        candidates
    );
    assert!(
        batch
            .results
            .iter()
            .all(|item| matches!(item.answer, PreviewAnswer::Projected { .. }))
    );
    assert_eq!(batch.results[0].label.as_deref(), Some("approach"));
    let PreviewAnswer::Projected { projection } = &batch.results[1].answer else {
        return Err("invalid orientation did not report an outcome".into());
    };
    assert!(matches!(
        projection.outcome,
        ProjectionOutcome::Unavailable { .. }
    ));
    let duplicate = PosePreviewCandidate {
        id: candidates[0].to_owned(),
        label: None,
        pose: PreviewPose {
            max_joint_speed: None,
            max_joint_acceleration: None,
            max_joint_jerk: None,
            position: [0.2, 0.0, 0.2],
            orientation: None,
        },
    };
    let invalid = client
        .preview_poses(&PosePreviewBatchRequest {
            arm: ARM.into(),
            poses: vec![duplicate.clone(), duplicate],
        })
        .await;
    assert!(matches!(invalid, Err(Error::Http { status: 400, .. })));

    Ok(())
}

fn note(text: &str) -> Result<RunEvent, serde_json::Error> {
    serde_json::from_value(serde_json::json!({"type": "notes_update", "notes": [text]}))
}

async fn next_event(
    updates: &mut tokio::sync::broadcast::Receiver<RunUpdate>,
) -> Result<(u64, RunEvent), Box<dyn std::error::Error>> {
    loop {
        if let RunUpdate::Event { seq, event, .. } = updates.recv().await? {
            return Ok((seq, event));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn run_telemetry_resumes_after_the_last_event_sequence_number() -> TestResult {
    let server = TestServer::start().await?;
    let producer = server.connect().await?;
    within(producer.state()).await??;
    producer.record_run_event(note("first")?).await?;
    producer.record_run_event(note("second")?).await?;

    let options = |run_after| ConnectOptions {
        server: server.url.clone(),
        run_after,
    };
    let (watcher, mut updates) = RuaClient::connect_with(options(Some(0))).await?;
    let (first_seq, first) = within(next_event(&mut updates)).await??;
    let (second_seq, second) = within(next_event(&mut updates)).await??;
    assert_eq!(first, note("first")?);
    assert_eq!(second, note("second")?);
    assert!(first_seq < second_seq);

    producer.record_run_event(note("third")?).await?;
    let (third_seq, _) = within(next_event(&mut updates)).await??;

    let (resumed_server, mut resumed_updates) =
        RuaClient::connect_with(options(Some(second_seq))).await?;
    let (resumed_seq, resumed_event) = within(next_event(&mut resumed_updates)).await??;
    assert_eq!(resumed_seq, third_seq);
    assert_eq!(resumed_event, note("third")?);
    drop((producer, watcher, resumed_server));
    Ok(())
}

fn stub_server_routes() -> axum::Router {
    axum::Router::new()
        .route(
            "/recording/status",
            axum::routing::get(|| async { axum::Json(serde_json::json!({"state": "idle"})) }),
        )
        .route(
            "/media/status",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "service": {"state": "running"},
                    "cameras": {
                        "wrist": {"state": "disconnected"},
                        "front": {"state": "capturing", "publication": {"state": "publishing"}}
                    }
                }))
            }),
        )
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_carry_a_trace_context_and_an_expected_revision() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("test"))).await??;
    let trace_context = TraceContext {
        traceparent: "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_owned(),
        tracestate: None,
    };
    let record = within(client.enable_with(
        ARM,
        CommandOptions {
            max_joint_acceleration: None,
            max_joint_jerk: None,
            trace_context: Some(trace_context.clone()),
            ..CommandOptions::default()
        },
    ))
    .await??;
    assert_eq!(record.trace_context, Some(trace_context));

    let expecting = |revision| CommandOptions {
        max_joint_acceleration: None,
        max_joint_jerk: None,
        expected_revisions: BTreeMap::from([(ARM.to_owned(), revision)]),
        ..CommandOptions::default()
    };
    let current = within(client.state()).await??.arms[0].revision;
    let stale =
        within(lease.move_to_joints_with(ARM, REST.to_vec(), None, expecting(current + 1))).await?;
    assert!(matches!(
        stale,
        Err(Error::Refused {
            reason: RejectionReason::StaleRevision,
            ..
        })
    ));
    within(lease.move_to_joints_with(ARM, REST.to_vec(), None, expecting(current))).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_job_stops_and_is_published_on_the_updates() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("test"))).await??;
    within(client.enable(ARM)).await??;
    let completion_client = server.connect().await?;
    completion_client.close_event_stream();
    assert!(matches!(
        within(completion_client.wait_for_job_run("missing-execution")).await?,
        Err(Error::Http { status: 404, .. })
    ));
    let mut updates = client.job_run_updates();
    let id = within(lease.start_job(
        Job {
            steps: vec![JobStep::single(
                ARM,
                ArmCommand::Move {
                    at_seconds: None,
                    max_joint_acceleration: None,
                    max_joint_jerk: None,
                    waypoints: vec![],
                    goal: JobMoveGoal::Joints {
                        joints: vec![1.0, -0.5, 0.5, 0.0, 0.0],
                        max_joint_speed: Some(0.05),
                    },
                    gripper_opening: None,
                    max_joint_speed: None,
                },
            )],
            expected_revisions: BTreeMap::default(),
        },
        "Verify robot execution".into(),
    ))
    .await??;
    within(lease.cancel_operation(uuid::Uuid::parse_str(&id)?)).await??;
    let ended = within(completion_client.wait_for_job_run(&id)).await??;
    assert!(matches!(ended.phase, JobRunPhase::Stopped { .. }));
    let published = within(updates.wait_for(|job_run| {
        job_run
            .as_ref()
            .is_some_and(|job_run| job_run.id == id && job_run.phase == ended.phase)
    }))
    .await??;
    drop(published);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn taking_the_lease_stops_the_previous_holders_job() -> TestResult {
    let server = TestServer::start().await?;
    let first = server.connect().await?;
    let second = server.connect().await?;
    let first_lease = within(first.acquire_lease(agent("first"))).await??;
    within(first.enable(ARM)).await??;
    let id = within(first_lease.start_job(
        Job {
            steps: vec![JobStep::single(
                ARM,
                ArmCommand::Move {
                    at_seconds: None,
                    max_joint_acceleration: None,
                    max_joint_jerk: None,
                    waypoints: vec![],
                    goal: JobMoveGoal::Joints {
                        joints: vec![1.0, -0.5, 0.5, 0.0, 0.0],
                        max_joint_speed: Some(0.05),
                    },
                    gripper_opening: None,
                    max_joint_speed: None,
                },
            )],
            expected_revisions: BTreeMap::default(),
        },
        "Verify robot execution".into(),
    ))
    .await??;
    within(first.wait_for_state(|state| state.arms[0].active_command.is_some())).await??;
    let _replacement = within(second.take_lease(agent("replacement"))).await??;
    let outcome = within(first.wait_for_job_run(&id)).await??;
    assert!(matches!(outcome.phase, JobRunPhase::Stopped { .. }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_out_of_range_sequence_target_prevents_the_first_step_from_running() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("test"))).await??;
    within(client.enable(ARM)).await??;
    let steps = [vec![100.0, -0.5, 0.5, 0.0, 0.0], REST.to_vec()]
        .into_iter()
        .map(|joints| joint_sequence_step(joints, None))
        .collect();
    let id = within(lease.start_job(
        Job {
            steps,
            expected_revisions: BTreeMap::default(),
        },
        "Verify robot execution".into(),
    ))
    .await??;
    let outcome = within(client.wait_for_job_run(&id)).await??;
    assert!(
        matches!(
            outcome.phase,
            JobRunPhase::Stopped {
                failure: ExecutionFailure::Preparation {
                    step: 0,
                    reason: RejectionReason::InvalidTarget,
                    ..
                },
            }
        ),
        "{outcome:?}"
    );
    assert!(outcome.steps.is_empty(), "{outcome:?}");
    Ok(())
}

async fn assert_model_tool_batches(tools: &RobotTools<&hebbian_rua::LeaseGuard>) -> TestResult {
    let call = |name: &str, arguments| RobotToolCall {
        id: "call-1".into(),
        name: name.into(),
        arguments,
    };
    let batch = tools
        .execute_calls(
            vec![
                call("observe_robot", json!({"wait_seconds": 0.01})),
                call(
                    "preview_pose",
                    json!({"poses": [{"pose": {"position_mm": [200.0, 0.0, 200.0]}}]}),
                ),
                call("observe_robot", json!({"wait_seconds": 11})),
            ],
            CommandOptions::default(),
        )
        .await;
    assert_eq!(batch.len(), 3);
    assert!(matches!(batch[0].outcome, RobotToolOutcome::Returned(_)));
    assert!(matches!(batch[1].outcome, RobotToolOutcome::Returned(_)));
    assert!(matches!(
        batch[2].outcome,
        RobotToolOutcome::InvalidInput(_)
    ));
    let completed = within(tools.execute_calls(
        vec![
            call(
                "set_arm_gripper",
                json!({"arm": ARM, "opening": 0.4, "max_joint_speed_degrees_per_second": 999.0_f64.to_degrees()}),
            ),
            call("observe_robot", json!({"wait_seconds": 0})),
        ],
        CommandOptions::default(),
    ))
    .await?;
    let RobotToolOutcome::Returned(gripper) = &completed[0].outcome else {
        return Err("gripper batch operation did not complete".into());
    };
    assert_eq!(gripper["phase"]["completion"]["outcome"], "completed");
    assert_eq!(gripper["phase"]["completion"]["gripper"]["kind"], "reached");
    let profile_speed = tools.context().await?.server["max_joint_speed_degrees_per_second"]
        .as_f64()
        .ok_or("missing speed")?;
    let expected_speed = (profile_speed * 10.0).round() / 10.0;
    assert_eq!(
        completed[0].model_data()["joint_speed_degrees_per_second"],
        expected_speed
    );
    assert!(matches!(
        completed[1].outcome,
        RobotToolOutcome::Returned(_)
    ));
    let trace_context = TraceContext {
        traceparent: "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01".into(),
        tracestate: None,
    };
    let traced_stop = tools
        .execute_calls(
            vec![call("stop", json!({}))],
            CommandOptions {
                max_joint_acceleration: None,
                max_joint_jerk: None,
                trace_context: Some(trace_context.clone()),
                ..CommandOptions::default()
            },
        )
        .await;
    let RobotToolOutcome::Returned(stop) = &traced_stop[0].outcome else {
        return Err("traced stop did not complete".into());
    };
    // CONSTRAINT: The trace context reaches the server (see the command-level test); the model view omits it.
    assert!(stop.get("trace_context").is_some());
    assert!(traced_stop[0].model_data().get("trace_context").is_none());
    Ok(())
}

async fn assert_constrained_tool_move(
    tools: &RobotTools<&hebbian_rua::LeaseGuard>,
    client: &RuaClient,
) -> TestResult {
    let examples: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/model-tool-simulation.json"
    ))?;
    let tool_pose = client.state().await?.arms[0]
        .tool
        .clone()
        .ok_or("missing tool pose")?;
    let limited = within(tools.execute(
        RobotToolCall { id: "limited".into(), name: "move_arms".into(), arguments: json!({"goals": { (ARM): {"position_mm": examples["limited_position_millimeters"], "orientation": {"quaternion": tool_pose.quaternion}}}}) },
        CommandOptions::default(),
    )).await??;
    let RobotToolOutcome::Incomplete(limited) = limited.outcome else {
        return Err("constrained move was not reported as incomplete".into());
    };
    assert_eq!(limited["status"], "limited");
    Ok(())
}

async fn assert_model_pose_previews(
    client: &RuaClient,
    lease: &hebbian_rua::LeaseGuard,
    tools: &RobotTools<&hebbian_rua::LeaseGuard>,
) -> TestResult {
    let call = |name: &str, arguments| RobotToolCall {
        id: "call-1".into(),
        name: name.into(),
        arguments,
    };
    let preview_position = client.state().await?.arms[0]
        .tool
        .as_ref()
        .ok_or("missing tool pose")?
        .position;
    let preview = tools
        .execute(
            call("preview_pose", json!({"poses": [
                {"pose": {"position_mm": preview_position.map(|coordinate| coordinate * 1000.0)}},
                {"pose": {"position_mm": [50000.0, 50000.0, 50000.0]}}
            ]})),
            CommandOptions::default(),
        )
        .await?;
    let RobotToolOutcome::Returned(projection) = &preview.outcome else {
        return Err("preview did not return a projection".into());
    };
    let preview_result = preview.model_data();
    assert!(
        preview_result["results"][0]["answer"]["projection"]["outcome"]["pose"]["position_mm"]
            .is_array()
    );
    assert!(
        preview_result["results"]
            .as_array()
            .ok_or("missing results")?
            .iter()
            .all(|candidate| candidate.get("id").is_none() && candidate.get("label").is_none())
    );
    assert!(
        preview_result["results"][0]["answer"]["projection"]["outcome"]["pose"]
            .get("position")
            .is_none()
    );
    assert_eq!(
        projection["results"][1]["answer"]["projection"]["outcome"]["kind"],
        "projected"
    );
    assert_eq!(
        projection["results"][1]["answer"]["projection"]["outcome"]["within_tolerance"],
        false
    );
    let absent_arm = RobotTools::new(lease, "not-an-arm").with_operations(
        &hebbian_rua::contracts::robot_tool_catalog()
            .into_iter()
            .map(|tool| tool.operation)
            .collect(),
    );
    let refused = absent_arm
        .execute(
            call("preview_pose", json!({"poses": [{"pose": {"position_mm": preview_position.map(|coordinate| coordinate * 1000.0)}}]})),
            CommandOptions::default(),
        )
        .await?;
    let RobotToolOutcome::Returned(refused) = refused.outcome else {
        return Err("expected per-candidate refusal".into());
    };
    assert_eq!(refused["results"][0]["answer"]["status"], "refused");
    assert!(
        absent_arm
            .definitions()
            .iter()
            .any(|definition| definition.name == "set_arm_gripper"
                && definition.description != "Custom gripper description")
    );
    Ok(())
}

async fn assert_specialized_model_tools(
    tools: &RobotTools<&hebbian_rua::LeaseGuard>,
) -> TestResult {
    let specialized = tools
        .clone()
        .map_tools(hebbian_rua::contracts::default_robot_tool_mapping)?
        .map_tools(|capabilities| capabilities.into_iter().rev().collect())?
        .map_tools(hebbian_rua::contracts::filter_job_actions(|action| {
            action != hebbian_rua::contracts::JobAction::Joints
        }))?;
    assert_eq!(
        specialized
            .definitions()
            .iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>(),
        ["observe_robot", "stop", "preview_pose", "run_job"],
    );
    assert!(
        tools
            .definitions()
            .iter()
            .any(|tool| tool.name == "set_arm_gripper")
    );
    assert!(
        !specialized
            .definitions()
            .iter()
            .any(|tool| tool.name == "set_arm_gripper")
    );
    let sequence_schema = specialized
        .definitions()
        .into_iter()
        .find(|tool| tool.name == "run_job")
        .ok_or("missing sequence tool")?
        .parameters
        .to_string();
    assert!(!sequence_schema.contains("joints_degrees"));
    let rejected = specialized.execute(RobotToolCall {
        id: "hidden-joints".into(), name: "run_job".into(),
        arguments: serde_json::json!({"purpose": "Check robot motion", "steps": [{"goal": {"joints_degrees": [0, 0, 0, 0, 0]}}]}),
    }, CommandOptions::default()).await?;
    assert!(matches!(
        rejected.outcome,
        RobotToolOutcome::InvalidInput(_)
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn model_tools_execute_against_the_simulated_server() -> TestResult {
    let server = TestServer::start_with_jaw_blocked_at(Some(0.2)).await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("model tools"))).await??;
    within(client.enable(ARM)).await??;
    let saved_opening = within(client.state())
        .await??
        .arms
        .remove(0)
        .gripper_opening
        .ok_or("missing saved gripper opening")?;
    let tools = RobotTools::new(&lease, ARM)
        .with_operations(
            &hebbian_rua::contracts::robot_tool_catalog()
                .into_iter()
                .map(|tool| tool.operation)
                .collect(),
        )
        .with_descriptions(BTreeMap::from([(
            "set_arm_gripper".into(),
            "Custom gripper description".into(),
        )]));
    assert_specialized_model_tools(&tools).await?;
    let context = tools.context().await?;
    assert!(context.conventions["orientation"].is_string());
    assert!(tools.definitions().iter().any(|definition| {
        definition.name == "set_arm_gripper"
            && definition.description == "Custom gripper description"
    }));
    let call = |name: &str, arguments| RobotToolCall {
        id: "call-1".into(),
        name: name.into(),
        arguments,
    };
    assert_model_tool_batches(&tools).await?;
    assert_model_pose_previews(&client, &lease, &tools).await?;
    let invalid_gripper = tools
        .execute(
            call("set_arm_gripper", json!({"arm": ARM, "opening": "half"})),
            CommandOptions::default(),
        )
        .await?;
    assert!(matches!(
        invalid_gripper.outcome,
        RobotToolOutcome::InvalidInput(_)
    ));
    assert_constrained_tool_move(&tools, &client).await?;
    let before_rehome = within(client.state()).await??.arms.remove(0);
    let opening_before_rehome = before_rehome
        .gripper_opening
        .ok_or("missing gripper opening")?;
    assert!((opening_before_rehome - saved_opening).abs() > 0.02);
    assert!(
        before_rehome
            .measured_joints
            .iter()
            .zip(REST)
            .any(|(actual, expected)| (actual - expected).abs() >= 0.02)
    );
    let rehomed =
        within(tools.execute(call("rehome", json!({})), CommandOptions::default())).await??;
    let RobotToolOutcome::Returned(home_record) = rehomed.outcome else {
        return Err("expected completed rehome".into());
    };
    assert_eq!(home_record["label"], "rehome");
    let joints = home_record["phase"]["achieved"]["joints"]
        .as_array()
        .ok_or("missing achieved joints")?;
    assert!(joints.iter().zip(REST).all(|(actual, expected)| {
        actual
            .as_f64()
            .is_some_and(|actual| (actual - expected).abs() < 0.02)
    }));
    let arm = within(client.state()).await??.arms.remove(0);
    assert!(
        arm.gripper_opening
            .is_some_and(|opening| (opening - saved_opening).abs() < 0.02)
    );
    assert!(
        arm.measured_joints
            .iter()
            .zip(REST)
            .all(|(actual, expected)| (actual - expected).abs() < 0.02)
    );
    let goal = within(tools.execute(
        call(
            "run_job",
            json!({"purpose": "Check robot motion", "steps": [{"goal": {"joints_degrees": REST.map(f64::to_degrees)}}]}),
        ),
        CommandOptions::default(),
    ))
    .await??;
    let RobotToolOutcome::Returned(sequence) = goal.outcome else {
        return Err("sequence did not return".into());
    };
    assert_eq!(sequence["phase"]["state"], "completed");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn continuous_move_reports_all_stops_and_revalidates_split_steps() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("waypoint stops"))).await??;
    within(client.enable(ARM)).await??;
    let tools = RobotTools::new(&lease, ARM);
    let joints_at = |base_offset_degrees: f64| {
        let mut joints = REST.map(f64::to_degrees);
        joints[0] += base_offset_degrees;
        joints
    };
    let move_through = |waypoints: &[f64], goal| {
        let waypoints: Vec<_> = waypoints
            .iter()
            .map(|&offset| json!({"at": {"joints_degrees": joints_at(offset)}}))
            .collect();
        json!({"waypoints": waypoints, "goal": {"joints_degrees": joints_at(goal)}})
    };
    let run = |steps: Vec<serde_json::Value>| {
        within(tools.execute(
            RobotToolCall {
                id: "waypoint-stops".into(),
                name: "run_job".into(),
                arguments: json!({"purpose": "Check robot motion", "steps": steps}),
            },
            CommandOptions::default(),
        ))
    };

    let original = run(vec![move_through(&[5.0, 15.0, 5.0, -15.0, -5.0], 0.0)]).await??;
    let raw = original.data();
    assert_eq!(raw["phase"]["state"], "stopped");
    assert_eq!(raw["phase"]["failure"]["stage"], "preparation");
    assert_eq!(raw["phase"]["failure"]["step"], 0);
    assert_eq!(raw["phase"]["failure"]["arm"], ARM);
    assert_eq!(
        raw["phase"]["failure"]["stop_required_waypoint_indices"],
        json!([1, 3]),
        "{raw}"
    );
    assert_eq!(raw["steps"], json!([]));
    assert_eq!(
        original.model_data()["phase"]["failure"],
        raw["phase"]["failure"]
    );

    let partial = run(vec![
        move_through(&[5.0], 15.0),
        move_through(&[5.0, -15.0, -5.0], 0.0),
    ])
    .await??
    .data();
    assert_eq!(partial["phase"]["state"], "stopped");
    assert_eq!(partial["phase"]["failure"]["stage"], "preparation");
    assert_eq!(partial["phase"]["failure"]["step"], 1);
    assert_eq!(
        partial["phase"]["failure"]["stop_required_waypoint_indices"],
        json!([1]),
        "{partial}"
    );
    assert_eq!(partial["steps"].as_array().unwrap().len(), 1);

    // WHY: Only the first split step ran, so retry from its goal without replaying it.
    let revised = run(vec![
        move_through(&[5.0], -15.0),
        move_through(&[-5.0], 0.0),
    ])
    .await??
    .data();
    assert_eq!(revised["phase"]["state"], "completed", "{revised}");
    assert_eq!(revised["steps"].as_array().unwrap().len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn rehome_reports_failure_when_the_saved_gripper_opening_is_blocked() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("rehome"))).await??;
    within(client.enable(ARM)).await??;
    within(lease.set_gripper(ARM, 0.5.try_into()?, None)).await??;
    *server.jaw_obstruction.lock().unwrap() = Some(0.3);

    let error = within(lease.rehome(ARM))
        .await?
        .expect_err("the saved jaw opening is blocked");
    assert!(matches!(
        error,
        Error::Incomplete { outcome: CommandOutcome::Failed, detail: Some(detail), record }
            if detail.contains("Saved gripper opening was not reached")
                && matches!(record.phase, hebbian_contracts::CommandPhase::Finished { .. })
    ));

    let arm = within(client.state()).await??.arms.remove(0);
    assert_eq!(arm.mode, hebbian_contracts::ArmMode::Holding);
    assert!(arm.gripper_opening.is_some_and(|opening| opening > 0.02));
    lease.return_lease().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn rehome_reports_failure_when_the_saved_gripper_opening_is_clamped() -> TestResult {
    let server = TestServer::start_with_media(&[ARM], -0.1, None, None).await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("rehome clamped jaw"))).await??;
    within(client.enable(ARM)).await??;
    within(lease.set_gripper(ARM, 0.5.try_into()?, None)).await??;

    let error = within(lease.rehome(ARM))
        .await?
        .expect_err("the saved opening is outside the calibrated range");
    assert!(matches!(
        error,
        Error::Incomplete { outcome: CommandOutcome::Failed, detail: Some(detail), .. }
            if detail.contains("Saved gripper opening was not reached")
    ));
    let arm = within(client.state()).await??.arms.remove(0);
    assert_eq!(arm.mode, hebbian_contracts::ArmMode::Holding);
    assert!(
        arm.gripper_opening
            .is_some_and(|opening| opening.abs() < 0.02)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gripper_command_reports_whether_the_jaw_arrived_or_stopped_short() -> TestResult {
    const BLOCKED_AT_RADIANS: f64 = 0.3;
    let server = TestServer::start_with_jaw_blocked_at(Some(BLOCKED_AT_RADIANS)).await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("jaw"))).await??;
    within(client.enable(ARM)).await??;

    let opened = within(lease.set_gripper(ARM, 0.5.try_into()?, None)).await??;
    if !matches!(
        opened.phase,
        hebbian_contracts::CommandPhase::Finished {
            completion: hebbian_contracts::CommandCompletion {
                gripper: Some(GripperResult::Reached { .. }),
                ..
            },
            ..
        }
    ) {
        return Err(format!("opening should arrive: {:?}", opened.phase).into());
    }
    let closed = within(lease.set_gripper(ARM, 0.0.try_into()?, None)).await??;
    let hebbian_contracts::CommandPhase::Finished { completion, .. } = closed.phase else {
        return Err("the close did not finish".into());
    };
    assert_eq!(
        completion.outcome,
        hebbian_contracts::KnownCommandOutcome::Completed
    );
    let Some(GripperResult::StoppedShort {
        measured_angle_radians,
        target_angle_radians,
    }) = completion.gripper
    else {
        return Err(format!("closing on an obstruction should stop short: {completion:?}").into());
    };
    assert!((measured_angle_radians - BLOCKED_AT_RADIANS).abs() < 0.05);
    assert!(target_angle_radians < measured_angle_radians);
    assert!(
        completion
            .detail
            .is_some_and(|detail| detail.contains("short of"))
    );
    lease.return_lease().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_camera_without_a_frame_reports_the_cameras_listed_and_the_latest_failure() -> TestResult
{
    let media = axum::Router::new()
        .route(
            "/cameras",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!([{"name": "wrist", "available": false}]))
            }),
        )
        .route(
            "/cameras/{name}",
            axum::routing::get(|| async { axum::http::StatusCode::NOT_FOUND }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let server =
        TestServer::start_with_media(&[ARM], 0.0, None, Some(listener.local_addr()?)).await?;
    let media_task = tokio::spawn(async move { axum::serve(listener, media).await });
    let (client, _) = RuaClient::connect_with(hebbian_rua::ConnectOptions {
        server: server.url.clone(),
        run_after: None,
    })
    .await?;
    let Err(Error::CameraUnavailable {
        name,
        listed,
        last_error,
    }) = within(client.camera_jpeg("wrist")).await?
    else {
        return Err("expected CameraUnavailable".into());
    };
    assert_eq!(name, "wrist");
    assert_eq!(listed.len(), 1);
    assert_eq!(
        last_error.as_deref(),
        Some("USB camera disconnected (no matching device)")
    );
    media_task.abort();
    Ok(())
}

#[tokio::test]
async fn both_arm_traces_are_listed_and_downloadable() -> TestResult {
    let server = TestServer::start_with_arms(&["left", "right"], None).await?;
    let client = server.connect().await?;
    let traces = within(client.list_traces()).await??;
    assert_eq!(traces.len(), 2);
    assert_ne!(traces[0].name, traces[1].name);
    for trace in traces {
        let compressed = within(client.download_trace(&trace.id)).await??;
        assert!(compressed.starts_with(&[0x1f, 0x8b]));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn multi_arm_jobs_admit_whole_steps_and_report_each_arms_motion_and_gripper() -> TestResult {
    use hebbian_rua::contracts::ArmCommand;
    let server = TestServer::start_with_arms(&["left", "right"], None).await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("multi-arm sequence"))).await??;
    within(client.enable("left")).await??;
    let action = |pan, gripper_opening| ArmCommand::Move {
        at_seconds: None,
        max_joint_acceleration: None,
        max_joint_jerk: None,
        waypoints: vec![],
        goal: JobMoveGoal::Joints {
            joints: vec![pan, -0.5, 0.5, 0.0, 0.0],
            max_joint_speed: None,
        },
        gripper_opening,
        max_joint_speed: None,
    };
    let first = within(lease.run_job(
        Job {
            steps: vec![JobStep {
                arms: BTreeMap::from([
                    ("left".into(), action(0.1, None)),
                    ("right".into(), action(-0.1, None)),
                ]),
            }],
            expected_revisions: BTreeMap::new(),
        },
        "Verify robot execution".into(),
    ))
    .await??;
    assert!(matches!(first.phase, JobRunPhase::Stopped { .. }));
    let state = client.state().await?;
    let left = state
        .arms
        .iter()
        .find(|arm| arm.arm == "left")
        .ok_or("missing left arm")?;
    assert!((left.measured_joints[0] - REST[0]).abs() < 1e-6);
    assert_eq!(left.gripper_opening, Some(0.0));
    within(client.enable("right")).await??;
    let result = within(lease.run_job(
        Job {
            steps: vec![
                JobStep {
                    arms: BTreeMap::from([
                        ("left".into(), action(0.1, None)),
                        ("right".into(), action(-0.1, None)),
                    ]),
                },
                JobStep::single("left", action(0.0, Some(0.2))),
            ],
            expected_revisions: BTreeMap::new(),
        },
        "Verify robot execution".into(),
    ))
    .await??;
    assert_eq!(result.phase, JobRunPhase::Completed);
    assert_eq!(result.arms, ["left", "right"]);
    assert_eq!(
        result.steps.iter().map(Vec::len).collect::<Vec<_>>(),
        [2, 2]
    );
    assert!(
        result.steps[0]
            .iter()
            .all(|record| record.record.outcome() == Some(CommandOutcome::Completed))
    );
    let state = within(client.wait_for_state(|state| {
        state.arms.iter().all(|arm| {
            let target = if arm.arm == "left" { 0.0 } else { -0.1 };
            (arm.measured_joints[0] - target).abs() < 0.02
        })
    }))
    .await??;
    assert_eq!(state.arms.len(), 2);
    Ok(())
}

fn job_camera_routes() -> axum::Router {
    axum::Router::new().route(
        "/cameras/{name}",
        axum::routing::get(
            |axum::extract::Path(name): axum::extract::Path<String>| async move {
                if name == "front" {
                    (
                        axum::http::StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "image/jpeg")],
                        "jpeg",
                    )
                } else {
                    (
                        axum::http::StatusCode::NOT_FOUND,
                        [(axum::http::header::CONTENT_TYPE, "image/jpeg")],
                        "",
                    )
                }
            },
        ),
    )
}

async fn verify_server_retained_job_images(
    url: &str,
    lease: &hebbian_rua::LeaseGuard,
    job_run_id: &str,
    history: &hebbian_rua::JobImageHistory,
) -> TestResult {
    let reconnected = RuaClient::connect(url).await?;
    let retained = reconnected
        .get_job_camera_history(job_run_id)
        .await?
        .ok_or("server did not retain images by execution ID")?;
    assert_eq!(retained.images.len(), history.images.len());
    assert_eq!(retained.missed_samples, history.missed_samples);

    let no_capture = lease
        .start_job(
            serde_json::from_value(json!({
                "steps": [{"arms": {(ARM): {"gripper_opening": 0.0}}}]
            }))?,
            "Verify robot execution".into(),
        )
        .await?;
    assert!(
        reconnected
            .get_job_camera_history(&no_capture)
            .await?
            .is_none()
    );
    assert!(
        reconnected
            .get_job_camera_history(job_run_id)
            .await?
            .is_some()
    );
    reconnected.wait_for_job_run(&no_capture).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn model_jobs_retain_camera_evidence_without_recording() -> TestResult {
    let media = job_camera_routes();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let media_address = listener.local_addr()?;
    let server = TestServer::start_with_media(&[ARM], 0.0, None, Some(media_address)).await?;
    let media_task = tokio::spawn(async move { axum::serve(listener, media).await });
    let (client, _) = RuaClient::connect_with(ConnectOptions {
        server: server.url.clone(),
        run_after: None,
    })
    .await?;
    let lease = client.acquire_lease(agent("job images")).await?;
    client.enable(ARM).await?;
    let tools = RobotTools::new(&lease, ARM).with_cameras(vec!["front".into(), "missing".into()]);
    let observe_call = |identifier: &str, arguments| RobotToolCall {
        id: identifier.into(),
        name: "observe_robot".into(),
        arguments,
    };
    let missing = tools
        .execute(
            observe_call("missing-history", json!({"source": "last_job_run"})),
            CommandOptions::default(),
        )
        .await?;
    assert!(matches!(missing.outcome, RobotToolOutcome::InvalidInput(_)));
    assert!(missing.cameras.is_empty());
    let result = within(tools.execute(
        RobotToolCall {
            id: "grip".into(),
            name: "run_job".into(),
            arguments: json!({"purpose": "Check robot motion", "steps": [{"gripper_opening": 1.0}, {"gripper_opening": 0.0}]}),
        },
        CommandOptions::default(),
    ))
    .await??;
    assert!(matches!(result.outcome, RobotToolOutcome::Returned(_)));
    let history = tools.job_images().ok_or("missing visual history")?;
    assert_eq!(history.call_id, "grip");
    let sequence = result.data();
    let job_run_id = sequence["id"].as_str().ok_or("missing execution ID")?;
    verify_server_retained_job_images(&server.url, &lease, job_run_id, &history).await?;
    assert!(history.missed_samples > 0);
    assert!(
        history
            .images
            .iter()
            .all(|image| image.camera == "front" && image.jpeg.as_ref() == b"jpeg")
    );
    assert!(
        history
            .images
            .iter()
            .any(|image| image.boundary == hebbian_rua::JobImageBoundary::End)
    );
    assert!(result.cameras.is_empty());
    let current = tools
        .clone()
        .with_cameras(vec!["front".into()])
        .execute(
            observe_call("current", json!({})),
            CommandOptions::default(),
        )
        .await?;
    assert!(current.cameras.contains_key("front"));
    assert!(
        current
            .cameras
            .keys()
            .all(|name| !name.starts_with("Sequence "))
    );
    let review = tools
        .execute(
            observe_call("review", json!({"source": "last_job_run"})),
            CommandOptions::default(),
        )
        .await?;
    assert_eq!(review.data()["source"], "last_job_run");
    assert_eq!(review.data()["job_call_id"], "grip");
    assert!(!review.cameras.is_empty());
    assert!(
        review
            .cameras
            .keys()
            .all(|name| name.starts_with("Job run grip"))
    );
    lease.return_lease().await?;
    media_task.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn timed_waypoint_opens_the_jaw_and_each_move_uses_its_own_clock() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("waypoints"))).await??;
    within(client.enable(ARM)).await??;
    let mut waypoint = REST.to_vec();
    waypoint[0] += 0.1;
    let mut goal = REST.to_vec();
    goal[0] += 0.23;
    let execution = within(lease.start_job(
        Job {
            steps: vec![
                JobStep::single(
                    ARM,
                    ArmCommand::Move {
                        at_seconds: Some(3.0),
                        max_joint_acceleration: None,
                        max_joint_jerk: None,
                        goal: JobMoveGoal::Joints {
                            joints: goal.clone(),
                            max_joint_speed: None,
                        },
                        waypoints: vec![hebbian_contracts::JobWaypoint {
                            at_seconds: Some(1.5),
                            at: hebbian_contracts::CompiledGoal::Joints { joints: waypoint },
                            gripper_opening: Some(0.35.try_into()?),
                        }],
                        gripper_opening: None,
                        max_joint_speed: None,
                    },
                ),
                joint_sequence_step(REST.to_vec(), Some(2.0)),
            ],
            expected_revisions: BTreeMap::new(),
        },
        "Verify robot execution".into(),
    ))
    .await??;
    let before_waypoint = within(
        client.wait_for_state(|state| (0.02..0.08).contains(&state.arms[0].measured_joints[0])),
    )
    .await??;
    assert!(
        before_waypoint.arms[0]
            .gripper_opening
            .is_some_and(|opening| opening < 0.01)
    );
    let after_waypoint = within(client.wait_for_state(|state| {
        let arm = &state.arms[0];
        (0.1..0.22).contains(&arm.measured_joints[0])
            && arm.gripper_opening.is_some_and(|opening| opening > 0.01)
    }))
    .await??;
    let result = within(client.wait_for_job_run(&execution)).await??;
    assert_eq!(result.phase, JobRunPhase::Completed);
    assert_eq!(
        result.steps[0][0].record.destination_joints(),
        Some(goal.as_slice())
    );
    let first_move = &result.steps[0][0].record;
    let return_move = &result.steps[1][0].record;
    let waypoint_observed = after_waypoint.arms[0].sampled_unix_nano.unwrap();
    // CONSTRAINT: Allow 100 ms around the clock boundary for the controller and server samples.
    assert!(waypoint_observed.0 - first_move.accepted_unix_nano.0 >= 1_400_000_000);
    for (movement, minimum_nanos) in [(first_move, 2_900_000_000), (return_move, 1_900_000_000)] {
        let hebbian_contracts::CommandPhase::Finished { completion, .. } = &movement.phase else {
            panic!("Expected a finished move, got {:?}", movement.phase);
        };
        assert!(completion.finished_unix_nano.0 - movement.accepted_unix_nano.0 >= minimum_nanos);
    }
    let state = within(client.get_state()).await??;
    assert!(
        state.arms[0]
            .gripper_opening
            .is_some_and(|opening| (opening - 0.35).abs() < 0.05)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_before_a_waypoint_leaves_the_gripper_closed() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("cancel before release"))).await??;
    within(client.enable(ARM)).await??;
    let source: Job = serde_json::from_value(json!({"steps":[{"arms":{(ARM):{
        "goal":{"kind":"joints","joints":[0.4,-0.5,0.5,0.0,0.0]},
        "waypoints":[{"at":{"kind":"joints","joints":[0.22,-0.5,0.5,0.0,0.0]},"gripper_opening":1.0}]
    }}}]}))?;
    let execution = within(lease.start_job(source, "Verify robot execution".into())).await??;
    within(client.wait_for_state(|state| (0.01..0.08).contains(&state.arms[0].measured_joints[0])))
        .await??;
    within(client.cancel_job_run(&execution)).await??;
    let result = within(client.wait_for_job_run(&execution)).await??;
    assert!(matches!(result.phase, JobRunPhase::Stopped { .. }));
    let state = within(client.get_state()).await??;
    assert!(state.arms[0].measured_joints[0] < 0.22);
    assert!(
        state.arms[0]
            .gripper_opening
            .is_some_and(|opening| opening < 0.01)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waypoint_can_reverse_an_unfinished_step_gripper_move() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let lease = within(client.acquire_lease(agent("reverse jaw during move"))).await??;
    within(client.enable(ARM)).await??;
    let source = serde_json::from_value(json!({"steps":[{"arms":{(ARM):{
        "goal":{"kind":"joints","joints":[0.02,-0.5,0.5,0.0,0.0]},
        "gripper_opening":1.0,
        "max_joint_speed":0.15,
        "waypoints":[{"at":{"kind":"joints","joints":[0.01,-0.5,0.5,0.0,0.0]},"gripper_opening":0.0}]
    }}}]}))?;
    let execution = within(lease.start_job(source, "Verify robot execution".into())).await??;
    let result = within(client.wait_for_job_run(&execution)).await??;
    assert_eq!(result.phase, JobRunPhase::Completed);
    assert_eq!(result.steps[0].len(), 2);
    assert!(
        result.steps[0]
            .iter()
            .all(|entry| entry.record.outcome()
                == Some(hebbian_contracts::CommandOutcome::Completed))
    );
    let state = within(client.get_state()).await??;
    assert!(
        state.arms[0]
            .gripper_opening
            .is_some_and(|opening| opening < 0.02)
    );
    Ok(())
}
