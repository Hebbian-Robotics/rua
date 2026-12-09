use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::action_step::PreparedArmAction;
use crate::control_link::LinkHandle;
use crate::lease::{ArmGate, GenerationTicket};
use hebbian_contracts::{
    ArmMode, ArmRecord, CommandOutcome, CommandRecord, CompiledArmCommand, ExecutionFailure, Job,
    JobContinuation, JobRun, JobRunPhase, RejectionReason,
};
use tokio::sync::{oneshot, watch};
use tokio::time::{Duration, Instant, sleep_until};

use super::commands::ActionPreparationError;
use super::compiled_jobs::RetainedJobArtifact;
use super::executions::{ActiveExecution, ExecutionProgress, ExecutionRefusal, ExecutionRegistry};
use super::job_history::JobHistory;
use crate::compiler::{CompiledStep, requested_joints};

struct JobExecution {
    first_step: usize,
    artifact: Arc<RetainedJobArtifact>,
    expected_revisions: BTreeMap<String, u64>,
}

fn prepare_step(
    links: &BTreeMap<String, LinkHandle>,
    commands: &CompiledStep,
    source_step: usize,
) -> Result<Vec<PreparedArmAction>, ExecutionFailure> {
    let mut actions = Vec::new();
    for (arm, commands) in commands {
        let link = links
            .get(arm)
            .ok_or_else(|| ExecutionFailure::Preparation {
                step: source_step,
                arm: arm.clone(),
                reason: RejectionReason::InvalidTarget,
                detail: format!("No arm named {arm}"),
                stop_required_waypoint_indices: None,
            })?;
        let action = super::commands::prepare_compiled_action(link, arm, &commands.action)
            .map_err(|error| {
                let (reason, detail, stop_required_waypoint_indices) = match error {
                    ActionPreparationError::Rejected(rejection) => {
                        (rejection.reason, rejection.detail, None)
                    }
                    ActionPreparationError::StopRequired(stops) => (
                        RejectionReason::InvalidTarget,
                        stops.to_string(),
                        Some(stops.indices),
                    ),
                };
                ExecutionFailure::Preparation {
                    step: source_step,
                    arm: arm.clone(),
                    reason,
                    detail,
                    stop_required_waypoint_indices,
                }
            })?;
        actions.push(action);
    }
    Ok(actions)
}

struct PreparationSource {
    artifact: Arc<RetainedJobArtifact>,
    job_run_id: String,
    step: usize,
}

struct ExecutionAdmission {
    trace_context: Option<hebbian_contracts::TraceContext>,
    history: Option<JobHistory>,
    owner: super::admission::AdmissionOwner,
    links: BTreeMap<String, LinkHandle>,
    token: String,
    gates: Vec<ArmGate>,
    generation: Vec<GenerationTicket>,
}

// INVARIANT: Plan all commands before crossing the single atomic controller admission boundary.
async fn submit_step(
    admission: Arc<ExecutionAdmission>,
    source: PreparationSource,
    cancellation: watch::Receiver<bool>,
) -> Result<Vec<ArmRecord>, ExecutionFailure> {
    let source_step = source.step;
    if let Some((arm, operation)) =
        source.artifact.compilation.compiled.steps[source_step].first_key_value()
        && let CompiledArmCommand::JointStream {
            joints,
            gripper_opening,
            max_joint_speed,
        } = &operation.action
    {
        let link = &admission.links[arm];
        let command = super::commands::joint_stream(
            link,
            arm,
            joints.clone(),
            *gripper_opening,
            super::commands::StreamAdmission::Start {
                max_joint_speed: *max_joint_speed,
            },
        )
        .map_err(|error| ExecutionFailure::Preparation {
            step: source_step,
            arm: arm.clone(),
            reason: error.reason,
            detail: error.detail,
            stop_required_waypoint_indices: None,
        })?;
        let arm = arm.clone();
        return admit_stream_step(admission, source_step, arm, command, cancellation).await;
    }
    let (actions, source, preparation_seconds) = tokio::task::spawn_blocking({
        let admission = Arc::clone(&admission);
        move || {
            let commands = &source.artifact.compilation.compiled.steps[source_step];
            let preparation_started = source
                .artifact
                .directory()
                .map(|_| std::time::Instant::now());
            let actions = prepare_step(&admission.links, commands, source_step)?;
            let preparation_seconds =
                preparation_started.map(|started| started.elapsed().as_secs_f64());
            if preparation_seconds.is_some() {
                let source_operations = commands
                    .iter()
                    .map(|(arm, operation)| (arm.as_str(), operation.source_operation_id.as_str()))
                    .collect();
                if let Err(error) = source.artifact.record_prepared_step(
                    &source.job_run_id,
                    source.step,
                    &source_operations,
                    &actions,
                ) {
                    tracing::error!(%error, "Cannot serialize prepared step");
                }
            }
            Ok((actions, source, preparation_seconds))
        }
    })
    .await
    .map_err(|error| ExecutionFailure::AdmissionUnknown {
        step: source_step,
        detail: format!("Preparation worker failed: {error}"),
    })??;
    let admission_started = preparation_seconds.map(|seconds| (seconds, std::time::Instant::now()));
    let result = admit_prepared_step(admission, source_step, actions, cancellation).await;
    if let Some((preparation_seconds, admission_started)) = admission_started
        && let Err(error) = source.artifact.record_step_timing(
            &source.job_run_id,
            source_step,
            preparation_seconds,
            admission_started.elapsed().as_secs_f64(),
        )
    {
        tracing::error!(%error, "Cannot serialize step timing");
    }
    result
}

