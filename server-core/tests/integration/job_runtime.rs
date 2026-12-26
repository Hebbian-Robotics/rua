use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use hebbian_contracts::{
    CommandAnswer, CommandSubmissionRequest, ControlCommand, ControlGroupCommand, ControlGroupMode,
    Job, JobProgram, JobRunPhase, JobStep, MoveGoal, SubmitJobRunRequest,
};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_link::Link;
use hebbian_rua_controller::control_loop::ControlGroupSetup;
use hebbian_rua_controller::motion_authority::MotionAuthority;
use hebbian_rua_controller::plant::NoPhysicsStandIn;
use hebbian_rua_core::runtime::{CommandError, JobCompilation, JobError, JobRuntime};
use uuid::Uuid;

use super::support::RunningControlGroups;

const WAIT: Duration = Duration::from_secs(10);

fn control_request(runtime: &JobRuntime, command: ControlCommand) -> CommandSubmissionRequest {
    CommandSubmissionRequest {
        control_group: "arm".into(),
        command,
        operation_id: Uuid::new_v4().to_string(),
        server_instance_id: runtime.instance_id().to_owned(),
        expected_revision: None,
        trace_context: None,
    }
}

async fn enable_simulated_control_group(runtime: &Arc<JobRuntime>) -> Result<RunningControlGroups> {
    let mut input =
        ControllerConfig::parse(include_str!("../support/two_joint_config.json"))?.into_input();
    input.urdf = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/two_joint.urdf").into();
    input.tool_link = Some("lower".into());
    let config = ControllerConfig::try_from(input)?;
    let authority = Arc::new(MotionAuthority::new());
    let (link, endpoint) = Link::new(&config, Arc::clone(&authority))?;
    let mut mode = link.handle().changes();
    runtime.attach_control_groups(BTreeMap::from([("arm".into(), link.handle())]), authority);
    let control_groups = RunningControlGroups::start(vec![(
        ControlGroupSetup::new(
            "arm".into(),
            config,
            NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02),
            endpoint,
        ),
        link,
    )]);
    tokio::time::timeout(WAIT, mode.wait_for(Option::is_some)).await??;
    let answer = runtime
        .submit_command(control_request(runtime, ControlCommand::Enable))
        .await?;
    assert!(
        matches!(answer, CommandAnswer::Accepted { .. }),
        "{answer:?}"
    );
    tokio::time::timeout(
        WAIT,
        mode.wait_for(|mode| *mode == Some(ControlGroupMode::Holding)),
    )
    .await??;
    Ok(control_groups)
}

fn slow_move() -> Job {
    Job {
        steps: vec![JobStep::single(
            "arm",
            ControlGroupCommand::Move {
                goal: MoveGoal::Joints {
                    joints: vec![1.5, -1.5],
                },
                waypoints: Vec::new(),
                at_seconds: None,
                gripper_opening: None,
                max_joint_speed: Some(0.15),
                max_joint_acceleration: None,
                max_joint_jerk: None,
            },
        )],
    }
}

fn submission(runtime: &JobRuntime, program: JobProgram) -> SubmitJobRunRequest {
    SubmitJobRunRequest {
        request_id: Uuid::new_v4().to_string(),
        server_instance_id: runtime.instance_id().to_owned(),
        purpose: "Exercise a simulated control group".into(),
        program,
        expected_revisions: BTreeMap::new(),
        await_first_admission: true,
        capture_cameras: Vec::new(),
        required_cameras: Vec::new(),
        operator: None,
        demonstration_label: None,
        trace_context: None,
    }
}

