use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hebbian_rua::contracts::{
    CommandOutcome, CommandRecord, CompilationOutcome, ControlGroupCommand, ControlGroupMode,
    ExecutionFailure, GripperResult, Job, JobRun, JobRunPhase, JobStep, MoveGoal, PoseOrientation,
    PosePreviewBatchRequest, PosePreviewCandidate, PreviewAnswer, PreviewPose, ProjectionOutcome,
    RejectionReason, RunEvent, TraceContext,
};
use hebbian_rua::{
    CommandOptions, ConnectOptions, Error, HistoryTool, RobotToolCall, RobotToolOutcome,
    RobotTools, RuaClient, RunUpdate,
};
use hebbian_rua_controller::plant::{Feedback, NoPhysicsStandIn, Pacing, Plant, PlantWritePermit};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

use super::simulated_server::{CONTROL_GROUP, REST, SimulatedServer};

async fn run_motion_step(client: &RuaClient, step: JobStep) -> hebbian_rua::Result<JobRun> {
    client
        .run_job(Job { steps: vec![step] }, "Verify a motion step".into())
        .await
}

fn completed_step_record(mut run: JobRun) -> Result<CommandRecord, Box<dyn std::error::Error>> {
    if run.phase != JobRunPhase::Completed {
        return Err(format!("expected a completed step, got {:?}", run.phase).into());
    }
    Ok(run.steps.remove(0).remove(0).record)
}