async fn admit_stream_step(
    admission: Arc<ExecutionAdmission>,
    step: usize,
    arm: String,
    command: hebbian_contracts::Command,
    cancellation: watch::Receiver<bool>,
) -> Result<Vec<ArmRecord>, ExecutionFailure> {
    let admission_failure = move |error: crate::arm::Rejection| ExecutionFailure::Admission {
        step,
        reason: error.reason,
        detail: error.detail,
    };
    let owner = admission.owner.clone();
    let reply_arm = arm.clone();
    let reply = owner
        .decide(move |state| {
            let cancelled = cancellation.borrow();
            if *cancelled {
                return Err(ExecutionFailure::Cancellation {
                    step,
                    detail: "Job run cancelled".into(),
                });
            }
            admission.links[&arm]
                .submit_command_async(
                    command,
                    crate::control_link::SubmissionAuthority {
                        claim: crate::lease::MotionClaim::Token(&admission.token),
                        generation: &admission.generation,
                        clock: state.clock,
                    },
                    admission.trace_context.clone(),
                    admission.gates[0].expected_revision,
                )
                .map_err(admission_failure)
        })
        .await
        .map_err(|_| admission_lost(step))??;
    let record = reply
        .await
        .map_err(|_| ExecutionFailure::AdmissionUnknown {
            step,
            detail: "Controller stream admission reply was lost; the step may have acted".into(),
        })?
        .map_err(admission_failure)?;
    let record = ArmRecord {
        arm: reply_arm,
        record,
    };
    Ok(vec![record])
}

async fn admit_prepared_step(
    admission: Arc<ExecutionAdmission>,
    source_step: usize,
    actions: Vec<PreparedArmAction>,
    cancellation: watch::Receiver<bool>,
) -> Result<Vec<ArmRecord>, ExecutionFailure> {
    let first = actions
        .first()
        .and_then(|action| admission.links.get(action.arm()))
        .ok_or_else(|| ExecutionFailure::Runtime {
            step: source_step,
            detail: "A prepared step needs an arm".into(),
        })?;
    for action in &actions {
        let link = admission
            .links
            .get(action.arm())
            .ok_or_else(|| ExecutionFailure::Runtime {
                step: source_step,
                detail: format!("No arm named {}", action.arm()),
            })?;
        first
            .require_controller_group([link.controller_group()])
            .map_err(|error| ExecutionFailure::Admission {
                step: source_step,
                reason: error.reason,
                detail: error.detail,
            })?;
    }
    let first = first.clone();
    let owner = admission.owner.clone();
    let reply = owner
        .decide(move |state| {
            first
                .action_step_async(
                    actions,
                    crate::control_link::SubmissionAuthority {
                        claim: crate::lease::MotionClaim::Token(&admission.token),
                        generation: &admission.generation,
                        clock: state.clock,
                    },
                    &admission.gates,
                    admission.trace_context.clone(),
                    &cancellation,
                )
                .map_err(|error| ExecutionFailure::Admission {
                    step: source_step,
                    reason: error.reason,
                    detail: error.detail,
                })
        })
        .await
        .map_err(|_| admission_lost(source_step))??;
    reply
        .await
        .map_err(|_| ExecutionFailure::AdmissionUnknown {
            step: source_step,
            detail: "Controller admission reply was lost; the step may have acted".into(),
        })?
        .map_err(|error| ExecutionFailure::Admission {
            step: source_step,
            reason: error.reason,
            detail: error.detail,
        })
}

async fn execute_job(
    admission: Arc<ExecutionAdmission>,
    execution: JobExecution,
    progress: &ExecutionProgress,
    cancellation: watch::Receiver<bool>,
    mut first_admission: Option<oneshot::Sender<()>>,
) {
    let JobExecution {
        first_step,
        artifact,
        expected_revisions,
    } = execution;
    let links = &admission.links;
    let (notifications, updates) = watch::channel(());
    let mut watchers = tokio::task::JoinSet::new();
    for arm in expected_revisions.keys() {
        let mut changes = links[arm].changes();
        let notifications = notifications.clone();
        watchers.spawn(async move {
            while changes.changed().await.is_ok() {
                if notifications.send(()).is_err() {
                    break;
                }
            }
        });
    }
    let steps = &artifact.compilation.compiled.steps;
    let execution_updates = progress.subscribe();
    let (job_run_id, arms) = {
        let record = execution_updates.borrow();
        (record.id.clone(), record.arms.clone())
    };
    let lease_link = &links[&arms[0]];
    let mut wait = ExecutionWait {
        admission: &admission,
        authority_changes: lease_link.authority_changes(),
        cancellation,
        updates,
    };
    artifact.persist_execution_updates(execution_updates);
    let mut interrupted_records = Vec::new();
    let result = async {
        persist_initial_job(&admission, progress, first_step).await?;
        let step_count = steps.len();
        for (source_step, commands) in steps.iter().enumerate().skip(first_step) {
            wait.check_cancellation(source_step)?;
            let records = submit_step(
                Arc::clone(&admission),
                PreparationSource {
                    artifact: Arc::clone(&artifact),
                    job_run_id: job_run_id.clone(),
                    step: source_step,
                },
                wait.cancellation.clone(),
            )
            .await
            .map_err(|failure| wait.submission_failure(failure, source_step))?;
            if let Some(ready) = first_admission.take() {
                publish_first_admission(&admission.owner, &job_run_id, &records, ready)
                    .await
                    .map_err(|_| admission_lost(source_step))?;
            }
            let records = match wait.for_step(records, source_step).await {
                Ok(records) => records,
                Err((detail, records)) => {
                    interrupted_records = records;
                    return Err(detail);
                }
            };
            let step_admission = Arc::clone(&admission);
            let cancellation = wait.cancellation.clone();
            let commands = commands.clone();
            let advance = update_execution(&admission, progress, move || {
                let authority = execution_authority(&step_admission, &cancellation);
                ExecutionUpdate::StepFinished {
                    step: source_step,
                    records,
                    step_count,
                    commands,
                    authority,
                }
            })
            .await
            .map_err(|_| admission_lost(source_step))??;
            if advance == StepAdvance::End {
                break;
            }
            wait.for_holding(&arms, source_step).await?;
        }
        Ok::<(), ExecutionFailure>(())
    }
    .await;
    if let Err(failure) = result {
        stop_job_motion(&admission, &arms).await;
        refresh_pending_records(&admission, &mut interrupted_records).await;
        let _ = update_execution(&admission, progress, move || ExecutionUpdate::Stopped {
            failure,
            interrupted_records,
        })
        .await;
    }
}

