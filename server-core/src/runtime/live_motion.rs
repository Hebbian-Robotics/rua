use std::{collections::BTreeMap, sync::Arc, time::Duration};

use hebbian_contracts::{
    ArmMode, Command, CommandId, ConnectionId, JointSpeed, LiveMotionReceipt, LiveMotionRequest,
    LivePose, LiveTarget, ProjectionOutcome, TraceContext,
};
use hebbian_rua_controller::{
    control_link::{LinkHandle, SubmissionAuthority},
    motion_authority::GenerationTicket,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    CommandError, JobRuntime, SubmissionContext, WorkAuthority, executor, step_preparation,
};

pub(super) type LiveMotions = BTreeMap<String, LiveMotion>;

#[derive(Clone)]
pub(super) struct LiveMotion {
    connection: Option<ConnectionId>,
    input: mpsc::Sender<Input>,
    finished: tokio::sync::watch::Receiver<bool>,
    finish: CancellationToken,
}

struct Input {
    sequence: u32,
    target: LivePose,
    received: Instant,
    reply: oneshot::Sender<Result<(), CommandError>>,
}

struct Execution {
    link: LinkHandle,
    reservation: Arc<[GenerationTicket]>,
    revision: u64,
    speed: Option<JointSpeed>,
    context: SubmissionContext,
    finish: CancellationToken,
}

fn ended() -> CommandError {
    CommandError::Refused("Live motion ended. Release the control before starting again.".into())
}

impl JobRuntime {
    pub(crate) async fn live_motion(
        self: &Arc<Self>,
        request: LiveMotionRequest,
        context: SubmissionContext,
    ) -> Result<LiveMotionReceipt, CommandError> {
        let WorkAuthority::Client(connection) = context.authority.clone() else {
            return Err(ended());
        };
        self.ensure_connected(&context)
            .map_err(CommandError::SessionRequired)?;
        let (motion_id, update) = match request {
            LiveMotionRequest::Open {
                arm,
                server_instance_id,
                expected_revision,
                max_joint_speed,
            } => {
                self.require_server_instance(&server_instance_id)?;
                return self
                    .open_live_motion(arm, expected_revision, max_joint_speed, connection, context)
                    .await;
            }
            LiveMotionRequest::Update {
                motion_id,
                sequence,
                target,
            } => (motion_id, Some((sequence, target))),
            LiveMotionRequest::Finish { motion_id } => (motion_id, None),
        };
        let received = Instant::now();
        let id = motion_id.clone();
        let mut motion = self
            .admission
            .decide(move |state| {
                state
                    .live_motions
                    .get(&id)
                    .filter(|motion| motion.connection == connection)
                    .cloned()
            })
            .await?
            .ok_or_else(ended)?;
        if let Some((sequence, target)) = update {
            let (reply, outcome) = oneshot::channel();
            motion
                .input
                .try_send(Input {
                    sequence,
                    target,
                    received,
                    reply,
                })
                .map_err(|_| CommandError::Refused("Live input busy or ended".into()))?;
            outcome.await.map_err(|_| ended())??;
        } else {
            motion.finish.cancel();
            motion
                .finished
                .wait_for(|released| *released)
                .await
                .map_err(|_| ended())?;
        }
        Ok(LiveMotionReceipt { motion_id })
    }

