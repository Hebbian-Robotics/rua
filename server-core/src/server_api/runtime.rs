use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::action_step::PreparedArmAction;
use crate::control_link::LinkHandle;
use crate::motion_authority::{ArmGate, GenerationTicket};
use hebbian_contracts::{
    ArmMode, ArmRecord, CommandOutcome, CommandRecord, ExecutionFailure, Job, JobContinuation,
    JobRun, JobRunPhase, RejectionReason,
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
    camera_checks: Option<super::job_service::RunCameraChecks>,
    trace_context: Option<hebbian_contracts::TraceContext>,
    history: Option<JobHistory>,
    owner: super::admission::AdmissionOwner,
    links: BTreeMap<String, LinkHandle>,
    gates: Vec<ArmGate>,
    reservation: Arc<[GenerationTicket]>,
}

// INVARIANT: Plan all commands before crossing the single atomic controller admission boundary.
async fn submit_step(
    admission: Arc<ExecutionAdmission>,
    source: PreparationSource,
    progress: &ExecutionProgress,
    cancellation: watch::Receiver<bool>,
) -> Result<Vec<ArmRecord>, ExecutionFailure> {
    let source_step = source.step;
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
    .map_err(|error| ExecutionFailure::DispatchNotStarted {
        step: source_step,
        detail: format!("Preparation worker failed: {error}"),
    })??;
    check_execution_cancellation(&cancellation, source_step)?;
    update_execution(&admission, progress, move || ExecutionUpdate::Dispatch {
        step: source_step,
    })
    .await
    .map_err(|_| ExecutionFailure::DispatchNotStarted {
        step: source_step,
        detail: "Server admission became unavailable before dispatch".into(),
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
        .decide(move |_| {
            admission.require_cameras(source_step)?;
            first
                .action_step_async(
                    actions,
                    crate::control_link::SubmissionAuthority {
                        reservation: Some(&admission.reservation),
                        generation: &admission.reservation,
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
    initialized: oneshot::Sender<()>,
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
    let authority_link = &links[&arms[0]];
    let mut wait = ExecutionWait {
        admission: &admission,
        authority_changes: authority_link.authority_changes(),
        cancellation,
        updates,
    };
    artifact.persist_execution_updates(execution_updates);
    let mut interrupted_records = Vec::new();
    let result = async {
        persist_initial_job(&admission, progress, first_step).await?;
        let _ = initialized.send(());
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
                progress,
                wait.cancellation.clone(),
            )
            .await
            .map_err(|failure| wait.submission_failure(failure, source_step))?;
            if let Err(failure) =
                persist_step_receipts(&admission, progress, source_step, &records).await
            {
                interrupted_records = records;
                return Err(failure);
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
        settle_stopped_job(&admission, progress, &arms, failure, interrupted_records).await;
    }
}

async fn persist_step_receipts(
    admission: &ExecutionAdmission,
    progress: &ExecutionProgress,
    step: usize,
    records: &[ArmRecord],
) -> Result<(), ExecutionFailure> {
    if let Some(history) = &admission.history {
        let mut checkpoint = progress.subscribe().borrow().clone();
        checkpoint.steps.push(records.to_vec());
        history.append_run(checkpoint).await.map_err(|error| {
            tracing::error!(%error, "Cannot persist controller receipts");
            ExecutionFailure::Runtime {
                step,
                detail: "Job history is unavailable".into(),
            }
        })?;
    }
    Ok(())
}

async fn settle_stopped_job(
    admission: &ExecutionAdmission,
    progress: &ExecutionProgress,
    arms: &[String],
    failure: ExecutionFailure,
    mut interrupted_records: Vec<ArmRecord>,
) {
    let cancellation_step = if let ExecutionFailure::Cancellation { step, .. } = &failure {
        Some(*step)
    } else {
        None
    };
    let dispatch_started = matches!(
        progress.subscribe().borrow().phase,
        JobRunPhase::Running { .. }
    );
    let mark_canceling = async {
        if let Some(step) = cancellation_step {
            let receipts = interrupted_records.clone();
            let _ = update_execution(admission, progress, move || ExecutionUpdate::Cancel {
                step,
                receipts,
            })
            .await;
        }
    };
    let (stopped, ()) = tokio::join!(stop_job_motion(admission, arms), mark_canceling);
    settle_interrupted_records(admission, &mut interrupted_records).await;
    for arm in interrupted_records
        .iter_mut()
        .filter(|entry| entry.record.is_pending())
    {
        arm.record.phase = hebbian_contracts::CommandPhase::OutcomeUnknown {
            finished_unix_nano: hebbian_contracts::UnixNanos::now(),
            detail: Some("Controller did not confirm the final command outcome".into()),
        };
    }
    let phase = match cancellation_step {
        Some(step)
            if stopped
                && interrupted_records.iter().all(|entry| {
                    !entry.record.is_pending()
                        && entry.record.outcome() != Some(CommandOutcome::Interrupted)
                }) =>
        {
            JobRunPhase::Canceled { step }
        }
        Some(step) if !dispatch_started => JobRunPhase::Stopped {
            failure: ExecutionFailure::DispatchNotStarted {
                step,
                detail: "Job was canceled before dispatch; the controller stop was unconfirmed"
                    .into(),
            },
        },
        Some(step) => JobRunPhase::Stopped {
            failure: ExecutionFailure::AdmissionUnknown {
                step,
                detail: "Controller did not confirm that the canceled motion stopped".into(),
            },
        },
        None => JobRunPhase::Stopped { failure },
    };
    let _ = update_execution(admission, progress, move || ExecutionUpdate::Stopped {
        phase,
        interrupted_records,
    })
    .await;
}

fn admission_lost(step: usize) -> ExecutionFailure {
    ExecutionFailure::AdmissionUnknown {
        step,
        detail: "Server admission became unavailable".into(),
    }
}

enum ExecutionUpdate {
    Dispatch {
        step: usize,
    },
    Cancel {
        step: usize,
        receipts: Vec<ArmRecord>,
    },
    StepFinished {
        step: usize,
        records: Vec<ArmRecord>,
        step_count: usize,
        commands: CompiledStep,
        authority: ExecutionAuthority,
    },
    Stopped {
        phase: JobRunPhase,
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
            Self::Dispatch { step } => {
                if record.phase != (JobRunPhase::Preparing { step }) {
                    return Err(ExecutionFailure::DispatchNotStarted {
                        step,
                        detail: "Job was no longer preparing this step".into(),
                    });
                }
                record.phase = JobRunPhase::Running { step };
                Ok(StepAdvance::Continue)
            }
            Self::Cancel { step, .. } => {
                record.phase = JobRunPhase::Canceling {
                    step,
                    dispatch_started: matches!(record.phase, JobRunPhase::Running { .. }),
                };
                Ok(StepAdvance::End)
            }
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
                phase,
                interrupted_records,
            } => {
                if !interrupted_records.is_empty() {
                    record.steps.push(interrupted_records);
                }
                record.phase = phase;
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
    let (result, mut snapshot, finished_step, dispatch_step, receipts) = admission
        .owner
        .decide(move |_| {
            let mut update = observe();
            let receipts = if let ExecutionUpdate::Cancel { receipts, .. } = &mut update {
                std::mem::take(receipts)
            } else {
                Vec::new()
            };
            let (finished_step, dispatch_step) = match &update {
                ExecutionUpdate::StepFinished { step, .. } => (Some(*step), None),
                ExecutionUpdate::Dispatch { step } => (None, Some(*step)),
                ExecutionUpdate::Cancel { .. } | ExecutionUpdate::Stopped { .. } => (None, None),
            };
            let result = update.apply(&mut snapshot);
            (result, snapshot, finished_step, dispatch_step, receipts)
        })
        .await?;
    let mut checkpoint = snapshot.clone();
    if !receipts.is_empty() {
        checkpoint.steps.push(receipts);
    }
    if let Some(history) = &admission.history
        && let Err(error) = history.append_run(checkpoint).await
    {
        tracing::error!(%error, "Cannot persist job state");
        if let Some(step) = dispatch_step {
            return Ok(Err(ExecutionFailure::DispatchNotStarted {
                step,
                detail: "The dispatch checkpoint could not be confirmed".into(),
            }));
        }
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
    let reservation = Arc::clone(&admission.reservation);
    let link = admission.links[&snapshot.arms[0]].clone();
    admission
        .owner
        .decide(move |state| {
            if !snapshot.phase.is_active() {
                link.release_run(&reservation);
            }
            progress.update(|record| *record = snapshot.clone());
            state.publish_execution(snapshot);
        })
        .await?;
    Ok(result)
}

async fn stop_job_motion(admission: &ExecutionAdmission, arms: &[String]) -> bool {
    // INVARIANT: Keep these arms reserved while their stops settle.
    let mut settling_arms = tokio::task::JoinSet::new();
    for (arm, generation) in arms.iter().zip(admission.reservation.iter()) {
        let link = admission.links[arm].clone();
        if let Some(reply) = link.stop_run(generation) {
            settling_arms.spawn(async move {
                matches!(reply.await, Ok(Ok(_))) && link.wait_for_execution_stop().await
            });
        }
    }
    let confirmations = settling_arms.join_all().await;
    confirmations.len() == arms.len() && confirmations.into_iter().all(|confirmed| confirmed)
}

impl ExecutionAdmission {
    fn require_cameras(&self, step: usize) -> Result<(), ExecutionFailure> {
        self.camera_checks
            .as_ref()
            .map_or(Ok(()), |checks| checks.require(step))
    }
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
            ExecutionFailure::AdmissionUnknown { .. }
            | ExecutionFailure::DispatchNotStarted { .. } => failure,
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
        check_execution_cancellation(&self.cancellation, source_step)?;
        self.admission.require_cameras(source_step)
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
            self.admission.require_cameras(source_step)?;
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
            if let Err(failure) = self.admission.require_cameras(source_step) {
                return Err((failure, records));
            }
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

async fn settle_interrupted_records(admission: &ExecutionAdmission, records: &mut [ArmRecord]) {
    // WHY: An immediate stop fences the run before the controller acknowledges it.
    let mut pending = tokio::task::JoinSet::new();
    for (index, record) in records
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.record.is_pending())
    {
        let link = admission.links[&record.arm].clone();
        let command_id = record.record.command_id.clone();
        pending.spawn(async move {
            let outcome =
                tokio::time::timeout(Duration::from_secs(2), link.await_completion(command_id))
                    .await;
            (index, outcome.ok().flatten())
        });
    }
    while let Some(result) = pending.join_next().await {
        if let Ok((index, Some(record))) = result {
            records[index].record = record;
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
        .is_some_and(|link| link.run_authorized(&admission.reservation, &admission.gates))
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
                detail: "A stop, controller interruption, or safety interlock changed an arm's execution authority".into(),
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
    job_run.phase = JobRunPhase::Preparing { step: step + 1 };
    StepAdvance::Continue
}

pub(super) struct JobStart {
    pub camera_checks: super::job_service::RunCameraChecks,
    pub operation_id: super::submissions::OperationId,
    pub cancellation: watch::Sender<bool>,
    pub artifact: Arc<RetainedJobArtifact>,
    pub expected_revisions: BTreeMap<String, u64>,
    pub continuation: Option<hebbian_contracts::JobContinuation>,
    pub prior_run: Option<JobRun>,
    pub history: Option<JobHistory>,
    pub trace_context: Option<hebbian_contracts::TraceContext>,
}

pub(super) struct StartedJob {
    pub progress: ExecutionProgress,
    pub initialized: oneshot::Receiver<()>,
}

pub(super) fn run_compiled_job(
    owner: super::admission::AdmissionOwner,
    executions: &mut ExecutionRegistry,
    links: &BTreeMap<String, LinkHandle>,
    start: JobStart,
) -> Result<StartedJob, ExecutionRefusal> {
    let JobStart {
        operation_id,
        camera_checks,
        cancellation,
        artifact,
        expected_revisions,
        continuation,
        prior_run,
        history,
        trace_context,
    } = start;
    let id = operation_id.canonical_string();
    let (first_step, uncertain_prior) = if let Some(continuation) = &continuation {
        let prior = executions
            .lookup(&continuation.prior_job_run_id)
            .or(prior_run)
            .ok_or(ExecutionRefusal::PriorUnknown)?;
        continuation_start(&prior, &artifact.compilation.source, continuation)?
    } else {
        (0, false)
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
    if uncertain_prior
        && arms
            .iter()
            .any(|arm| !execution.expected_revisions.contains_key(arm))
    {
        return Err(ExecutionRefusal::FreshRevisionsRequired);
    }
    validate_job_arms(links, &arms, &mut execution.expected_revisions)?;
    let record = JobRun {
        id,
        compilation_id: execution.artifact.compilation.compilation_id.clone(),
        arms: arms.clone(),
        requested_steps: execution.artifact.compilation.source.steps.clone(),
        phase: JobRunPhase::Preparing { step: first_step },
        continuation,
        steps: vec![],
    };
    let cancellation_receiver = cancellation.subscribe();
    let active = ActiveExecution::new(record);
    let progress = active.progress();
    let arm_generations = arms
        .iter()
        .map(|arm| links[arm].submission_generation())
        .collect::<Vec<_>>();
    let reservation = links[&arms[0]]
        .reserve_run(&arm_generations, || {
            executions.install(active)?;
            Ok::<_, ExecutionRefusal>(
                arms.iter()
                    .map(|arm| links[arm].fence_prior_submissions())
                    .collect(),
            )
        })
        .map_err(|failure| ExecutionRefusal::Admission(failure.detail))??;
    let admission = Arc::new(ExecutionAdmission {
        camera_checks: Some(camera_checks),
        history,
        trace_context,
        owner,
        links: links.clone(),
        gates: execution
            .expected_revisions
            .iter()
            .map(|(arm, revision)| links[arm].gate(Some(*revision)))
            .collect(),
        reservation,
    });
    Ok(spawn_job(
        admission,
        execution,
        progress,
        cancellation_receiver,
    ))
}

fn validate_job_arms(
    links: &BTreeMap<String, LinkHandle>,
    arms: &[String],
    expected_revisions: &mut BTreeMap<String, u64>,
) -> Result<(), ExecutionRefusal> {
    for arm in arms {
        let link = links
            .get(arm)
            .ok_or_else(|| ExecutionRefusal::UnknownArm(arm.clone()))?;
        if link.current_mode() == Some(ArmMode::Moving) {
            return Err(ExecutionRefusal::ArmBusy);
        }
        let (interlocks, revision) = link.interlocks();
        if let Some(interlock) = interlocks.first() {
            return Err(ExecutionRefusal::Interlocked(interlock.clone()));
        }
        expected_revisions.entry(arm.clone()).or_insert(revision);
    }
    expected_revisions.retain(|arm, _| arms.contains(arm));
    Ok(())
}

fn spawn_job(
    admission: Arc<ExecutionAdmission>,
    execution: JobExecution,
    progress: ExecutionProgress,
    cancellation: watch::Receiver<bool>,
) -> StartedJob {
    let (persisted, initialized) = oneshot::channel();
    tokio::spawn({
        let progress = progress.clone();
        async move {
            execute_job(admission, execution, &progress, cancellation, persisted).await;
        }
    });
    StartedJob {
        progress,
        initialized,
    }
}

fn continuation_start(
    prior: &JobRun,
    revised: &Job,
    continuation: &hebbian_contracts::JobContinuation,
) -> Result<(usize, bool), ExecutionRefusal> {
    check_continuation(prior, revised, continuation.next_step)?;
    let uncertain = matches!(
        prior.phase,
        JobRunPhase::Stopped {
            failure: ExecutionFailure::AdmissionUnknown { .. }
                | ExecutionFailure::Authority { .. }
                | ExecutionFailure::Runtime { .. },
        }
    ) || prior.steps.iter().flatten().any(|arm| {
        matches!(
            arm.record.phase,
            hebbian_contracts::CommandPhase::OutcomeUnknown { .. }
        )
    });
    Ok((continuation.next_step, uncertain))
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
        JobRunPhase::Preparing { .. }
        | JobRunPhase::Running { .. }
        | JobRunPhase::Canceling { .. } => Err(ExecutionRefusal::PriorRunning),
        JobRunPhase::Stopped {
            failure: ExecutionFailure::AdmissionUnknown { step, .. },
        } => Ok(recorded.max(step + 1)),
        JobRunPhase::Completed | JobRunPhase::Canceled { .. } | JobRunPhase::Stopped { .. } => {
            Ok(recorded)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::action_step::PreparedGripper;
    use hebbian_contracts::{
        CommandCompletion, CommandPhase, CommandPose, KnownCommandOutcome, RecordedCommand,
    };

    fn reserve_test_arm(handle: &LinkHandle) -> Arc<[GenerationTicket]> {
        let generations = [handle.submission_generation()];
        handle
            .reserve_run(&generations, || {
                Ok::<_, ()>(Arc::from([handle.fence_prior_submissions()]))
            })
            .unwrap()
            .unwrap()
    }

    fn admission_for_one_arm(handle: &LinkHandle) -> Arc<ExecutionAdmission> {
        Arc::new(ExecutionAdmission {
            camera_checks: None,
            history: None,
            trace_context: None,
            owner: super::super::admission::AdmissionOwner::start(
                &tokio::runtime::Handle::current(),
                Arc::new(super::super::events::EventJournal::default()),
            ),
            links: BTreeMap::from([("arm".into(), handle.clone())]),
            gates: vec![handle.gate(Some(0))],
            reservation: reserve_test_arm(handle),
        })
    }

    #[tokio::test]
    async fn losing_the_controller_wakes_a_step_waiting_for_holding() {
        let config = crate::config::ControllerConfig::parse(include_str!(
            "../../tests/support/two_joint_config.json"
        ))
        .unwrap();
        let motion_authority = Arc::new(crate::motion_authority::MotionAuthority::new());
        let (link, _endpoint) =
            crate::control_link::Link::new(&config, Arc::clone(&motion_authority)).unwrap();
        let handle = link.handle();
        let arms = vec!["arm".into()];
        let admission = ExecutionAdmission {
            camera_checks: None,
            history: None,
            trace_context: None,
            owner: super::super::admission::AdmissionOwner::start(
                &tokio::runtime::Handle::current(),
                Arc::new(super::super::events::EventJournal::default()),
            ),
            links: BTreeMap::from([("arm".into(), handle.clone())]),
            gates: vec![handle.gate(Some(0))],
            reservation: reserve_test_arm(&handle),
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

        motion_authority.controller_lost();

        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(500), holding).await,
            Ok(Err(ExecutionFailure::Authority { step: 0, .. }))
        ));
        drop((cancel_sender, notification_sender));
        link.close();
    }

    #[tokio::test]
    async fn a_prepared_step_is_refused_if_stopped_before_handoff() {
        let config = crate::config::ControllerConfig::parse(include_str!(
            "../../tests/support/two_joint_config.json"
        ))
        .unwrap();
        let motion_authority = Arc::new(crate::motion_authority::MotionAuthority::new());
        let (link, _endpoint) =
            crate::control_link::Link::new(&config, Arc::clone(&motion_authority)).unwrap();
        let handle = link.handle();
        let admission = admission_for_one_arm(&handle);
        let prepared = vec![PreparedArmAction::gripper(
            "arm".into(),
            PreparedGripper {
                angle: hebbian_contracts::JawAngle::try_from(0.5).unwrap(),
                joint_speed: None,
            },
        )];
        handle.fence_prior_submissions();
        let (_cancel, cancellation) = watch::channel(false);
        let result = admit_prepared_step(admission, 0, prepared, cancellation).await;
        assert!(
            matches!(
                result,
                Err(ExecutionFailure::Admission {
                    step: 0,
                    reason: RejectionReason::ArmBusy,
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
        let motion_authority = Arc::new(crate::motion_authority::MotionAuthority::new());
        let (link, server_arm) =
            crate::control_link::Link::for_server(&config, motion_authority).unwrap();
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
    fn registry_keeps_running_jobs_exclusive() {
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
        let first = ActiveExecution::new(record());
        let progress = first.progress();
        registry.install(first).unwrap();
        let second = ActiveExecution::new(record());
        assert!(registry.install(second).is_err());
        progress.update(|record| record.phase = JobRunPhase::Completed);
        let mut second_record = record();
        second_record.id = "second".into();
        let second = ActiveExecution::new(second_record);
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
            ActiveExecution::new(JobRun {
                continuation: None,
                compilation_id: "compilation".into(),
                id: id.into(),
                arms: vec![arm.into()],
                requested_steps: vec![],
                phase: JobRunPhase::Running { step: 0 },
                steps: vec![],
            })
        };
        let left = new_job_run("left-execution", "left");
        let left_progress = left.progress();
        let right = new_job_run("right-execution", "right");
        let right_progress = right.progress();
        registry.install(left).unwrap();
        registry.install(right).unwrap();
        assert!(registry.lookup("left-execution").is_some());
        assert!(registry.lookup("right-execution").is_some());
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
    fn a_job_advances_only_when_an_authorized_step_reaches_its_target() {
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
        assert_eq!(
            ExecutionUpdate::Dispatch { step: 1 }
                .apply(&mut job_run)
                .unwrap(),
            StepAdvance::Continue
        );
        let mut after_authority_loss = job_run.clone();
        let late_completion = ExecutionUpdate::StepFinished {
            step: 1,
            records: arm_records(command.clone()),
            step_count: 3,
            commands: BTreeMap::new(),
            authority: ExecutionAuthority::Lost,
        };
        assert!(matches!(
            late_completion.apply(&mut after_authority_loss),
            Err(ExecutionFailure::Authority { step: 1, .. })
        ));
        assert!(matches!(
            after_authority_loss.phase,
            JobRunPhase::Running { step: 1 }
        ));
        assert_eq!(after_authority_loss.steps.len(), 2);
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
