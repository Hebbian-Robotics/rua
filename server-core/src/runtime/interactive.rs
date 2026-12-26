use std::{collections::BTreeMap, sync::Arc, time::Duration};

use super::{JobError, JobHistory, required_cameras::RequiredCameras, submissions::OperationId};
use hebbian_contracts::{
    Command, CommandId, ConnectionId, ControlGroupMode, ExecutionFailure, JobInput, JobProgram,
    JobRun, JobRunPhase, JointSpeed, LivePose, LiveTarget, ProjectionOutcome, SubmitJobRunRequest,
    TraceContext,
};
use hebbian_rua_controller::{
    control_link::{LinkHandle, SubmissionAuthority},
    motion_authority::GenerationTicket,
};
use tokio::sync::watch;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

use super::{
    CommandError, JobRuntime, SubmissionContext, WorkAuthority, executor, step_preparation,
};

pub(super) type Inputs = BTreeMap<String, Endpoint>;

#[derive(Clone)]
pub(super) struct Endpoint {
    connection: Option<ConnectionId>,
    input: mpsc::Sender<Input>,

    finish: CancellationToken,
}

struct Input {
    sequence: u32,
    target: Option<LivePose>,
    received: Instant,
    reply: oneshot::Sender<Result<(), CommandError>>,
}

struct Execution {
    link: LinkHandle,
    reservation: Arc<[GenerationTicket]>,
    revision: u64,
    speed: Option<JointSpeed>,
    context: SubmissionContext,
    cancellation: watch::Receiver<bool>,
    cameras: RequiredCameras,
    current: Option<CommandId>,
    finish: CancellationToken,
}

fn ended() -> CommandError {
    CommandError::Refused("Interactive job ended or belongs to another connection.".into())
}

fn refused(detail: &str) -> JobError {
    JobError::ExecutionRefused(super::ExecutionRefusal::Admission(detail.to_string()))
}
impl JobRuntime {
    pub(crate) async fn job_input(
        &self,
        id: String,
        input: JobInput,
        context: SubmissionContext,
    ) -> Result<String, CommandError> {
        self.ensure_connected(&context)
            .map_err(CommandError::SessionRequired)?;
        let WorkAuthority::Client(connection) = context.authority else {
            return Err(ended());
        };
        let key = id.clone();
        let endpoint = self
            .admission
            .decide(move |state| {
                state
                    .interactive
                    .get(&key)
                    .filter(|entry| entry.connection == connection)
                    .cloned()
            })
            .await?
            .ok_or_else(ended)?;
        let (sequence, target) = match input {
            JobInput::Target { sequence, target } => (sequence, Some(target)),
            JobInput::Hold { sequence } => (sequence, None),
            JobInput::Finish => {
                endpoint.finish.cancel();
                return Ok(id);
            }
        };
        let (reply, answer) = oneshot::channel();
        endpoint
            .input
            .try_send(Input {
                sequence,
                target,
                received: Instant::now(),
                reply,
            })
            .map_err(|_| CommandError::Refused("Interactive job busy or ended".into()))?;
        answer.await.map_err(|_| ended())??;
        Ok(id)
    }