#[tokio::test]
async fn a_canceled_compiled_job_replays_after_restart_without_a_controller() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let history = directory.path().join("history.sqlite3");
    let tasks = tokio::runtime::Handle::current();
    let runtime = JobRuntime::new(&tasks, Arc::default());
    runtime.attach_job_history(&history, hebbian_rua_core::runtime::HistorySources::none())?;
    let control_groups = enable_simulated_control_group(&runtime).await?;
    let artifact = match runtime.compile_job(slow_move())? {
        JobCompilation::Ready(artifact) => artifact,
        JobCompilation::Rejected(errors) => anyhow::bail!("Unexpected diagnostics {errors:?}"),
    };
    let mut request = submission(
        &runtime,
        JobProgram::Compiled {
            compilation_id: artifact.compilation.compilation_id.clone(),
            continuation: None,
        },
    );
    let id = runtime.submit_job(request.clone()).await?;
    let active = runtime.job_run(&id).await?.context("missing active run")?;
    assert_eq!(active.phase, JobRunPhase::Running { step: 0 });
    assert_eq!(
        active.compilation_id,
        Some(artifact.compilation.compilation_id.clone())
    );
    assert!(!runtime.ready_for_maintenance().await);
    assert!(runtime.cancel_job_run(&id).await?);
    let canceled = runtime
        .wait_job_run_completion(&id, WAIT)
        .await?
        .context("stop timed out")?;
    assert_eq!(canceled.phase, JobRunPhase::Canceled { step: 0 });
    assert!(runtime.ready_for_maintenance().await);
    drop(control_groups);
    drop(runtime);

    let restarted = JobRuntime::new(&tasks, Arc::default());
    restarted.attach_job_history(&history, hebbian_rua_core::runtime::HistorySources::none())?;
    request.server_instance_id = restarted.instance_id().to_owned();
    request.request_id.make_ascii_uppercase();
    assert_eq!(restarted.submit_job(request.clone()).await?, id);
    assert_eq!(restarted.job_run(&id).await?, Some(canceled));
    assert!(restarted.latest_job_run().await?.is_none());
    request.purpose = "Reuse this ID for different work".into();
    assert!(matches!(
        restarted.submit_job(request).await,
        Err(JobError::ConflictingRequest)
    ));
    Ok(())
}

#[tokio::test]
async fn invalidating_an_assignment_preserves_replay_and_disable_but_refuses_new_work() -> Result<()>
{
    let directory = tempfile::tempdir()?;
    let runtime = JobRuntime::new(&tokio::runtime::Handle::current(), Arc::default());
    runtime.attach_job_history(
        &directory.path().join("history.sqlite3"),
        hebbian_rua_core::runtime::HistorySources::none(),
    )?;
    let _control_groups = enable_simulated_control_group(&runtime).await?;
    let mut request = submission(&runtime, JobProgram::Source { job: slow_move() });
    let id = runtime.submit_job(request.clone()).await?;
    runtime.invalidate_assignment();
    assert_eq!(runtime.submit_job(request.clone()).await?, id);
    let interrupted = runtime
        .wait_job_run_completion(&id, WAIT)
        .await?
        .context("the old assignment did not release the control group")?;
    assert!(!matches!(interrupted.phase, JobRunPhase::Completed));
    let disabled = runtime
        .submit_command(control_request(
            &runtime,
            ControlCommand::Disable { immediately: true },
        ))
        .await?;
    assert!(
        matches!(disabled, CommandAnswer::Accepted { .. }),
        "{disabled:?}"
    );
    assert!(matches!(
        runtime
            .submit_command(control_request(&runtime, ControlCommand::Enable))
            .await,
        Err(CommandError::AssignmentUnavailable(_))
    ));
    request.request_id = Uuid::new_v4().to_string();
    assert!(matches!(
        runtime.submit_job(request).await,
        Err(JobError::Unavailable(_))
    ));
    assert_eq!(runtime.latest_job_run().await?, Some(interrupted));
    Ok(())
}

#[tokio::test]
async fn a_rejected_submission_preserves_the_original_diagnostic_across_restart() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let history = directory.path().join("history.sqlite3");
    let tasks = tokio::runtime::Handle::current();
    let runtime = JobRuntime::new(&tasks, Arc::default());
    runtime.attach_job_history(&history, hebbian_rua_core::runtime::HistorySources::none())?;
    let control_groups = enable_simulated_control_group(&runtime).await?;
    let mut request = submission(
        &runtime,
        JobProgram::Source {
            job: Job { steps: Vec::new() },
        },
    );
    let rejected = runtime.submit_job(request.clone()).await.unwrap_err();
    assert!(
        matches!(&rejected, JobError::CompilationRejected(diagnostics)
        if diagnostics.len() == 1 && diagnostics[0].detail.contains("at least one step"))
    );
    assert!(runtime.job_run(&request.request_id).await?.is_none());
    drop(control_groups);
    drop(runtime);

    let restarted = JobRuntime::new(&tasks, Arc::default());
    restarted.attach_job_history(&history, hebbian_rua_core::runtime::HistorySources::none())?;
    request.server_instance_id = restarted.instance_id().to_owned();
    assert!(matches!(
        restarted.submit_job(request).await,
        Err(JobError::PreviouslyRejected(detail)) if detail == rejected.to_string()
    ));
    Ok(())
}