fn gripper_step(control_group: &str, opening: f64) -> JobStep {
    JobStep::single(
        control_group,
        ControlGroupCommand::Gripper {
            gripper_opening: opening,
            max_joint_speed: None,
        },
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn history_tool_searches_and_inspects_saved_jobs() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let execution = within(client.start_job_execution(
        Job {
            steps: vec![JobStep::single(
                CONTROL_GROUP,
                ControlGroupCommand::Move {
                    at_seconds: None,
                    max_joint_speed: None,
                    max_joint_acceleration: None,
                    max_joint_jerk: None,
                    goal: MoveGoal::Joints {
                        joints: REST.to_vec(),
                    },
                    waypoints: Vec::new(),
                    gripper_opening: None,
                },
            )],
        },
        Vec::new(),
        "Inspect quartzneedle".into(),
    ))
    .await??;
    let run = within(execution.wait()).await??;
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

enum JawObstruction {
    ClosingAt(f64),
    OpeningAt(f64),
}

struct ObstructedJawPlant {
    inner: NoPhysicsStandIn,
    obstruction: Arc<Mutex<Option<JawObstruction>>>,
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
            match *self.obstruction.lock().unwrap() {
                Some(JawObstruction::ClosingAt(limit)) => angle.max(limit),
                Some(JawObstruction::OpeningAt(limit)) => angle.min(limit),
                None => angle,
            },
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
    jaw_obstruction: Arc<Mutex<Option<JawObstruction>>>,
}

impl TestServer {
    async fn start() -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_with_jaw_blocked_at(None).await
    }

    async fn start_with_jaw_blocked_at(
        blocked_at: Option<f64>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_with_control_groups(&[CONTROL_GROUP], blocked_at).await
    }

    async fn start_with_control_groups(
        control_group_names: &[&str],
        blocked_at: Option<f64>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let initial_jaw_angle = if blocked_at.is_some() { 1.0 } else { 0.0 };
        Self::start_with_media(control_group_names, initial_jaw_angle, blocked_at, None).await
    }

    async fn start_with_media(
        control_group_names: &[&str],
        initial_jaw_angle: f64,
        blocked_at: Option<f64>,
        media_address: Option<std::net::SocketAddr>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let jaw_obstruction = Arc::new(Mutex::new(blocked_at.map(JawObstruction::ClosingAt)));
        let plant_obstruction = Arc::clone(&jaw_obstruction);
        let runtime = SimulatedServer::start(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots"),
            control_group_names,
            move || ObstructedJawPlant {
                inner: NoPhysicsStandIn::at(REST.to_vec(), 0.02).with_gripper(initial_jaw_angle),
                obstruction: Arc::clone(&plant_obstruction),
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

async fn within<T>(future: impl Future<Output = T>) -> Result<T, tokio::time::error::Elapsed> {
    tokio::time::timeout(Duration::from_secs(20), future).await
}

#[tokio::test(flavor = "multi_thread")]
async fn state_lists_the_control_group_and_no_holder() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let state = within(client.state()).await??;
    assert_eq!(state.control_groups[0].joint_names.len(), 5);
    assert_eq!(
        state
            .control_groups
            .iter()
            .map(|sample| sample.control_group.as_str())
            .collect::<Vec<_>>(),
        [CONTROL_GROUP]
    );
    let description = within(client.describe_robot()).await??;
    let configured_control_group = &description.control_groups[CONTROL_GROUP];
    assert_eq!(configured_control_group.joint_count, 5);
    assert!(configured_control_group.supports_joint_moves);
    assert!(configured_control_group.supports_pose_moves);
    assert_eq!(
        configured_control_group.gripper_access,
        Some(hebbian_contracts::PlantAccess::Commandable)
    );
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
async fn a_joint_move_completes_and_the_arm_rests_at_the_target() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;

    within(client.enable(CONTROL_GROUP)).await??;
    let record = completed_step_record(
        within(run_motion_step(
            &client,
            joint_sequence_step(vec![0.3, -0.4, 0.6, 0.1, 0.0], None),
        ))
        .await??,
    )?;
    assert_eq!(record.outcome(), Some(CommandOutcome::Completed));

    let state = within(client.state()).await??;
    let control_group = &state.control_groups[0];
    assert!((control_group.measured_joints[0] - 0.3).abs() < 0.05);
    assert!((control_group.measured_joints[1] + 0.4).abs() < 0.05);
    drop(client);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_commands_surface_their_reason() -> TestResult {
    let server = TestServer::start().await?;
    let holder = server.connect().await?;

    let unenabled = within(run_motion_step(
        &holder,
        joint_sequence_step(vec![0.1, -0.5, 0.5, 0.0, 0.0], None),
    ))
    .await??;
    assert!(matches!(unenabled.phase, JobRunPhase::Stopped {
        failure: ExecutionFailure::Preparation { reason: RejectionReason::NotEnabled, detail, .. }
            | ExecutionFailure::Admission { reason: RejectionReason::NotEnabled, detail, .. }
    } if detail.contains("enable")));

    within(holder.enable(CONTROL_GROUP)).await??;
    let invalid_target = within(run_motion_step(
        &holder,
        joint_sequence_step(vec![0.1], None),
    ))
    .await?;
    assert!(matches!(
        invalid_target,
        Err(Error::Http { status: 422, .. })
    ));
    drop(holder);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_move_is_recorded_in_the_job() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;

    let stopper = server.connect().await?;
    let mut step = joint_sequence_step(vec![1.0, -0.5, 0.5, 0.0, 0.0], None);
    if let Some(ControlGroupCommand::Move {
        max_joint_speed, ..
    }) = step.control_groups.get_mut(CONTROL_GROUP)
    {
        *max_joint_speed = Some(0.05);
    }
    let moving = run_motion_step(&client, step);
    let stopping = async {
        loop {
            let state = stopper.state().await?;
            if state.control_groups[0].active_command.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        stopper.stop(CONTROL_GROUP).await
    };
    let (moved, stop_sent) = Box::pin(within(async { tokio::join!(moving, stopping) })).await?;
    stop_sent?;
    let moved = moved?;
    assert!(matches!(moved.phase, JobRunPhase::Stopped { .. }));
    assert_eq!(
        moved.steps[0][0].record.outcome(),
        Some(CommandOutcome::Stopped)
    );
    drop((client, stopper));
    Ok(())
}

fn joint_sequence_step(joints: Vec<f64>, at_seconds: Option<f64>) -> JobStep {
    JobStep::single(
        CONTROL_GROUP,
        ControlGroupCommand::Move {
            at_seconds,
            max_joint_acceleration: None,
            max_joint_jerk: None,
            waypoints: vec![],
            goal: MoveGoal::Joints { joints },
            gripper_opening: None,
            max_joint_speed: None,
        },
    )
}

fn assert_required_camera_blocked(run: hebbian_rua::contracts::JobRun) {
    assert_eq!(run.steps.len(), 0);
    assert!(matches!(
        run.phase,
        JobRunPhase::Stopped {
            failure: ExecutionFailure::Authority { detail, .. },
        } if detail.contains("Required camera missing is unavailable")
    ));
}

async fn verify_compiled_camera_requirement(
    client: &RuaClient,
    compilation_id: &str,
) -> TestResult {
    let camera_blocked = within(client.run_compiled_job(
        compilation_id,
        BTreeMap::new(),
        vec!["missing".to_owned().try_into()?],
        "Verify a required camera gates compiled motion".into(),
    ))
    .await??;
    assert_required_camera_blocked(camera_blocked);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn compiled_job_can_run_and_continue_without_a_client_claim() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let source = Job {
        steps: vec![
            joint_sequence_step(vec![0.2, -0.5, 0.5, 0.0, 0.0], None),
            joint_sequence_step(vec![-0.2, -0.5, 0.5, 0.0, 0.0], None),
        ],
    };
    let CompilationOutcome::Compiled { artifact } = within(client.compile_job(&source)).await??
    else {
        return Err("valid source failed compilation".into());
    };
    let state = client.get_state().await?;
    assert!(
        state
            .control_groups
            .iter()
            .all(|control_group| control_group.active_command.is_none())
    );
    let inspection = client
        .inspect_compiled_job(&artifact.compilation_id)
        .await?;
    assert_eq!(inspection.source, source);

    let disabled = within(client.run_compiled_job(
        &artifact.compilation_id,
        BTreeMap::new(),
        Vec::new(),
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
    within(client.enable(CONTROL_GROUP)).await??;
    verify_compiled_camera_requirement(&client, &artifact.compilation_id).await?;
    let explicit = within(client.run_compiled_job(
        &artifact.compilation_id,
        BTreeMap::new(),
        Vec::new(),
        "Verify robot execution".into(),
    ))
    .await??;
    assert_eq!(explicit.phase, JobRunPhase::Completed);
    assert_eq!(explicit.steps.len(), 2);
    assert_eq!(
        explicit.steps[1][0].record.destination_joints(),
        Some([-0.2, -0.5, 0.5, 0.0, 0.0].as_slice())
    );
    let new_step = joint_sequence_step(vec![0.1, -0.5, 0.5, 0.0, 0.0], None);
    let CompilationOutcome::Compiled { artifact: revised } = client
        .compile_job(&Job {
            steps: vec![new_step.clone()],
        })
        .await?
    else {
        return Err("new program failed compilation".into());
    };
    let continuation_id = client
        .continue_compiled_job(
            &revised.compilation_id,
            BTreeMap::new(),
            explicit.id.clone(),
            Vec::new(),
            "Verify robot execution".into(),
        )
        .await?;
    let continued = within(client.wait_for_job_run(&continuation_id)).await??;
    assert_eq!(continued.phase, JobRunPhase::Completed);
    assert_eq!(
        continued.continuation,
        Some(hebbian_contracts::JobContinuation {
            prior_job_run_id: explicit.id.clone(),
            parent_attempted_steps: 2,
        })
    );
    assert_eq!(continued.requested_steps, vec![new_step]);
    assert_eq!(continued.steps.len(), 1);
    assert_eq!(
        continued.steps[0][0].record.destination_joints(),
        Some([0.1, -0.5, 0.5, 0.0, 0.0].as_slice())
    );
    assert_ne!(disabled.id, explicit.id);
    drop(client);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn rehome_job_uses_the_pose_saved_when_the_arm_was_enabled() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let saved_home = client
        .state()
        .await?
        .control_groups
        .remove(0)
        .measured_joints;
    completed_step_record(
        within(run_motion_step(
            &client,
            joint_sequence_step(vec![0.2, -0.5, 0.5, 0.0, 0.0], None),
        ))
        .await??,
    )?;
    let rehomed = within(client.run_job(
        Job {
            steps: vec![JobStep::single(CONTROL_GROUP, ControlGroupCommand::Rehome)],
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
async fn disable_returns_home_unless_someone_stops_the_control_group() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let saved_home = client
        .state()
        .await?
        .control_groups
        .remove(0)
        .measured_joints;
    completed_step_record(
        within(run_motion_step(
            &client,
            joint_sequence_step(vec![0.8, -0.5, 0.5, 0.0, 0.0], None),
        ))
        .await??,
    )?;

    let disabling = tokio::spawn({
        let client = client.clone();
        async move { client.disable(CONTROL_GROUP).await }
    });
    within(async {
        while client.state().await?.control_groups[0].mode != ControlGroupMode::Moving {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok::<_, hebbian_rua::Error>(())
    })
    .await??;
    within(client.stop(CONTROL_GROUP)).await??;
    let refused = within(disabling).await??;
    assert!(
        matches!(&refused, Err(error) if error.to_string().contains("still powered")),
        "{refused:?}"
    );
    assert_eq!(
        client.state().await?.control_groups[0].mode,
        ControlGroupMode::Holding
    );

    within(client.disable(CONTROL_GROUP)).await??;
    let control_group = client.state().await?.control_groups.remove(0);
    assert_eq!(control_group.mode, ControlGroupMode::Disabled);
    for (measured, home) in control_group.measured_joints.iter().zip(&saved_home) {
        assert!((measured - home).abs() < 0.02, "{measured} is not {home}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn source_job_acknowledgment_is_independent_of_controller_admission() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let job = Job {
        steps: vec![joint_sequence_step(vec![0.8, -0.5, 0.5, 0.0, 0.0], None)],
    };
    let execution =
        within(client.start_job_execution(job, Vec::new(), "Verify job acceptance".into()))
            .await??;
    let stopped = within(execution.wait()).await??;
    assert_eq!(stopped.id, execution.id());
    assert!(matches!(stopped.phase, JobRunPhase::Stopped { .. }));
    assert!(
        stopped
            .steps
            .iter()
            .flatten()
            .all(|control_group| control_group.record.outcome() != Some(CommandOutcome::Completed))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn continuing_with_revised_steps_runs_only_the_new_program() -> TestResult {
    let prefix_control_group = "prefix_control_group";
    let server =
        TestServer::start_with_control_groups(&[prefix_control_group, CONTROL_GROUP], None).await?;
    let client = server.connect().await?;
    within(client.enable(prefix_control_group)).await??;
    let first = JobStep::single(
        prefix_control_group,
        ControlGroupCommand::Gripper {
            gripper_opening: 0.3,
            max_joint_speed: None,
        },
    );
    let invalid = joint_sequence_step(vec![100.0, -0.5, 0.5, 0.0, 0.0], None);
    let program = |steps| Job { steps };
    let stopped = within(client.run_job(
        program(vec![
            first,
            joint_sequence_step(vec![0.2, -0.5, 0.5, 0.0, 0.0], None),
        ]),
        "Verify robot execution".into(),
    ))
    .await??;
    assert_eq!(stopped.steps.len(), 1);
    assert_eq!(stopped.steps[0][0].control_group, prefix_control_group);
    assert!(matches!(stopped.phase, JobRunPhase::Stopped { .. }));
    within(client.enable(CONTROL_GROUP)).await??;
    completed_step_record(
        within(run_motion_step(
            &client,
            gripper_step(prefix_control_group, 0.75),
        ))
        .await??,
    )?;

    let invalid_revision = within(client.continue_job_execution(
        &stopped.id,
        program(vec![invalid]),
        hebbian_rua::JobContinuationOptions::default(),
        "Verify robot execution".into(),
    ))
    .await?;
    assert!(matches!(
        invalid_revision,
        Err(Error::Http { status: 422, .. })
    ));

    let replacement = joint_sequence_step(vec![-0.2, -0.5, 0.5, 0.0, 0.0], None);
    let prior_reference = stopped.id.clone();
    let camera_blocked = within(client.continue_job_execution(
        &prior_reference,
        program(vec![replacement.clone()]),
        hebbian_rua::JobContinuationOptions {
            required_cameras: vec!["missing".to_owned().try_into()?],
            ..Default::default()
        },
        "Verify a required camera gates continued motion".into(),
    ))
    .await??;
    let camera_blocked = within(camera_blocked.wait()).await??;
    assert_required_camera_blocked(camera_blocked);
    let execution = within(client.continue_job_execution(
        &prior_reference,
        program(vec![replacement.clone()]),
        hebbian_rua::JobContinuationOptions::default(),
        "Verify robot execution".into(),
    ))
    .await??;
    let completed = within(execution.wait()).await??;
    assert_eq!(completed.phase, JobRunPhase::Completed);
    assert_eq!(completed.control_groups, vec![CONTROL_GROUP]);
    assert_eq!(completed.requested_steps, vec![replacement]);
    assert_eq!(
        completed.continuation,
        Some(hebbian_contracts::JobContinuation {
            prior_job_run_id: stopped.id,
            parent_attempted_steps: 1,
        })
    );
    assert_eq!(completed.steps.len(), 1);
    assert_eq!(
        completed.steps[0][0].record.destination_joints(),
        Some([-0.2, -0.5, 0.5, 0.0, 0.0].as_slice())
    );
    let state = client.get_state().await?;
    let opening = state
        .control_groups
        .iter()
        .find(|sample| sample.control_group == prefix_control_group)
        .and_then(|sample| sample.gripper_opening);
    assert!(opening.is_some_and(|opening| (opening - 0.75).abs() < 0.02));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn imported_compilations_rebuild_source_without_trusting_saved_operations() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let source = Job {
        steps: vec![JobStep::single(
            CONTROL_GROUP,
            ControlGroupCommand::Gripper {
                gripper_opening: 0.8,
                max_joint_speed: None,
            },
        )],
    };
    let CompilationOutcome::Compiled { artifact } = client.compile_job(&source).await? else {
        return Err("valid source failed compilation".into());
    };
    let current_schema_version = artifact.schema_version;
    let mut exported = *artifact;
    exported.schema_version = current_schema_version - 1;
    assert!(matches!(
        client.import_compiled_job(&exported).await,
        Err(Error::Http { status: 422, body }) if body.contains("Unsupported compilation schema")
    ));
    exported.schema_version = current_schema_version;
    exported.compiler_version = "another-compiler".into();
    exported.server_instance_id = "another-server".into();
    exported.compiled.steps.clear();
    exported.targets.clear();
    let CompilationOutcome::Compiled { artifact: imported } =
        client.import_compiled_job(&exported).await?
    else {
        return Err("valid exported source failed import".into());
    };
    assert_eq!(imported.compilation_id, exported.compilation_id);
    assert_eq!(imported.source, source);
    assert_eq!(imported.compiled.steps.len(), 1);
    assert_eq!(
        imported.compiled.steps[0],
        hebbian_rua::contracts::CompiledStep::SingleControlGroup {
            control_group: CONTROL_GROUP.into(),
            controller_group: imported.targets[CONTROL_GROUP].controller_group.clone(),
            op: hebbian_rua::contracts::CompiledSingleControlGroupOp::Gripper {
                opening: 0.8.try_into().unwrap(),
                max_joint_speed: None,
            },
        }
    );
    assert_eq!(imported.schema_version, current_schema_version);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn compiled_submission_retries_share_one_physical_execution() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let source = Job {
        steps: vec![JobStep::single(
            CONTROL_GROUP,
            ControlGroupCommand::Gripper {
                gripper_opening: 0.8,
                max_joint_speed: None,
            },
        )],
    };
    let CompilationOutcome::Compiled { artifact } = client.compile_job(&source).await? else {
        return Err("valid source failed compilation".into());
    };
    within(client.enable(CONTROL_GROUP)).await??;
    let transport = reqwest::Client::new();
    let instance = client.get_server_instance().await?;
    let submission = hebbian_rua::contracts::SubmitJobRunRequest {
        required_cameras: Vec::new(),
        purpose: "Verify robot execution".into(),
        trace_context: None,
        request_id: uuid::Uuid::new_v4().to_string(),
        program: hebbian_contracts::JobProgram::Compiled {
            compilation_id: artifact.compilation_id,
            continuation: None,
        },
        server_instance_id: instance.id.clone(),
        await_first_admission: false,
        capture_cameras: vec![],
        demonstration_label: None,
        operator: None,
        expected_revisions: BTreeMap::new(),
    };
    let submit = || {
        transport
            .post(format!("{}/job-runs", server.robot_url))
            .json(&submission)
            .send()
    };
    let (first, retry) = tokio::join!(submit(), submit());
    let first_id: String = first?.error_for_status()?.json().await?;
    let retry_id: String = retry?.error_for_status()?.json().await?;
    assert_eq!(first_id, submission.request_id);
    assert_eq!(first_id, retry_id);
    let completed = within(client.wait_for_job_run(&first_id)).await??;
    assert_eq!(completed.phase, JobRunPhase::Completed);
    assert_eq!(completed.steps.len(), 1);
    let command_id = completed.steps[0][0].record.command_id.clone();

    let retried_id: String = submit().await?.error_for_status()?.json().await?;
    assert_eq!(retried_id, first_id);
    let after_retry = client.inspect_run(&retried_id).await?;
    assert_eq!(after_retry.steps[0][0].record.command_id, command_id);

    let reused_for_command = transport
        .post(format!("{}/commands", server.robot_url))
        .json(&json!({
            "operation_id": submission.request_id,
            "server_instance_id": instance.id,
            "control_group": CONTROL_GROUP,
            "command": { "kind": "disable" },
        }))
        .send()
        .await?;
    assert_eq!(reused_for_command.status(), reqwest::StatusCode::CONFLICT);

    assert_cancelled_program_cannot_start(&transport, &server.robot_url, &client, &submission)
        .await?;

    let mut conflicting = submission;
    let conflicting_id = uuid::Uuid::new_v4().to_string();
    conflicting.program = hebbian_contracts::JobProgram::Compiled {
        compilation_id: conflicting_id.clone(),
        continuation: None,
    };
    let refused = transport
        .post(format!("{}/job-runs", server.robot_url))
        .json(&conflicting)
        .send()
        .await?;
    assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
    assert!(refused.text().await?.contains("different work"));
    let missing = transport
        .get(format!(
            "{}/jobs/compiled/{}",
            server.robot_url, conflicting_id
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
    submission: &hebbian_rua::contracts::SubmitJobRunRequest,
) -> TestResult {
    let mut cancelled = submission.clone();
    cancelled.request_id = uuid::Uuid::new_v4().to_string();
    let cancellation = transport
        .post(format!(
            "{server_url}/job-runs/{}/cancel",
            cancelled.request_id
        ))
        .send()
        .await?;
    assert_eq!(cancellation.status(), reqwest::StatusCode::NO_CONTENT);
    let cancelled_submission = transport
        .post(format!("{server_url}/job-runs"))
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
async fn a_preview_answers_without_moving_the_control_group() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    let without_lease = client
        .preview_poses(&PosePreviewBatchRequest {
            control_group: "unknown".into(),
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
    within(client.enable(CONTROL_GROUP)).await??;
    let before = within(client.state()).await??.control_groups.remove(0);
    let reachable = PreviewPose {
        max_joint_speed: None,
        max_joint_acceleration: None,
        max_joint_jerk: None,
        position: before
            .tool
            .as_ref()
            .ok_or("the control group reports no tool pose")?
            .position,
        orientation: None,
    };
    let (valid_preview, unknown_control_group_preview) = tokio::join!(
        client.preview_pose_candidates(CONTROL_GROUP, vec![(None, reachable.clone())]),
        client.preview_pose_candidates("unknown", vec![(None, reachable.clone())]),
    );
    assert!(valid_preview.is_ok());
    assert!(matches!(
        unknown_control_group_preview?[0].answer,
        PreviewAnswer::Refused { .. }
    ));

    assert_http_pose_preview_batch(&client, reachable).await?;

    within(client.preview_pose_candidates(
        CONTROL_GROUP,
        vec![(
            None,
            PreviewPose {
                max_joint_speed: None,
                max_joint_acceleration: None,
                max_joint_jerk: None,
                position: [50.0, 50.0, 50.0],
                orientation: None,
            },
        )],
    ))
    .await??;
    let after = within(client.state()).await??.control_groups.remove(0);
    assert_eq!(after.mode, before.mode);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn per_move_caps_are_resolved_the_same_in_preview_and_execution() -> TestResult {
    use hebbian_rua::contracts::{EffectiveMotionLimits, RecordedCommand};

    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let state = within(client.state()).await??;
    let control_group = &state.control_groups[0];
    let tool = control_group
        .tool
        .as_ref()
        .ok_or("expected tool feedback")?;
    let requested = PreviewPose {
        position: tool.position,
        orientation: None,
        max_joint_speed: Some(0.4.try_into()?),
        max_joint_acceleration: Some(0.7),
        max_joint_jerk: Some(2.0),
    };
    let preview =
        within(client.preview_pose_candidates(CONTROL_GROUP, vec![(None, requested.clone())]))
            .await??;
    let PreviewAnswer::Projected { projection } = &preview[0].answer else {
        return Err("expected a projected pose".into());
    };
    let expected = EffectiveMotionLimits {
        max_joint_speed: 0.4,
        max_joint_acceleration: 0.7,
        max_joint_jerk: 2.0,
    };
    assert_eq!(projection.effective_motion_limits, Some(expected));

    let mut target = control_group.measured_joints.clone();
    target[0] += 0.05;
    let invalid = client
        .preview_pose_candidates(
            CONTROL_GROUP,
            vec![(
                None,
                PreviewPose {
                    max_joint_jerk: Some(1e6),
                    ..requested
                },
            )],
        )
        .await?;
    assert!(matches!(
        invalid[0].answer,
        PreviewAnswer::Refused {
            reason: RejectionReason::InvalidTarget,
            ..
        }
    ));
    let capped_step = |max_joint_jerk| {
        JobStep::single(
            CONTROL_GROUP,
            ControlGroupCommand::Move {
                goal: MoveGoal::Joints {
                    joints: target.clone(),
                },
                max_joint_speed: requested.max_joint_speed.map(f64::from),
                max_joint_acceleration: requested.max_joint_acceleration,
                max_joint_jerk,
                at_seconds: None,
                waypoints: Vec::new(),
                gripper_opening: None,
            },
        )
    };
    let rejected = run_motion_step(&client, capped_step(Some(1e6))).await;
    assert!(matches!(rejected, Err(Error::Http { status: 422, .. })));

    let record = completed_step_record(
        within(run_motion_step(
            &client,
            capped_step(requested.max_joint_jerk),
        ))
        .await??,
    )?;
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
            control_group: CONTROL_GROUP.into(),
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
            control_group: CONTROL_GROUP.into(),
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
        robot: None,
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
    let trace_context = TraceContext {
        traceparent: "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_owned(),
        tracestate: None,
    };
    let record = within(client.enable_with(
        CONTROL_GROUP,
        CommandOptions {
            max_joint_acceleration: None,
            max_joint_jerk: None,
            trace_context: Some(trace_context.clone()),
            ..CommandOptions::default()
        },
    ))
    .await??;
    assert_eq!(record.trace_context, Some(trace_context));

    let submit_at = |revision| {
        client.start_job_execution_with(
            Job {
                steps: vec![joint_sequence_step(REST.to_vec(), None)],
            },
            "Verify the planning revision".into(),
            hebbian_rua::JobSubmissionOptions {
                expected_revisions: BTreeMap::from([(CONTROL_GROUP.to_owned(), revision)]),
                ..Default::default()
            },
        )
    };
    let current = within(client.state()).await??.control_groups[0].revision;
    let stale = within(submit_at(current + 1)).await??;
    let stopped = within(stale.wait()).await??;
    assert!(matches!(
        stopped.phase,
        JobRunPhase::Stopped {
            failure: ExecutionFailure::Admission {
                reason: RejectionReason::StaleRevision,
                ..
            } | ExecutionFailure::Preparation {
                reason: RejectionReason::StaleRevision,
                ..
            }
        }
    ));
    let execution = within(submit_at(current)).await??;
    assert_eq!(
        within(execution.wait()).await??.phase,
        JobRunPhase::Completed
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_job_stops_and_is_published_on_the_updates() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let completion_client = server.connect().await?;
    completion_client.close_event_stream();
    assert!(matches!(
        within(completion_client.wait_for_job_run(&uuid::Uuid::new_v4().to_string())).await?,
        Err(Error::Http { status: 404, .. })
    ));
    let mut updates = client.job_run_updates();
    let id = within(client.start_job(
        Job {
            steps: vec![JobStep::single(
                CONTROL_GROUP,
                ControlGroupCommand::Move {
                    at_seconds: None,
                    max_joint_acceleration: None,
                    max_joint_jerk: None,
                    waypoints: vec![],
                    goal: MoveGoal::Joints {
                        joints: vec![1.0, -0.5, 0.5, 0.0, 0.0],
                    },
                    gripper_opening: None,
                    max_joint_speed: Some(0.05),
                },
            )],
        },
        "Verify robot execution".into(),
    ))
    .await??;
    within(completion_client.cancel_job_run(&id)).await??;
    let ended = within(completion_client.wait_for_job_run(&id)).await??;
    assert!(matches!(ended.phase, JobRunPhase::Canceled { .. }));
    let published = within(updates.wait_for(|job_run| {
        job_run
            .as_ref()
            .is_some_and(|job_run| job_run.id == id && job_run.phase == ended.phase)
    }))
    .await??;
    drop(published);
    let next_id = within(client.start_job(
        Job {
            steps: vec![joint_sequence_step(REST.to_vec(), None)],
        },
        "Verify the control group is available after cancellation".into(),
    ))
    .await??;
    let next_run = within(client.wait_for_job_run(&next_id)).await??;
    assert_eq!(next_run.phase, JobRunPhase::Completed);
    let retained = within(client.wait_for_job_run(&id)).await??;
    assert_eq!(retained.phase, ended.phase);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_abandoned_model_tools_stops_their_job() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let mut updates = client.job_run_updates();
    let tools = RobotTools::new(client.clone(), CONTROL_GROUP);
    let waiting_tools = tools.clone();
    let waiting = tokio::spawn(async move {
        waiting_tools
            .execute(
                RobotToolCall {
                    id: "slow-motion".into(),
                    name: "run_job".into(),
                    arguments: json!({
                        "purpose": "Verify explicit agent cancellation",
                        "steps": [{
                            "goal": {
                                "joints_degrees": [57, -29, 29, 0, 0]
                            },
                            "max_joint_speed_degrees_per_second": 3
                        }]
                    }),
                },
                CommandOptions::default(),
            )
            .await
    });
    let id = {
        let running = within(updates.wait_for(|job| {
            job.as_ref()
                .is_some_and(|job| matches!(job.phase, JobRunPhase::Running { .. }))
        }))
        .await??;
        running.as_ref().ok_or("job did not start")?.id.clone()
    };
    waiting.abort();
    let _ = waiting.await;
    within(tools.cancel_active_jobs()).await??;
    let ended = within(client.wait_for_job_run(&id)).await??;
    assert!(matches!(ended.phase, JobRunPhase::Canceled { .. }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_job_outlives_the_submitting_client() -> TestResult {
    let server = TestServer::start().await?;
    let first = server.connect().await?;
    let second = server.connect().await?;
    within(first.enable(CONTROL_GROUP)).await??;
    let operation_id = uuid::Uuid::new_v4();
    let options = || hebbian_rua::JobSubmissionOptions {
        operation_id: Some(operation_id),
        ..Default::default()
    };
    let source = Job {
        steps: vec![
            joint_sequence_step(vec![0.2, -0.5, 0.5, 0.0, 0.0], Some(2.0)),
            joint_sequence_step(REST.to_vec(), None),
        ],
    };
    let purpose = "Finish without a submitting client";
    let admitted =
        within(first.start_job_execution_with(source.clone(), purpose.into(), options())).await??;
    within(first.wait_for_state(|state| state.control_groups[0].active_command.is_some()))
        .await??;
    first.close_event_stream();
    drop(first);

    let recovered =
        within(second.start_job_execution_with(source, purpose.into(), options())).await??;
    assert_eq!(recovered.id(), admitted.id());
    let outcome = within(recovered.wait()).await??;
    assert_eq!(outcome.phase, JobRunPhase::Completed);
    assert_eq!(outcome.steps.len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_out_of_range_sequence_target_prevents_the_first_step_from_running() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let steps = [
        vec![100.0, -0.5, 0.5, 0.0, 0.0],
        vec![0.2, -0.5, 0.5, 0.0, 0.0],
    ]
    .into_iter()
    .map(|joints| joint_sequence_step(joints, None))
    .collect();
    let source = Job { steps };
    let compilation = within(client.compile_job(&source)).await??;
    let CompilationOutcome::Rejected { diagnostics } = compilation else {
        return Err("out-of-range program compiled".into());
    };
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.step == Some(0))
    );
    let submission = within(client.start_job(source, "Verify robot execution".into())).await?;
    assert!(matches!(submission, Err(Error::Http { status: 422, .. })));
    assert_eq!(
        client.get_state().await?.control_groups[0].measured_joints,
        REST
    );
    Ok(())
}

async fn assert_model_tool_batches(tools: &RobotTools) -> TestResult {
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
                "run_job",
                json!({"purpose":"Check jaw motion","steps":[{"gripper_opening":0.4}]}),
            ),
            call("observe_robot", json!({"wait_seconds":0})),
        ],
        CommandOptions::default(),
    ))
    .await?;
    assert!(matches!(
        completed[0].outcome,
        RobotToolOutcome::Returned(_)
    ));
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

async fn assert_constrained_tool_move(tools: &RobotTools, client: &RuaClient) -> TestResult {
    let examples: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/model-tool-simulation.json"
    ))?;
    let tool_pose = client.state().await?.control_groups[0]
        .tool
        .clone()
        .ok_or("missing tool pose")?;
    let limited = within(tools.execute(
        RobotToolCall { id: "limited".into(), name: "run_job".into(), arguments: json!({"purpose":"Check motion limits","steps":[{"goal":{"position_mm":examples["limited_position_millimeters"],"orientation":{"quaternion":tool_pose.quaternion}}}]}) },
        CommandOptions::default(),
    )).await??;
    let RobotToolOutcome::Incomplete(limited) = limited.outcome else {
        return Err("constrained move was not reported as incomplete".into());
    };
    assert_eq!(limited["phase"]["state"], "stopped");
    Ok(())
}

async fn assert_model_pose_previews(client: &RuaClient, tools: &RobotTools) -> TestResult {
    let call = |name: &str, arguments| RobotToolCall {
        id: "call-1".into(),
        name: name.into(),
        arguments,
    };
    let preview_position = client.state().await?.control_groups[0]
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
    let absent_control_group = RobotTools::new(client.clone(), "not-an-arm").with_operations(
        &hebbian_rua::contracts::robot_tool_catalog()
            .into_iter()
            .map(|tool| tool.operation)
            .collect(),
    );
    let refused = absent_control_group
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
        absent_control_group
            .definitions()
            .iter()
            .any(|definition| definition.name == "rehome"
                && definition.description != "Custom rehome description")
    );
    Ok(())
}

async fn assert_specialized_model_tools(tools: &RobotTools) -> TestResult {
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
    assert!(tools.definitions().iter().any(|tool| tool.name == "rehome"));
    assert!(
        !specialized
            .definitions()
            .iter()
            .any(|tool| tool.name == "rehome")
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
    within(client.enable(CONTROL_GROUP)).await??;
    let saved_opening = within(client.state())
        .await??
        .control_groups
        .remove(0)
        .gripper_opening
        .ok_or("missing saved gripper opening")?;
    let tools = RobotTools::new(client.clone(), CONTROL_GROUP)
        .with_operations(
            &hebbian_rua::contracts::robot_tool_catalog()
                .into_iter()
                .map(|tool| tool.operation)
                .collect(),
        )
        .with_descriptions(BTreeMap::from([(
            "rehome".into(),
            "Custom rehome description".into(),
        )]));
    assert_specialized_model_tools(&tools).await?;
    let context = tools.context().await?;
    assert!(context.conventions["orientation"].is_string());
    assert!(tools.definitions().iter().any(|definition| {
        definition.name == "rehome" && definition.description == "Custom rehome description"
    }));
    let call = |name: &str, arguments| RobotToolCall {
        id: "call-1".into(),
        name: name.into(),
        arguments,
    };
    assert_model_tool_batches(&tools).await?;
    assert_model_pose_previews(&client, &tools).await?;
    let invalid_gripper = tools
        .execute(
            call(
                "rehome",
                json!({"control_group": CONTROL_GROUP, "opening": "half"}),
            ),
            CommandOptions::default(),
        )
        .await?;
    assert!(matches!(
        invalid_gripper.outcome,
        RobotToolOutcome::InvalidInput(_)
    ));
    assert_constrained_tool_move(&tools, &client).await?;
    let before_rehome = within(client.state()).await??.control_groups.remove(0);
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
    let control_group = within(client.state()).await??.control_groups.remove(0);
    assert!(
        control_group
            .gripper_opening
            .is_some_and(|opening| (opening - saved_opening).abs() < 0.02)
    );
    assert!(
        control_group
            .measured_joints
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
    within(client.enable(CONTROL_GROUP)).await??;
    let tools = RobotTools::new(client.clone(), CONTROL_GROUP);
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
    assert_eq!(raw["phase"]["failure"]["control_group"], CONTROL_GROUP);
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
async fn rehome_returns_to_the_saved_joints_even_if_the_jaw_does_not_open() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let home_joints = within(client.state())
        .await??
        .control_groups
        .remove(0)
        .measured_joints;
    completed_step_record(
        within(run_motion_step(
            &client,
            joint_sequence_step(vec![0.2, -0.5, 0.5, 0.0, 0.0], None),
        ))
        .await??,
    )?;
    *server.jaw_obstruction.lock().unwrap() = Some(JawObstruction::OpeningAt(0.0));

    let record = completed_step_record(
        within(run_motion_step(
            &client,
            JobStep::single(CONTROL_GROUP, ControlGroupCommand::Rehome),
        ))
        .await??,
    )?;
    assert!(
        record
            .detail()
            .is_some_and(|detail| detail.contains("release stopped short"))
    );

    let control_group = within(client.wait_for_state(|state| {
        state.control_groups[0].mode == hebbian_contracts::ControlGroupMode::Holding
    }))
    .await??
    .control_groups
    .remove(0);
    assert_eq!(
        control_group.mode,
        hebbian_contracts::ControlGroupMode::Holding
    );
    assert!(
        control_group
            .measured_joints
            .iter()
            .zip(&home_joints)
            .all(|(measured, home)| (measured - home).abs() < 0.02)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn rehome_completes_with_a_note_when_the_saved_gripper_opening_is_blocked() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    completed_step_record(
        within(run_motion_step(&client, gripper_step(CONTROL_GROUP, 0.5))).await??,
    )?;
    *server.jaw_obstruction.lock().unwrap() = Some(JawObstruction::ClosingAt(0.3));

    let record = completed_step_record(
        within(run_motion_step(
            &client,
            JobStep::single(CONTROL_GROUP, ControlGroupCommand::Rehome),
        ))
        .await??,
    )?;
    assert!(
        record
            .detail()
            .is_some_and(|detail| detail.contains("Saved gripper opening was not reached"))
    );
    let control_group = within(client.wait_for_state(|state| {
        state.control_groups[0].mode == hebbian_contracts::ControlGroupMode::Holding
    }))
    .await??
    .control_groups
    .remove(0);
    assert_eq!(
        control_group.mode,
        hebbian_contracts::ControlGroupMode::Holding
    );
    assert!(
        control_group
            .gripper_opening
            .is_some_and(|opening| opening > 0.02)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn rehome_completes_with_a_note_when_the_saved_gripper_opening_is_clamped() -> TestResult {
    let server = TestServer::start_with_media(&[CONTROL_GROUP], -0.1, None, None).await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    completed_step_record(
        within(run_motion_step(&client, gripper_step(CONTROL_GROUP, 0.5))).await??,
    )?;

    let record = completed_step_record(
        within(run_motion_step(
            &client,
            JobStep::single(CONTROL_GROUP, ControlGroupCommand::Rehome),
        ))
        .await??,
    )?;
    assert!(
        record
            .detail()
            .is_some_and(|detail| detail.contains("Saved gripper opening was not reached"))
    );
    let control_group = within(client.wait_for_state(|state| {
        state.control_groups[0].mode == hebbian_contracts::ControlGroupMode::Holding
    }))
    .await??
    .control_groups
    .remove(0);
    assert_eq!(
        control_group.mode,
        hebbian_contracts::ControlGroupMode::Holding
    );
    assert!(
        control_group
            .gripper_opening
            .is_some_and(|opening| opening.abs() < 0.02)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gripper_command_reports_whether_the_jaw_arrived_or_stopped_short() -> TestResult {
    const BLOCKED_AT_RADIANS: f64 = 0.3;
    let server = TestServer::start_with_jaw_blocked_at(Some(BLOCKED_AT_RADIANS)).await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;

    let opened = completed_step_record(
        within(run_motion_step(&client, gripper_step(CONTROL_GROUP, 0.5))).await??,
    )?;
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
    let closed = completed_step_record(
        within(run_motion_step(&client, gripper_step(CONTROL_GROUP, 0.0))).await??,
    )?;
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
        TestServer::start_with_media(&[CONTROL_GROUP], 0.0, None, Some(listener.local_addr()?))
            .await?;
    let media_task = tokio::spawn(async move { axum::serve(listener, media).await });
    let (client, _) = RuaClient::connect_with(hebbian_rua::ConnectOptions {
        server: server.url.clone(),
        robot: None,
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
    let server = TestServer::start_with_control_groups(&["left", "right"], None).await?;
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
    use hebbian_rua::contracts::ControlGroupCommand;
    let server = TestServer::start_with_control_groups(&["left", "right"], None).await?;
    let client = server.connect().await?;
    within(client.enable("left")).await??;
    let action = |pan, gripper_opening| ControlGroupCommand::Move {
        at_seconds: None,
        max_joint_acceleration: None,
        max_joint_jerk: None,
        waypoints: vec![],
        goal: MoveGoal::Joints {
            joints: vec![pan, -0.5, 0.5, 0.0, 0.0],
        },
        gripper_opening,
        max_joint_speed: None,
    };
    let first = within(client.run_job(
        Job {
            steps: vec![JobStep {
                control_groups: BTreeMap::from([
                    ("left".into(), action(0.1, None)),
                    ("right".into(), action(-0.1, None)),
                ]),
            }],
        },
        "Verify robot execution".into(),
    ))
    .await??;
    assert!(matches!(first.phase, JobRunPhase::Stopped { .. }));
    let state = client.state().await?;
    let left = state
        .control_groups
        .iter()
        .find(|sample| sample.control_group == "left")
        .ok_or("missing left arm")?;
    assert!((left.measured_joints[0] - REST[0]).abs() < 1e-6);
    assert_eq!(left.gripper_opening, Some(0.0));
    within(client.enable("right")).await??;
    let result = within(client.run_job(
        Job {
            steps: vec![
                JobStep {
                    control_groups: BTreeMap::from([
                        ("left".into(), action(0.1, None)),
                        ("right".into(), action(-0.1, None)),
                    ]),
                },
                JobStep::single("left", action(0.0, Some(0.2))),
            ],
        },
        "Verify robot execution".into(),
    ))
    .await??;
    assert_eq!(result.phase, JobRunPhase::Completed);
    assert_eq!(result.control_groups, ["left", "right"]);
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
        state.control_groups.iter().all(|sample| {
            let target = if sample.control_group == "left" {
                0.0
            } else {
                -0.1
            };
            (sample.measured_joints[0] - target).abs() < 0.02
        })
    }))
    .await??;
    assert_eq!(state.control_groups.len(), 2);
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
    client: &RuaClient,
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

    let no_capture = client
        .start_job(
            Job {
                steps: vec![JobStep::single(
                    CONTROL_GROUP,
                    ControlGroupCommand::Gripper {
                        gripper_opening: 0.0,
                        max_joint_speed: None,
                    },
                )],
            },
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
    let server =
        TestServer::start_with_media(&[CONTROL_GROUP], 0.0, None, Some(media_address)).await?;
    let media_task = tokio::spawn(async move { axum::serve(listener, media).await });
    let (client, _) = RuaClient::connect_with(ConnectOptions {
        server: server.url.clone(),
        robot: None,
        run_after: None,
    })
    .await?;
    client.enable(CONTROL_GROUP).await?;
    let tools = RobotTools::new(client.clone(), CONTROL_GROUP)
        .with_cameras(vec!["front".into(), "missing".into()]);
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
    verify_server_retained_job_images(&server.url, &client, job_run_id, &history).await?;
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
    media_task.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn timed_waypoint_opens_the_jaw_and_each_move_uses_its_own_clock() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let mut waypoint = REST.to_vec();
    waypoint[0] += 0.1;
    let mut goal = REST.to_vec();
    goal[0] += 0.23;
    let execution = within(client.start_job(
        Job {
            steps: vec![
                JobStep::single(
                    CONTROL_GROUP,
                    ControlGroupCommand::Move {
                        at_seconds: Some(3.0),
                        max_joint_acceleration: None,
                        max_joint_jerk: None,
                        goal: MoveGoal::Joints {
                            joints: goal.clone(),
                        },
                        waypoints: vec![hebbian_contracts::JobWaypoint {
                            at_seconds: Some(1.5),
                            at: hebbian_contracts::MoveGoal::Joints { joints: waypoint },
                            gripper_opening: Some(0.35.try_into()?),
                        }],
                        gripper_opening: None,
                        max_joint_speed: None,
                    },
                ),
                joint_sequence_step(REST.to_vec(), Some(2.0)),
            ],
        },
        "Verify robot execution".into(),
    ))
    .await??;
    let before_waypoint = within(client.wait_for_state(|state| {
        (0.02..0.08).contains(&state.control_groups[0].measured_joints[0])
    }))
    .await??;
    assert!(
        before_waypoint.control_groups[0]
            .gripper_opening
            .is_some_and(|opening| opening < 0.01)
    );
    let after_waypoint = within(client.wait_for_state(|state| {
        let control_group = &state.control_groups[0];
        (0.1..0.22).contains(&control_group.measured_joints[0])
            && control_group
                .gripper_opening
                .is_some_and(|opening| opening > 0.01)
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
    let waypoint_observed = after_waypoint.control_groups[0].sampled_unix_nano.unwrap();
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
        state.control_groups[0]
            .gripper_opening
            .is_some_and(|opening| (opening - 0.35).abs() < 0.05)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_before_a_waypoint_leaves_the_gripper_closed() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let source: Job = serde_json::from_value(json!({"steps":[{"control_groups":{(CONTROL_GROUP):{
        "kind": "move",
        "goal": {"kind":"joints","joints":[0.4,-0.5,0.5,0.0,0.0]},
        "waypoints":[{"at":{"kind":"joints","joints":[0.22,-0.5,0.5,0.0,0.0]},"gripper_opening":1.0}]
    }}}]}))?;
    let execution = within(client.start_job(source, "Verify robot execution".into())).await??;
    within(client.wait_for_state(|state| {
        (0.01..0.08).contains(&state.control_groups[0].measured_joints[0])
    }))
    .await??;
    within(client.cancel_job_run(&execution)).await??;
    let result = within(client.wait_for_job_run(&execution)).await??;
    assert!(matches!(result.phase, JobRunPhase::Canceled { .. }));
    let state = within(client.get_state()).await??;
    assert!(state.control_groups[0].measured_joints[0] < 0.22);
    assert!(
        state.control_groups[0]
            .gripper_opening
            .is_some_and(|opening| opening < 0.01)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waypoint_can_reverse_an_unfinished_step_gripper_move() -> TestResult {
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let source = serde_json::from_value(json!({"steps":[{"control_groups":{(CONTROL_GROUP):{
        "kind": "move",
        "goal": {"kind":"joints","joints":[0.02,-0.5,0.5,0.0,0.0]},
        "gripper_opening":1.0,
        "max_joint_speed":0.15,
        "waypoints":[{"at":{"kind":"joints","joints":[0.01,-0.5,0.5,0.0,0.0]},"gripper_opening":0.0}]
    }}}]}))?;
    let execution = within(client.start_job(source, "Verify robot execution".into())).await??;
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
        state.control_groups[0]
            .gripper_opening
            .is_some_and(|opening| opening < 0.02)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn interactive_job_reserves_one_arm_then_returns_it_to_jobs() -> TestResult {
    use hebbian_rua::contracts::LivePose;
    let server = TestServer::start().await?;
    let client = server.connect().await?;
    within(client.enable(CONTROL_GROUP)).await??;
    let state = within(client.state()).await??;
    let control_group = &state.control_groups[0];
    let tool = control_group
        .tool
        .as_ref()
        .ok_or("expected tool feedback")?;
    let refused_open = within(client.start_interactive_job(
        CONTROL_GROUP,
        control_group.revision.wrapping_add(1),
        None,
    ))
    .await?;
    assert!(matches!(refused_open, Err(error) if error.to_string().contains("revision changed")));
    let mut motion =
        within(client.start_interactive_job(CONTROL_GROUP, control_group.revision, None)).await??;
    assert!(
        client
            .start_interactive_job(CONTROL_GROUP, control_group.revision, None)
            .await
            .is_err()
    );
    let pose = LivePose {
        position: tool.position,
        orientation: None,
    };
    within(motion.update(pose.clone())).await??;
    let id = motion.run.id().to_owned();
    within(motion.hold()).await??;
    assert!(within(motion.run.status()).await??.phase.is_active());
    within(motion.update(pose)).await??;
    within(motion.finish()).await??;
    assert!(matches!(
        within(client.inspect_run(&id)).await??.phase,
        JobRunPhase::Completed
    ));
    let run = within(run_motion_step(&client, gripper_step(CONTROL_GROUP, 0.5))).await??;
    completed_step_record(run)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_an_idle_interactive_job_allows_takeover_and_fences_late_input() -> TestResult {
    let server = TestServer::start().await?;
    let first = server.connect().await?;
    let next = server.connect().await?;
    within(first.enable(CONTROL_GROUP)).await??;
    let revision = within(first.state()).await??.control_groups[0].revision;
    let mut previous = within(first.start_interactive_job(CONTROL_GROUP, revision, None)).await??;
    let id = previous.run.id();
    within(next.cancel_job_run(id)).await??;
    assert!(matches!(
        within(previous.run.wait()).await??.phase,
        JobRunPhase::Canceled { .. }
    ));
    let replacement = within(next.start_interactive_job(CONTROL_GROUP, revision, None)).await??;
    assert!(within(previous.hold()).await?.is_err());
    within(replacement.finish()).await??;
    Ok(())
}