    fn reserve_interactive(
        &self,
        control_group: &String,
        revision: u64,
        speed: Option<JointSpeed>,
        generation: &GenerationTicket,
    ) -> Result<(LinkHandle, Arc<[GenerationTicket]>), JobError> {
        let assignment = self.assigned_control_groups()?;
        let control_groups = std::slice::from_ref(control_group);
        let mut revisions = BTreeMap::new();
        executor::validate_execution_groups(&assignment.links, control_groups, &mut revisions)
            .map_err(JobError::ExecutionRefused)?;
        let link = assignment.links[control_group].clone();
        if revisions[control_group] != revision {
            return Err(refused(
                "Control group revision changed. Read the current state before starting an interactive job",
            ));
        }
        let control_mode = self.compilation_targets()?[control_group].control_mode;
        if !control_mode.supports_pose_moves() {
            return Err(refused(
                "This control group does not support pose movements",
            ));
        }
        if control_mode == hebbian_contracts::MotionStrategy::LearnedPolicy && speed.is_some() {
            return Err(refused(
                "Learned controllers choose their own speed. Omit max_joint_speed",
            ));
        }
        if link.current_mode() != Some(ControlGroupMode::Holding) {
            return Err(refused("Enable the control group and wait for it to hold"));
        }
        let reservation =
            executor::reserve_execution(&assignment.authority, std::slice::from_ref(generation))
                .map_err(JobError::ExecutionRefused)?;
        Ok((link, reservation))
    }
    fn register_interactive(
        &self,
        state: &mut super::admission::AdmissionState,
        operation: OperationId,
        control_group: String,
        connection: Option<ConnectionId>,
        capture: Vec<hebbian_contracts::SnapshotName>,
    ) -> (
        JobRun,
        super::execution_registry::ExecutionProgress,
        mpsc::Receiver<Input>,
        CancellationToken,
    ) {
        let id = operation.canonical_string();
        let control_groups = vec![control_group];
        let run = JobRun {
            id,
            control_groups,
            compilation_id: None,
            continuation: None,
            requested_steps: vec![],
            steps: vec![],
            phase: JobRunPhase::Running { step: 0 },
        };
        let progress = state.register_job(operation, run.clone());
        if !capture.is_empty() {
            self.images.start(
                run.id.clone(),
                progress.subscribe(),
                capture,
                self.cameras.get().cloned(),
            );
        }
        let finish = self.stream_cancellation();
        let (input, receiver) = mpsc::channel(1);
        state.interactive.insert(
            run.id.clone(),
            Endpoint {
                connection,
                input,
                finish: finish.clone(),
            },
        );
        (run, progress, receiver, finish)
    }

    pub(super) async fn start_interactive(
        self: &Arc<Self>,
        operation: OperationId,
        request: &SubmitJobRunRequest,
        cancellation: watch::Receiver<bool>,
        history: JobHistory,
        generations: BTreeMap<String, GenerationTicket>,
        context: SubmissionContext,
    ) -> Result<String, JobError> {
        let JobProgram::Interactive {
            control_group,
            max_joint_speed,
        } = &request.program
        else {
            return Err(JobError::IncompatibleCompilation);
        };
        let WorkAuthority::Client(connection) = context.authority.clone() else {
            return Err(refused("Interactive jobs require a client"));
        };
        let revision = *request
            .expected_revisions
            .get(control_group)
            .ok_or_else(|| refused("Observe the current control group revision first"))?;
        let generation = generations
            .get(control_group)
            .cloned()
            .ok_or_else(|| refused("Unknown control group"))?;
        let speed = *max_joint_speed;
        let control_group = control_group.clone();
        let cameras = RequiredCameras::monitor(
            request.required_cameras.clone(),
            self.camera_inventory.get().cloned(),
        )
        .await;
        cameras
            .require(0)
            .map_err(|failure| refused(failure.detail()))?;
        let runtime = Arc::clone(self);
        let capture = request.capture_cameras.clone();
        let authority = Arc::clone(&self.assigned_control_groups()?.authority);
        let admitted = move |state: &mut super::admission::AdmissionState| -> Result<_, JobError> {
            runtime.check_accepting_jobs()?;
            runtime
                .ensure_connected(&context)
                .map_err(JobError::SessionRequired)?;
            if *cancellation.borrow() {
                return Err(JobError::Cancelled);
            }
            let (link, reservation) =
                runtime.reserve_interactive(&control_group, revision, speed, &generation)?;
            let (run, progress, receiver, finish) =
                runtime.register_interactive(state, operation, control_group, connection, capture);
            let execution = Execution {
                link,
                reservation,
                revision,
                speed,
                context,
                finish,
                cancellation,
                cameras,
                current: None,
            };
            Ok((run, progress, execution, receiver))
        };
        let (mut run, progress, mut execution, receiver) =
            self.admission.decide(admitted).await??;
        let runtime = Arc::clone(self);
        let (accepted, initialized) = oneshot::channel();
        tokio::spawn(async move {
            let saved = history.append_run(run.clone()).await.is_ok();
            let _ = accepted.send(saved);
            run.phase = if saved {
                execution.run(&runtime, receiver).await
            } else {
                stopped("Could not save job acceptance")
            };
            if let Err(error) = history.append_run(run.clone()).await {
                tracing::error!(%error,"Cannot persist interactive job outcome");
                run.phase = stopped("Could not save job outcome");
            }
            let _ = runtime
                .admission
                .finalize_run(progress, run, authority, execution.reservation)
                .await;
        });
        if initialized.await != Ok(true) {
            return Err(JobError::HistoryUnavailable);
        }
        Ok(operation.canonical_string())
    }
}