    async fn open_live_motion(
        self: &Arc<Self>,
        arm: String,
        expected_revision: u64,
        max_joint_speed: Option<JointSpeed>,
        connection: Option<ConnectionId>,
        context: SubmissionContext,
    ) -> Result<LiveMotionReceipt, CommandError> {
        let link = self
            .arms()
            .and_then(|links| links.get(&arm))
            .cloned()
            .ok_or(CommandError::ArmsUnavailable)?;
        let generation = link.submission_generation();
        self.ensure_assignment_ready()
            .await
            .map_err(CommandError::AssignmentUnavailable)?;
        let runtime = Arc::clone(self);
        self.admission
            .decide(move |state| {
                if runtime.is_shutting_down() || runtime.assignment_invalidated.is_cancelled() {
                    return Err(ended());
                }
                runtime
                    .ensure_connected(&context)
                    .map_err(CommandError::SessionRequired)?;
                let assignment = runtime
                    .assignment
                    .get()
                    .ok_or(CommandError::ArmsUnavailable)?;
                let arms = [arm.clone()];
                let mut revisions = BTreeMap::new();
                executor::validate_execution_arms(&assignment.links, &arms, &mut revisions)
                    .map_err(|error| CommandError::Refused(error.to_string()))?;
                if revisions[&arms[0]] != expected_revision {
                    return Err(CommandError::Refused(
                        "Arm revision changed. Read the current state before starting live motion"
                            .into(),
                    ));
                }
                if link.has_policy() && max_joint_speed.is_some() {
                    return Err(CommandError::Refused(
                        "Learned controllers choose their own speed. Omit max_joint_speed".into(),
                    ));
                }
                if link.current_mode() != Some(ArmMode::Holding) {
                    return Err(CommandError::Refused(
                        "Enable the arm and wait for it to hold".into(),
                    ));
                }
                let reservation = executor::reserve_execution(
                    &assignment.authority,
                    &assignment.links,
                    &arms,
                    &[generation],
                )
                .map_err(|error| CommandError::Refused(error.to_string()))?;
                let finish = runtime.stream_cancellation();
                let (completion, finished) = tokio::sync::watch::channel(false);
                let (input, receiver) = mpsc::channel(1);
                let motion_id = Uuid::new_v4().to_string();
                state.live_motions.insert(
                    motion_id.clone(),
                    LiveMotion {
                        connection,
                        finished,
                        input,
                        finish: finish.clone(),
                    },
                );
                let execution = Execution {
                    link,
                    reservation,
                    revision: expected_revision,
                    speed: max_joint_speed,
                    context,
                    finish,
                };
                let id = motion_id.clone();
                tokio::spawn(async move {
                    let settled = execution.run(&runtime, receiver).await;
                    if settled {
                        completion.send_replace(true);
                    }
                    let _ = runtime
                        .admission
                        .decide(move |state| {
                            state.live_motions.remove(&id);
                        })
                        .await;
                });
                Ok(LiveMotionReceipt { motion_id })
            })
            .await?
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
                .wait_for(|mode| *mode == Some(ArmMode::Holding))
                .await
                .ok()?;
            Some(())
        })
        .await
        .is_ok_and(|result| result.is_some())
    }

    async fn run(self, runtime: &JobRuntime, mut inputs: mpsc::Receiver<Input>) -> bool {
        let lifetime = Duration::from_secs_f64(self.link.config().stream_goal_timeout_seconds);
        let mut deadline = Instant::now() + lifetime;
        let mut current: Option<CommandId> = None;
        let mut last_sequence = 0;
        let mut dispatch_uncertain = false;
        let disconnected = async {
            if let Some(sessions) = runtime.sessions.get() {
                let mut changes = sessions.changes();
                while runtime.ensure_connected(&self.context).is_ok() && changes.changed().await {}
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(disconnected);
        loop {
            let input = tokio::select! {
                biased;
                () = self.finish.cancelled() => break,
                () = runtime.retired.cancelled() => break,
                () = &mut disconnected => break,
                () = tokio::time::sleep_until(deadline) => break,
                Some(input) = inputs.recv() => input,
            };
            if input.sequence <= last_sequence || input.reply.is_closed() {
                let _ = input
                    .reply
                    .send(Err(CommandError::Refused("Superseded live target".into())));
                continue;
            }
            last_sequence = input.sequence;
            let link = self.link.clone();
            let projected = tokio::task::spawn_blocking(move || project(&link, &input.target));
            let valid_until = input.received + lifetime;
            let target = tokio::select! {
                biased;
                () = self.finish.cancelled() => break,
                () = runtime.retired.cancelled() => break,
                () = &mut disconnected => break,
                result = timeout_at(deadline.min(valid_until), projected) => match result {
                    Ok(Ok(Ok(target))) => target,
                    Ok(Ok(Err(error))) => {
                        let _ = input.reply.send(Err(error));
                        break;
                    }
                    _ => break,
                },
            };
            if runtime.is_shutting_down()
                || runtime.ensure_connected(&self.context).is_err()
                || input.reply.is_closed()
                || self.finish.is_cancelled()
                || Instant::now() >= deadline.min(valid_until)
            {
                break;
            }
            let command = match &current {
                Some(id) => Command::UpdateLiveMotion {
                    command_id: id.clone(),
                    sequence: u64::from(input.sequence),
                    target,
                },
                None => Command::StartLiveMotion {
                    target,
                    joint_speed: self.speed,
                },
            };
            match timeout_at(valid_until, self.dispatch(command)).await {
                Ok(Ok(id)) => {
                    current = Some(id);
                    deadline = valid_until;
                    if input.reply.send(Ok(())).is_err() {
                        break;
                    }
                }
                Ok(Err(error)) => {
                    let _ = input.reply.send(Err(error));
                    break;
                }
                Err(_) => {
                    // ROBOT-SAFETY: A lost first acknowledgement leaves no command ID to finish.
                    // Fence the pending write before letting another owner in.
                    dispatch_uncertain = true;
                    let _ = self.link.interrupt(None);
                    break;
                }
            }
        }
        // INVARIANT: Hold the same reservation through braking. A job may start as
        // soon as finish returns, even if a previous holding sample is still cached.
        let settled = if dispatch_uncertain {
            false
        } else if let Some(command_id) = current {
            self.brake_and_hold(command_id).await
        } else {
            true
        };
        if let Some(assignment) = runtime.assignment.get() {
            assignment.authority.release_run(&self.reservation);
        }
        settled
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