async fn publish_first_admission(
    owner: &super::admission::AdmissionOwner,
    job_run_id: &str,
    records: &[ArmRecord],
    ready: oneshot::Sender<()>,
) -> Result<(), super::admission::AdmissionClosed> {
    let id = super::submissions::OperationId::parse(job_run_id);
    let admitted_records = records.to_vec();
    owner
        .decide(move |state| {
            if let Some(id) = id {
                state.operations.track_job_admission(id, admitted_records);
            }
            let _ = ready.send(());
        })
        .await
}

fn admission_lost(step: usize) -> ExecutionFailure {
    ExecutionFailure::AdmissionUnknown {
        step,
        detail: "Server admission became unavailable".into(),
    }
}

enum ExecutionUpdate {
    StepFinished {
        step: usize,
        records: Vec<ArmRecord>,
        step_count: usize,
        commands: CompiledStep,
        authority: ExecutionAuthority,
    },
    Stopped {
        failure: ExecutionFailure,
        interrupted_records: Vec<ArmRecord>,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum StepAdvance {
    Continue,
    End,
}

impl ExecutionUpdate {
    fn apply(self, record: &mut JobRun) -> Result<StepAdvance, ExecutionFailure> {
        match self {
            Self::StepFinished {
                step,
                records,
                step_count,
                commands,
                authority,
            } => {
                if let Err(failure) = authority.require(step) {
                    record.steps.push(records);
                    return Err(failure);
                }
                Ok(finish_step(record, records, step_count, &commands))
            }
            Self::Stopped {
                failure,
                interrupted_records,
            } => {
                if !interrupted_records.is_empty() {
                    record.steps.push(interrupted_records);
                }
                record.phase = JobRunPhase::Stopped { failure };
                Ok(StepAdvance::End)
            }
        }
    }
}

async fn persist_initial_job(
    admission: &ExecutionAdmission,
    progress: &ExecutionProgress,
    step: usize,
) -> Result<(), ExecutionFailure> {
    if let Some(history) = &admission.history {
        let run = progress.subscribe().borrow().clone();
        history.append_run(run).await.map_err(|error| {
            tracing::error!(%error, "Cannot persist initial job state");
            ExecutionFailure::Runtime {
                step,
                detail: "Job history is unavailable".into(),
            }
        })?;
    }
    Ok(())
}

async fn update_execution(
    admission: &ExecutionAdmission,
    progress: &ExecutionProgress,
    observe: impl FnOnce() -> ExecutionUpdate + Send + 'static,
) -> Result<Result<StepAdvance, ExecutionFailure>, super::admission::AdmissionClosed> {
    let mut snapshot = progress.subscribe().borrow().clone();
    let (result, mut snapshot, finished_step) = admission
        .owner
        .decide(move |state| {
            let update = observe();
            let finished_step = match &update {
                ExecutionUpdate::StepFinished { step, .. } => Some(*step),
                ExecutionUpdate::Stopped { .. } => None,
            };
            let result = update.apply(&mut snapshot);
            if let Some(id) = super::submissions::OperationId::parse(&snapshot.id) {
                state.operations.clear_job_admission(id);
            }
            (result, snapshot, finished_step)
        })
        .await?;
    if let Some(history) = &admission.history
        && let Err(error) = history.append_run(snapshot.clone()).await
    {
        tracing::error!(%error, "Cannot persist job state");
        if let Some(step) = finished_step {
            // INVARIANT: Keep the finished command records for the stopped
            // outcome, and leave the run active until its arms settle.
            snapshot.phase = JobRunPhase::Running { step };
            progress.update(|record| *record = snapshot);
            return Ok(Err(ExecutionFailure::Runtime {
                step,
                detail: "Job history is unavailable".into(),
            }));
        }
    }
    let progress = progress.clone();
    admission
        .owner
        .decide(move |state| {
            progress.update(|record| *record = snapshot.clone());
            state.publish_execution(snapshot);
        })
        .await?;
    Ok(result)
}

async fn stop_job_motion(admission: &ExecutionAdmission, arms: &[String]) {
    // INVARIANT: Keep these arms reserved while their stops settle.
    let mut settling_arms = tokio::task::JoinSet::new();
    for (arm, generation) in arms.iter().zip(&admission.generation) {
        let link = admission.links[arm].clone();
        if let Some(reply) = link.stop_execution(&admission.token, generation) {
            settling_arms.spawn(async move {
                if matches!(reply.await, Ok(Ok(_))) {
                    link.wait_for_execution_stop().await;
                }
            });
        }
    }
    settling_arms.join_all().await;
}

fn check_execution_cancellation(
    cancellation: &watch::Receiver<bool>,
    source_step: usize,
) -> Result<(), ExecutionFailure> {
    if *cancellation.borrow() {
        return Err(cancelled_execution(source_step));
    }
    Ok(())
}

fn cancelled_execution(step: usize) -> ExecutionFailure {
    ExecutionFailure::Cancellation {
        step,
        detail: "Job run canceled".into(),
    }
}

struct ExecutionWait<'a> {
    admission: &'a ExecutionAdmission,
    authority_changes: watch::Receiver<()>,
    cancellation: watch::Receiver<bool>,
    updates: watch::Receiver<()>,
}

impl ExecutionWait<'_> {
    fn submission_failure(
        &self,
        failure: ExecutionFailure,
        source_step: usize,
    ) -> ExecutionFailure {
        match failure {
            ExecutionFailure::AdmissionUnknown { .. } => failure,
            ExecutionFailure::Preparation { .. }
            | ExecutionFailure::Admission { .. }
            | ExecutionFailure::Execution { .. }
            | ExecutionFailure::Cancellation { .. }
            | ExecutionFailure::Authority { .. }
            | ExecutionFailure::Runtime { .. } => self
                .check_cancellation(source_step)
                .err()
                .unwrap_or(failure),
        }
    }
    fn check_cancellation(&self, source_step: usize) -> Result<(), ExecutionFailure> {
        check_execution_cancellation(&self.cancellation, source_step)
    }