fn stopped(reason: &str) -> JobRunPhase {
    JobRunPhase::Stopped {
        failure: ExecutionFailure::Execution {
            step: 0,
            detail: reason.to_string(),
        },
    }
}

impl Execution {
    async fn dispatch(&self, command: Command) -> Result<CommandId, CommandError> {
        let trace: Option<TraceContext> = self.context.trace.clone();
        let reply = self
            .link
            .submit_command_async(
                command,
                SubmissionAuthority {
                    reservation: Some(&self.reservation),
                    generation: &self.reservation,
                },
                trace,
                Some(self.revision),
            )
            .map_err(|error| CommandError::Refused(error.detail))?;
        let record = reply
            .await
            .map_err(|_| ended())?
            .map_err(|error| CommandError::Refused(error.detail))?;
        Ok(record.command_id)
    }

    async fn brake_and_hold(&self, command_id: CommandId) -> bool {
        timeout(Duration::from_secs(3), async {
            let id = self
                .dispatch(Command::FinishLiveMotion { command_id })
                .await
                .ok()?;
            let record = self.link.await_completion(id).await?;
            if record.outcome() != Some(hebbian_contracts::CommandOutcome::Completed) {
                return None;
            }
            self.link
                .changes()
                .wait_for(|mode| *mode == Some(ControlGroupMode::Holding))
                .await
                .ok()?;
            Some(())
        })
        .await
        .is_ok_and(|result| result.is_some())
    }

    async fn hold(&mut self) -> Result<(), CommandError> {
        if let Some(id) = self.current.take()
            && !self.brake_and_hold(id).await
        {
            return Err(CommandError::Refused(
                "Unable to confirm the control group is holding".into(),
            ));
        }
        Ok(())
    }

    async fn run(
        &mut self,
        runtime: &JobRuntime,
        mut receiver: mpsc::Receiver<Input>,
    ) -> JobRunPhase {
        let result = self.accept_inputs(runtime, &mut receiver).await;
        drop(receiver);
        if let Err(error) = self.hold().await {
            return stopped(&error.to_string());
        }
        if *self.cancellation.borrow() {
            return JobRunPhase::Canceled { step: 0 };
        }
        match result {
            Ok(()) => JobRunPhase::Completed,
            Err(error) => stopped(&error.to_string()),
        }
    }

    async fn accept_inputs(
        &mut self,
        runtime: &JobRuntime,
        inputs: &mut mpsc::Receiver<Input>,
    ) -> Result<(), CommandError> {
        let lifetime = Duration::from_secs_f64(self.link.config().stream_goal_timeout_seconds);
        let mut deadline = Instant::now();
        let mut sequence = 0;
        let mut changes = self.link.changes();
        let mut session = runtime
            .sessions
            .get()
            .map(super::session::RobotSessions::changes);
        let mut heartbeat = tokio::time::interval(Duration::from_millis(100));
        loop {
            self.check_owner(runtime)?;
            let input = tokio::select! {
                biased;
                () = runtime.retired.cancelled() => return Err(ended()),
                _ = self.cancellation.changed() => return Err(ended()),
                () = self.cameras.wait_until_unavailable() => {
                    return Err(CommandError::Refused("Required camera unavailable".into()));
                }
                () = self.finish.cancelled() => {
                    self.check_owner(runtime)?;
                    return Ok(());
                }
                () = tokio::time::sleep_until(deadline), if self.current.is_some() => {
                    self.hold().await?;
                    continue;
                }
                input = inputs.recv() => input.ok_or_else(ended)?,
                _ = changes.changed() => continue,
                _ = async {
                    match &mut session {
                        Some(events) => events.changed().await,
                        None => std::future::pending().await,
                    }
                } => continue,
                _ = heartbeat.tick() => continue,
            };
            if input.sequence <= sequence || input.reply.is_closed() {
                let _ = input
                    .reply
                    .send(Err(CommandError::Refused("Superseded job input".into())));
                continue;
            }
            sequence = input.sequence;
            let until = input.received + lifetime;
            let result = if let Some(target) = input.target {
                let expires = if self.current.is_some() {
                    deadline.min(until)
                } else {
                    until
                };
                self.replace_target(runtime, target, sequence, expires)
                    .await
            } else {
                self.hold().await
            };
            if let Err(error) = result {
                let detail = error.to_string();
                let _ = input.reply.send(Err(error));
                return Err(CommandError::Refused(detail));
            }
            // ROBOT-SAFETY: Begin a controlled hold before the independent motor watchdog fires.
            deadline = input.received + lifetime.mul_f64(0.75);
            input.reply.send(Ok(())).map_err(|_| ended())?;
        }
    }

    fn check_owner(&self, runtime: &JobRuntime) -> Result<(), CommandError> {
        runtime
            .ensure_connected(&self.context)
            .map_err(CommandError::SessionRequired)?;
        if runtime.is_shutting_down()
            || runtime.assignment_invalidated.is_cancelled()
            || *self.cancellation.borrow()
            || !matches!(
                self.link.current_mode(),
                Some(ControlGroupMode::Holding | ControlGroupMode::Moving)
            )
            || !runtime.assignment.get().is_some_and(|assignment| {
                assignment
                    .authority
                    .run_authorized(&self.reservation, &[self.link.gate(Some(self.revision))])
            })
        {
            return Err(ended());
        }
        self.cameras
            .require(0)
            .map_err(|failure| CommandError::Refused(failure.detail().to_owned()))
    }

    async fn replace_target(
        &mut self,
        runtime: &JobRuntime,
        pose: LivePose,
        sequence: u32,
        expires: Instant,
    ) -> Result<(), CommandError> {
        let link = self.link.clone();
        let mut projection = tokio::task::spawn_blocking(move || project(&link, &pose));
        let Ok(projected) = timeout_at(expires, &mut projection).await else {
            projection.abort();
            self.hold().await?;
            // WHY: A running blocking task cannot be aborted. Drain it before
            // starting another projection against the same control group.
            let _ = projection.await;
            return Ok(());
        };
        let target = projected.map_err(|_| ended())??;
        self.check_owner(runtime)?;
        if self.finish.is_cancelled() {
            return Ok(());
        }
        if Instant::now() >= expires {
            return self.hold().await;
        }
        let command = match &self.current {
            Some(id) => Command::UpdateLiveMotion {
                command_id: id.clone(),
                sequence: sequence.into(),
                target,
            },
            None => Command::StartLiveMotion {
                target,
                joint_speed: self.speed,
            },
        };
        // WHY: Keep the command ID even for a late acknowledgement so we can
        // confirm a controlled hold before accepting another target.
        let Ok(result) = timeout(Duration::from_secs(3), self.dispatch(command)).await else {
            let _ = self.link.interrupt(None);
            return Err(ended());
        };
        self.current = Some(result?);
        if Instant::now() >= expires {
            return self.hold().await;
        }
        Ok(())
    }
}
fn project(link: &LinkHandle, target: &LivePose) -> Result<LiveTarget, CommandError> {
    let feedback = step_preparation::fresh_sample(link)
        .map_err(|error| CommandError::Refused(error.detail))?;
    let projection = link
        .project(
            target.position,
            target.orientation,
            &feedback.positions,
            feedback.gripper_angle,
        )
        .map_err(|error| CommandError::Refused(error.detail))?;
    match projection.outcome {
        ProjectionOutcome::Projected {
            pose,
            within_tolerance: true,
            ..
        } => Ok(if link.has_policy() {
            LiveTarget::LearnedPose {
                // INVARIANT: A successful rehearsal can finish inside tolerance without moving.
                position: target.position,
                quaternion: projection
                    .requested
                    .ok_or_else(|| {
                        CommandError::Refused(
                            "Policy projection did not resolve a tool orientation".into(),
                        )
                    })?
                    .quaternion,
            }
        } else {
            LiveTarget::Joints {
                positions: pose.joints,
                gripper_angle: None,
            }
        }),
        ProjectionOutcome::Projected { reason, .. } => {
            Err(CommandError::Refused(reason.unwrap_or_else(|| {
                "Target is outside the reachable workspace".into()
            })))
        }
        ProjectionOutcome::Unavailable { reason } => Err(CommandError::Refused(reason)),
    }
}