    async fn for_change(&mut self, source_step: usize) -> Result<(), ExecutionFailure> {
        tokio::select! {
            result = self.cancellation.changed() => result,
            result = self.authority_changes.changed() => result,
            result = self.updates.changed() => result,
        }
        .map_err(|_| ExecutionFailure::Runtime {
            step: source_step,
            detail: "Execution update channel closed".into(),
        })
    }

    async fn for_holding(
        &mut self,
        arms: &[String],
        source_step: usize,
    ) -> Result<(), ExecutionFailure> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let authority = execution_authority(self.admission, &self.cancellation);
            let settled = arms
                .iter()
                .all(|arm| self.admission.links[arm].current_mode() == Some(ArmMode::Holding));
            match holding_status(source_step, authority, settled, Instant::now(), deadline)? {
                WaitDecision::Ready => return Ok(()),
                WaitDecision::Pending => {}
            }
            tokio::select! {
                () = sleep_until(deadline) => {}
                result = self.for_change(source_step) => result?,
            }
        }
    }

    async fn for_step(
        &mut self,
        mut records: Vec<ArmRecord>,
        source_step: usize,
    ) -> Result<Vec<ArmRecord>, (ExecutionFailure, Vec<ArmRecord>)> {
        loop {
            refresh_pending_records(self.admission, &mut records).await;
            let authority = execution_authority(self.admission, &self.cancellation);
            match step_status(source_step, authority, &records) {
                Ok(WaitDecision::Ready) => return Ok(records),
                Ok(WaitDecision::Pending) => {}
                Err(failure) => return Err((failure, records)),
            }
            if let Ok(Err(failure)) =
                tokio::time::timeout(Duration::from_secs(1), self.for_change(source_step)).await
            {
                return Err((failure, records));
            }
        }
    }
}

async fn refresh_pending_records(admission: &ExecutionAdmission, records: &mut [ArmRecord]) {
    for record in records {
        if record.record.is_pending()
            && let Some(updated) = admission.links[&record.arm]
                .find_record(record.record.command_id.clone())
                .await
        {
            record.record = updated;
        }
    }
}

fn execution_authority(
    admission: &ExecutionAdmission,
    cancellation: &watch::Receiver<bool>,
) -> ExecutionAuthority {
    if *cancellation.borrow() {
        ExecutionAuthority::Cancelled
    } else if admission
        .links
        .values()
        .next()
        .is_some_and(|link| link.execution_authorized(&admission.token, &admission.gates))
    {
        ExecutionAuthority::Current
    } else {
        ExecutionAuthority::Lost
    }
}

#[derive(Clone, Copy)]
enum ExecutionAuthority {
    Current,
    Cancelled,
    Lost,
}

impl ExecutionAuthority {
    fn require(self, step: usize) -> Result<(), ExecutionFailure> {
        match self {
            Self::Current => Ok(()),
            Self::Cancelled => Err(cancelled_execution(step)),
            Self::Lost => Err(ExecutionFailure::Authority {
                step,
                detail: "The lease or an arm's interlock revision changed during execution".into(),
            }),
        }
    }
}

enum WaitDecision {
    Pending,
    Ready,
}

fn holding_status(
    step: usize,
    authority: ExecutionAuthority,
    settled: bool,
    now: Instant,
    deadline: Instant,
) -> Result<WaitDecision, ExecutionFailure> {
    authority.require(step)?;
    if settled {
        Ok(WaitDecision::Ready)
    } else if now >= deadline {
        Err(ExecutionFailure::Execution {
            step,
            detail: "Arms did not report holding after the step".into(),
        })
    } else {
        Ok(WaitDecision::Pending)
    }
}

fn step_status(
    step: usize,
    authority: ExecutionAuthority,
    records: &[ArmRecord],
) -> Result<WaitDecision, ExecutionFailure> {
    authority.require(step)?;
    if records.is_empty() {
        return Err(ExecutionFailure::AdmissionUnknown {
            step,
            detail: "Controller admitted the step without command records".into(),
        });
    }
    if let Some(failed) = records
        .iter()
        .find(|record| !record.record.is_pending() && !command_allows_next_step(&record.record))
    {
        let detail = if failed.record.was_limited() {
            "A motion was limited before reaching the requested target; see the step result for details".to_owned()
        } else if let Some(reason) = failed.record.detail().filter(|detail| !detail.is_empty()) {
            format!("{} ({}): {reason}", failed.arm, failed.record.label)
        } else {
            "A command in the step did not reach its requested target".to_owned()
        };
        return Err(ExecutionFailure::Execution { step, detail });
    }
    if records.iter().all(|record| !record.record.is_pending()) {
        Ok(WaitDecision::Ready)
    } else {
        Ok(WaitDecision::Pending)
    }
}

// CONSTRAINT: Gripper contact completes a step because gripping an object is an intended success.
#[must_use]
pub fn command_allows_next_step(record: &CommandRecord) -> bool {
    record.outcome() == Some(CommandOutcome::Completed) && !record.was_limited()
}

// INVARIANT: Advance only after every command in the active step has finished.
// Returns whether another step should be submitted.
fn finish_step(
    job_run: &mut JobRun,
    records: Vec<ArmRecord>,
    step_count: usize,
    commands: &CompiledStep,
) -> StepAdvance {
    let JobRunPhase::Running { step } = job_run.phase else {
        return StepAdvance::End;
    };
    if records.is_empty() || records.iter().any(|record| record.record.is_pending()) {
        return StepAdvance::End;
    }
    let limited_joints = records.iter().any(|record| {
        commands
            .get(&record.arm)
            .and_then(|operation| requested_joints(&operation.action))
            .is_some_and(|requested| {
                record.record.destination_joints().is_some_and(|target| {
                    target.len() != requested.len()
                        || target
                            .iter()
                            .zip(requested)
                            .any(|(actual, requested)| (actual - requested).abs() > 1e-9)
                })
            })
    });
    let success = !limited_joints
        && records
            .iter()
            .all(|record| command_allows_next_step(&record.record));
    job_run.steps.push(records);
    if !success {
        job_run.phase = JobRunPhase::Stopped {
            failure: ExecutionFailure::Execution {
                step,
                detail: if limited_joints {
                    "Joint target was limited before the requested position".into()
                } else {
                    format!("Step {} did not reach its requested target", step + 1)
                },
            },
        };
        return StepAdvance::End;
    }
    if step + 1 >= step_count {
        job_run.phase = JobRunPhase::Completed;
        return StepAdvance::End;
    }
    job_run.phase = JobRunPhase::Running { step: step + 1 };
    StepAdvance::Continue
}

pub(super) struct JobStart {
    pub operation_id: super::submissions::OperationId,
    pub token: String,
    pub cancellation: watch::Sender<bool>,
    pub artifact: Arc<RetainedJobArtifact>,
    pub expected_revisions: BTreeMap<String, u64>,
    pub continuation: Option<hebbian_contracts::JobContinuation>,
    pub await_first_admission: bool,
    pub history: Option<JobHistory>,
    pub trace_context: Option<hebbian_contracts::TraceContext>,
}

pub(super) struct StartedJob {
    pub progress: ExecutionProgress,
    pub first_admission: Option<oneshot::Receiver<()>>,
}

pub(super) fn run_compiled_job(
    owner: super::admission::AdmissionOwner,
    executions: &mut ExecutionRegistry,
    links: &BTreeMap<String, LinkHandle>,
    start: JobStart,
) -> Result<StartedJob, ExecutionRefusal> {
    let JobStart {
        operation_id,
        token,
        cancellation,
        artifact,
        expected_revisions,
        continuation,
        await_first_admission,
        history,
        trace_context,
    } = start;
    let id = operation_id.canonical_string();
    let first_step = if let Some(continuation) = &continuation {
        let prior = executions
            .lookup(&continuation.prior_job_run_id)
            .ok_or(ExecutionRefusal::PriorUnknown)?;
        check_continuation(&prior, &artifact.compilation.source, continuation.next_step)?;
        continuation.next_step
    } else {
        0
    };
    let mut execution = JobExecution {
        first_step,
        artifact,
        expected_revisions,
    };
    let compiled = &execution.artifact.compilation.compiled;
    let arms = if first_step > 0 {
        compiled.steps[first_step..]
            .iter()
            .flat_map(|step| step.keys().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    } else {
        compiled.arms.clone()
    };
    for arm in &arms {
        let link = links
            .get(arm)
            .ok_or_else(|| ExecutionRefusal::UnknownArm(arm.clone()))?;
        let (interlocks, revision) = link.interlocks();
        if let Some(interlock) = interlocks.first() {
            return Err(ExecutionRefusal::Interlocked(interlock.clone()));
        }
        execution
            .expected_revisions
            .entry(arm.clone())
            .or_insert(revision);
    }
    execution
        .expected_revisions
        .retain(|arm, _| arms.contains(arm));
    let record = JobRun {
        id,
        compilation_id: execution.artifact.compilation.compilation_id.clone(),
        arms: arms.clone(),
        requested_steps: execution.artifact.compilation.source.steps.clone(),
        phase: JobRunPhase::Running { step: first_step },
        continuation,
        steps: vec![],
    };
    let cancellation_receiver = cancellation.subscribe();
    let active = ActiveExecution::new(record, token.clone(), cancellation);
    let progress = active.progress();
    let generation = links[&arms[0]]
        .with_lease(&token, || {
            executions.install(active)?;
            Ok::<_, ExecutionRefusal>(
                arms.iter()
                    .map(|arm| links[arm].fence_prior_submissions())
                    .collect(),
            )
        })
        .ok_or(ExecutionRefusal::LeaseLost)??;
    let admission = Arc::new(ExecutionAdmission {
        history,
        trace_context,
        owner,
        links: links.clone(),
        token,
        gates: execution
            .expected_revisions
            .iter()
            .map(|(arm, revision)| links[arm].gate(Some(*revision)))
            .collect(),
        generation,
    });
    Ok(spawn_job(
        admission,
        execution,
        progress,
        cancellation_receiver,
        await_first_admission,
    ))
}

fn spawn_job(
    admission: Arc<ExecutionAdmission>,
    execution: JobExecution,
    progress: ExecutionProgress,
    cancellation: watch::Receiver<bool>,
    await_first_admission: bool,
) -> StartedJob {
    let (first_admission_sender, first_admission) = if await_first_admission
        || execution.artifact.compilation.compiled.steps[execution.first_step]
            .values()
            .any(|operation| matches!(operation.action, CompiledArmCommand::JointStream { .. }))
    {
        let (sender, receiver) = oneshot::channel();
        (Some(sender), Some(receiver))
    } else {
        (None, None)
    };
    tokio::spawn({
        let progress = progress.clone();
        async move {
            execute_job(
                admission,
                execution,
                &progress,
                cancellation,
                first_admission_sender,
            )
            .await;
        }
    });
    StartedJob {
        progress,
        first_admission,
    }
}

fn check_continuation(
    prior: &JobRun,
    revised: &Job,
    next_step: usize,
) -> Result<(), ExecutionRefusal> {
    if next_step < first_unattempted_step(prior)? {
        return Err(ExecutionRefusal::StepAlreadyAttempted);
    }
    if next_step >= revised.steps.len() {
        return Err(ExecutionRefusal::NoRemainingStep);
    }
    if next_step > prior.requested_steps.len()
        || revised.steps[..next_step] != prior.requested_steps[..next_step]
    {
        return Err(ExecutionRefusal::PrefixChanged);
    }
    Ok(())
}

pub(super) fn revise_remaining_steps(
    prior: JobRun,
    remaining: Job,
) -> Result<(Job, JobContinuation), ExecutionRefusal> {
    let next_step = first_unattempted_step(&prior)?;
    if remaining.steps.is_empty() {
        return Err(ExecutionRefusal::NoRemainingStep);
    }
    let mut steps = prior.requested_steps;
    steps.truncate(next_step);
    steps.extend(remaining.steps);
    Ok((
        Job {
            steps,
            expected_revisions: remaining.expected_revisions,
        },
        JobContinuation {
            prior_job_run_id: prior.id,
            next_step,
        },
    ))
}

fn first_unattempted_step(prior: &JobRun) -> Result<usize, ExecutionRefusal> {
    let prior_start = prior
        .continuation
        .as_ref()
        .map_or(0, |continuation| continuation.next_step);
    let recorded = prior_start + prior.steps.len();
    match &prior.phase {
        JobRunPhase::Running { .. } => Err(ExecutionRefusal::PriorRunning),
        JobRunPhase::Stopped {
            failure: ExecutionFailure::AdmissionUnknown { step, .. },
        } => Ok(recorded.max(step + 1)),
        JobRunPhase::Completed | JobRunPhase::Stopped { .. } => Ok(recorded),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_execution(record: JobRun, owner: String) -> (ActiveExecution, watch::Receiver<bool>) {
        let (cancellation, receiver) = watch::channel(false);
        (ActiveExecution::new(record, owner, cancellation), receiver)
    }

    use crate::action_step::PreparedGripper;
    use hebbian_contracts::{
        CommandCompletion, CommandPhase, CommandPose, KnownCommandOutcome, RecordedCommand,
    };

    fn admission_for_one_arm(handle: &LinkHandle) -> Arc<ExecutionAdmission> {
        let grant = handle
            .acquire_lease(
                hebbian_contracts::LeaseRequest {
                    holder: hebbian_contracts::LeaseHolder::Agent,
                    label: "job".into(),
                    required_cameras: vec![],
                    on_interruption: hebbian_contracts::OnInterruption::WaitForApproval,
                },
                crate::lease::AcquireMode::WaitOrFail,
            )
            .unwrap();
        Arc::new(ExecutionAdmission {
            history: None,
            trace_context: None,
            owner: super::super::admission::AdmissionOwner::start(
                &tokio::runtime::Handle::current(),
                Arc::new(super::super::events::EventJournal::default()),
            ),
            links: BTreeMap::from([("arm".into(), handle.clone())]),
            token: grant.lease_token,
            gates: vec![handle.gate(Some(0))],
            generation: vec![handle.submission_generation()],
        })
    }

    #[tokio::test]
    async fn losing_the_lease_wakes_a_step_waiting_for_holding() {
        let config = crate::config::ControllerConfig::parse(include_str!(
            "../../tests/support/two_joint_config.json"
        ))
        .unwrap();
        let lease = Arc::new(crate::lease::Lease::new(crate::lease::LEASE));
        let (link, _endpoint) =
            crate::control_link::Link::new(&config, Arc::clone(&lease)).unwrap();
        let handle = link.handle();
        let grant = handle
            .acquire_lease(
                hebbian_contracts::LeaseRequest {
                    holder: hebbian_contracts::LeaseHolder::Agent,
                    label: "job".into(),
                    required_cameras: vec![],
                    on_interruption: hebbian_contracts::OnInterruption::WaitForApproval,
                },
                crate::lease::AcquireMode::WaitOrFail,
            )
            .unwrap();
        let arms = vec!["arm".into()];
        let admission = ExecutionAdmission {
            history: None,
            trace_context: None,
            owner: super::super::admission::AdmissionOwner::start(
                &tokio::runtime::Handle::current(),
                Arc::new(super::super::events::EventJournal::default()),
            ),
            links: BTreeMap::from([("arm".into(), handle.clone())]),
            token: grant.lease_token,
            gates: vec![handle.gate(Some(0))],
            generation: vec![],
        };
        let (cancel_sender, cancellation) = watch::channel(false);
        let (notification_sender, updates) = watch::channel(());
        let mut wait = ExecutionWait {
            admission: &admission,
            authority_changes: handle.authority_changes(),
            cancellation,
            updates,
        };
        let holding = wait.for_holding(&arms, 0);
        tokio::pin!(holding);
        tokio::select! {
            biased;
            result = &mut holding => panic!("Waiting for holding ended early: {result:?}"),
            () = async {} => {},
        }

        assert!(lease.revoke());

        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(500), holding).await,
            Ok(Err(ExecutionFailure::Authority { step: 0, .. }))
        ));
        drop((cancel_sender, notification_sender));
        link.close();
    }

    #[tokio::test]
    async fn a_prepared_step_is_refused_if_its_lease_ended_before_handoff() {
        let config = crate::config::ControllerConfig::parse(include_str!(
            "../../tests/support/two_joint_config.json"
        ))
        .unwrap();
        let lease = Arc::new(crate::lease::Lease::new(crate::lease::LEASE));
        let (link, _endpoint) =
            crate::control_link::Link::new(&config, Arc::clone(&lease)).unwrap();
        let handle = link.handle();
        let admission = admission_for_one_arm(&handle);
        let prepared = vec![PreparedArmAction::gripper(
            "arm".into(),
            PreparedGripper {
                angle: hebbian_contracts::JawAngle::try_from(0.5).unwrap(),
                joint_speed: None,
            },
        )];
        let token = admission.token.clone();
        admission
            .owner
            .decide(move |state| {
                handle.release_lease_with(&token, || state.executions.cancel_owner(&token))
            })
            .await
            .unwrap();

        let (_cancel, cancellation) = watch::channel(false);
        let result = admit_prepared_step(admission, 0, prepared, cancellation).await;
        assert!(
            matches!(
                result,
                Err(ExecutionFailure::Admission {
                    step: 0,
                    reason: RejectionReason::LeaseHeldElsewhere,
                    ..
                })
            ),
            "{result:?}"
        );
        link.close();
    }

    #[tokio::test]
    async fn continuation_skips_a_step_when_the_controller_disconnects_before_replying() {
        use crate::controller_bridge::ServerSession;
        use crate::controller_transport::{
            ControllerAnswer, ControllerInstanceId, ControllerMessage, ControllerRequest,
        };

        let config = crate::config::ControllerConfig::parse(include_str!(
            "../../tests/support/two_joint_config.json"
        ))
        .unwrap();
        let lease = Arc::new(crate::lease::Lease::new(crate::lease::LEASE));
        let (link, server_arm) = crate::control_link::Link::for_server(&config, lease).unwrap();
        let mut session = ServerSession::new(BTreeMap::from([("arm".into(), server_arm)]));
        let instance = ControllerInstanceId([1; 16]);
        session.activate(instance).unwrap();
        let admission = admission_for_one_arm(&link.handle());
        let gripper_step = |gripper_opening| {
            hebbian_contracts::JobStep::single(
                "arm",
                hebbian_contracts::ArmCommand::Gripper {
                    gripper_opening,
                    max_joint_speed: None,
                },
            )
        };

        for controller_refuses in [true, false] {
            let prepared = vec![PreparedArmAction::gripper(
                "arm".into(),
                PreparedGripper {
                    angle: hebbian_contracts::JawAngle::try_from(0.5).unwrap(),
                    joint_speed: None,
                },
            )];
            let (_cancel, cancellation) = watch::channel(false);
            let attempt = tokio::spawn(admit_prepared_step(
                Arc::clone(&admission),
                0,
                prepared,
                cancellation,
            ));
            let request = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(request) = session.next_message() {
                        break request;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the request crossed the server handoff");
            let ControllerMessage::Request {
                request_id,
                request: ControllerRequest::ActionStep { .. },
                ..
            } = request
            else {
                panic!("expected an action step after handoff");
            };
            if controller_refuses {
                assert!(session.answer(
                    instance,
                    request_id,
                    ControllerAnswer::Refused {
                        reason: RejectionReason::ArmBusy,
                        detail: "The controller refused the step".into(),
                    },
                    |_, _| panic!("a refusal has no command records"),
                ));
            } else {
                session.disconnect();
            }

            let failure = attempt.await.unwrap().unwrap_err();
            let prior = JobRun {
                id: "prior".into(),
                compilation_id: "compiled".into(),
                continuation: None,
                arms: vec!["arm".into()],
                requested_steps: vec![gripper_step(0.5), gripper_step(0.8)],
                steps: Vec::new(),
                phase: JobRunPhase::Stopped { failure },
            };
            let remaining = Job {
                steps: vec![gripper_step(0.6)],
                expected_revisions: BTreeMap::new(),
            };
            let (_, continuation) = revise_remaining_steps(prior, remaining).unwrap();
            assert_eq!(continuation.next_step, usize::from(!controller_refuses));
        }
        link.close();
    }

    #[test]
    fn continuation_requires_a_finished_preserved_prefix_and_skips_attempted_steps() {
        let source = Job {
            steps: [0.2, 0.5, 0.8]
                .into_iter()
                .map(|opening| {
                    hebbian_contracts::JobStep::single(
                        "arm",
                        hebbian_contracts::ArmCommand::Gripper {
                            gripper_opening: opening,
                            max_joint_speed: None,
                        },
                    )
                })
                .collect(),
            expected_revisions: BTreeMap::new(),
        };
        let mut attempted = CommandRecord::new(
            "command".into(),
            "set_gripper",
            hebbian_contracts::UnixNanos(0),
            RecordedCommand::Gripper {
                target_angle_radians: 0.2,
                joint_speed: 1.0,
                stream_command_id: None,
            },
        );
        attempted.phase = CommandPhase::OutcomeUnknown {
            finished_unix_nano: hebbian_contracts::UnixNanos(1_000_000_000),
            detail: Some("Canceled while moving".into()),
        };
        let mut prior = JobRun {
            id: "prior".into(),
            compilation_id: "compiled".into(),
            continuation: None,
            requested_steps: source.steps.clone(),
            arms: vec!["arm".into()],
            steps: vec![vec![ArmRecord {
                arm: "arm".into(),
                record: attempted,
            }]],
            phase: JobRunPhase::Running { step: 0 },
        };
        assert_eq!(
            check_continuation(&prior, &source, 1),
            Err(ExecutionRefusal::PriorRunning)
        );
        prior.phase = JobRunPhase::Stopped {
            failure: ExecutionFailure::Cancellation {
                step: 0,
                detail: "Canceled".into(),
            },
        };
        assert!(check_continuation(&prior, &source, 0).is_err());
        assert!(check_continuation(&prior, &source, 1).is_ok());
        let mut changed = source.clone();
        let hebbian_contracts::ArmCommand::Gripper {
            gripper_opening, ..
        } = changed.steps[0].arms.get_mut("arm").unwrap()
        else {
            panic!("the fixture starts with a gripper action");
        };
        *gripper_opening = 0.9;
        assert_eq!(
            check_continuation(&prior, &changed, 1),
            Err(ExecutionRefusal::PrefixChanged)
        );
        prior.continuation = Some(hebbian_contracts::JobContinuation {
            prior_job_run_id: "earlier".into(),
            next_step: 1,
        });
        assert!(check_continuation(&prior, &source, 1).is_err());
        assert!(check_continuation(&prior, &source, 2).is_ok());
        assert!(check_continuation(&prior, &source, 3).is_err());
        prior.continuation = None;
        prior.steps.clear();
        prior.phase = JobRunPhase::Stopped {
            failure: ExecutionFailure::AdmissionUnknown {
                step: 0,
                detail: "Admission reply was lost".into(),
            },
        };
        assert!(check_continuation(&prior, &source, 0).is_err());
        assert!(check_continuation(&prior, &source, 1).is_ok());
        let remaining = Job {
            steps: vec![source.steps[2].clone()],
            expected_revisions: BTreeMap::new(),
        };
        let (revised, continuation) = revise_remaining_steps(prior, remaining).unwrap();
        assert_eq!(continuation.next_step, 1);
        assert_eq!(
            revised.steps,
            vec![source.steps[0].clone(), source.steps[2].clone()]
        );
    }

    #[test]
    fn registry_keeps_running_job_exclusive_and_cancels_by_id() {
        let mut registry = ExecutionRegistry::default();
        let record = || JobRun {
            continuation: None,
            compilation_id: "compilation".into(),
            id: "first".into(),
            arms: vec!["arm".into()],
            requested_steps: vec![],
            phase: JobRunPhase::Running { step: 0 },
            steps: vec![],
        };
        let (first, receiver) = test_execution(record(), "owner".into());
        let progress = first.progress();
        registry.install(first).unwrap();
        let (second, _) = test_execution(record(), "owner".into());
        assert!(registry.install(second).is_err());
        assert!(!registry.cancel("other"));
        assert!(!*receiver.borrow());
        assert!(registry.cancel("first"));
        assert!(*receiver.borrow());
        progress.update(|record| record.phase = JobRunPhase::Completed);
        let mut second_record = record();
        second_record.id = "second".into();
        let (second, _) = test_execution(second_record, "owner".into());
        assert!(registry.install(second).is_ok());
        assert!(matches!(
            registry.lookup("first").unwrap().phase,
            JobRunPhase::Completed
        ));
    }

    #[test]
    fn independent_arms_keep_their_own_sequences() {
        let mut registry = ExecutionRegistry::default();
        let new_job_run = |id: &str, arm: &str| {
            test_execution(
                JobRun {
                    continuation: None,
                    compilation_id: "compilation".into(),
                    id: id.into(),
                    arms: vec![arm.into()],
                    requested_steps: vec![],
                    phase: JobRunPhase::Running { step: 0 },
                    steps: vec![],
                },
                "owner".into(),
            )
            .0
        };
        let left = new_job_run("left-execution", "left");
        let left_progress = left.progress();
        let right = new_job_run("right-execution", "right");
        let right_progress = right.progress();
        registry.install(left).unwrap();
        registry.install(right).unwrap();
        assert!(registry.lookup("left-execution").is_some());
        assert!(registry.lookup("right-execution").is_some());
        assert!(registry.owner_has_running_on_arms("owner", &["left"]));
        assert!(!registry.owner_has_running_on_arms("owner", &["other"]));
        left_progress.update(|record| record.phase = JobRunPhase::Completed);
        right_progress.update(|record| record.phase = JobRunPhase::Completed);
        assert!(matches!(
            registry.lookup("left-execution").unwrap().phase,
            JobRunPhase::Completed
        ));
    }

    #[test]
    fn sequence_failure_includes_the_failed_command_detail() {
        let (_, mut command) = pending_sequence_step();
        command.phase = CommandPhase::Finished {
            completion: CommandCompletion {
                finished_unix_nano: hebbian_contracts::UnixNanos(1),
                outcome: KnownCommandOutcome::Failed,
                detail: Some("Loop deadline missed: 204ms".into()),
                gripper: None,
            },
            achieved: None,
        };
        let records = vec![ArmRecord {
            arm: "arm".into(),
            record: command,
        }];
        assert!(matches!(
            step_status(7, ExecutionAuthority::Current, &records),
            Err(ExecutionFailure::Execution { step: 7, detail })
                if detail == "arm (move_to_pose): Loop deadline missed: 204ms"
        ));
    }

    fn pending_sequence_step() -> (JobRun, CommandRecord) {
        let job_run = JobRun {
            continuation: None,
            compilation_id: "compilation".into(),
            id: "s".into(),
            arms: vec!["arm".into()],
            requested_steps: vec![],
            phase: JobRunPhase::Running { step: 0 },
            steps: vec![],
        };
        let command = CommandRecord::new(
            "1".into(),
            "move_to_pose",
            hebbian_contracts::UnixNanos(0),
            RecordedCommand::PolicyReach {
                goal_pose: CommandPose {
                    position: [0.0; 3],
                    quaternion: [0.0, 0.0, 0.0, 1.0],
                },
            },
        );
        (job_run, command)
    }

    #[test]
    fn an_job_advances_only_when_an_authorized_step_reaches_its_target() {
        let (mut job_run, mut command) = pending_sequence_step();
        let arm_records = |record: CommandRecord| {
            vec![ArmRecord {
                arm: "arm".into(),
                record,
            }]
        };
        assert_eq!(
            finish_step(
                &mut job_run,
                arm_records(command.clone()),
                3,
                &BTreeMap::new(),
            ),
            StepAdvance::End
        );
        assert!(matches!(job_run.phase, JobRunPhase::Running { step: 0 }));
        assert_eq!(job_run.steps.len(), 0);

        command.phase = CommandPhase::Finished {
            completion: CommandCompletion {
                finished_unix_nano: hebbian_contracts::UnixNanos(1_000_000_000),
                outcome: KnownCommandOutcome::Completed,
                detail: None,
                gripper: None,
            },
            achieved: None,
        };
        assert_eq!(
            finish_step(
                &mut job_run,
                arm_records(command.clone()),
                3,
                &BTreeMap::new(),
            ),
            StepAdvance::Continue
        );
        let mut after_lease_loss = job_run.clone();
        let late_completion = ExecutionUpdate::StepFinished {
            step: 1,
            records: arm_records(command.clone()),
            step_count: 3,
            commands: BTreeMap::new(),
            authority: ExecutionAuthority::Lost,
        };
        assert!(matches!(
            late_completion.apply(&mut after_lease_loss),
            Err(ExecutionFailure::Authority { step: 1, .. })
        ));
        assert!(matches!(
            after_lease_loss.phase,
            JobRunPhase::Running { step: 1 }
        ));
        assert_eq!(after_lease_loss.steps.len(), 2);
        let mut limited = command.clone();
        limited.command = RecordedCommand::Move {
            destination_joints: vec![0.2],
            destination_position: None,
            destination_quaternion: None,
            joint_speed: 1.0,
            effective_motion_limits: None,
            path_limited: Some(hebbian_contracts::PathLimited {
                reason: "Surface guard".into(),
            }),
            pose_limited: None,
            group_id: None,
        };
        command.phase = CommandPhase::OutcomeUnknown {
            finished_unix_nano: hebbian_contracts::UnixNanos(1_000_000_000),
            detail: None,
        };
        for (scenario, record) in [("unknown outcome", command), ("limited move", limited)] {
            let mut execution = job_run.clone();
            assert_eq!(
                finish_step(&mut execution, arm_records(record), 3, &BTreeMap::new(),),
                StepAdvance::End,
                "{scenario}"
            );
            assert!(
                matches!(
                    execution.phase,
                    JobRunPhase::Stopped {
                        failure: ExecutionFailure::Execution { step: 1, .. }
                    }
                ),
                "{scenario}"
            );
            assert_eq!(execution.steps.len(), 2, "{scenario}");
        }
    }
}
