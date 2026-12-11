use std::collections::BTreeMap;
use std::sync::Arc;
use tracing::Instrument as _;

use crate::action_step::PreparedArmAction;
use crate::control_link::LinkHandle;
use crate::motion_authority::{ArmGate, GenerationTicket, MotionAuthority};
use hebbian_contracts::{
    ArmMode, ArmRecord, CommandOutcome, CommandRecord, ExecutionFailure, JobContinuation, JobRun,
    JobRunPhase, RejectionReason,
};
use tokio::sync::{oneshot, watch};
use tokio::time::{Duration, Instant, sleep_until};

use super::commands::ActionPreparationError;
use super::compiled_jobs::RetainedJobArtifact;
use super::executions::{ActiveExecution, ExecutionProgress, ExecutionRefusal, ExecutionRegistry};
use super::job_history::JobHistory;
use crate::compiler::CompiledStep;

struct JobExecution {
    artifact: Arc<RetainedJobArtifact>,
    expected_revisions: BTreeMap<String, u64>,
}

fn prepare_step(
    links: &BTreeMap<String, LinkHandle>,
    commands: &CompiledStep,
    source_step: usize,
) -> Result<Vec<PreparedArmAction>, ExecutionFailure> {
    let preparation_failed = |error: super::commands::StepLoweringError| {
        let (reason, detail, stop_required_waypoint_indices) = match error.cause {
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
            arm: error.arm,
            reason,
            detail,
            stop_required_waypoint_indices,
        }
    };
    let (snapshot, context) = super::commands::capture_step_snapshot(links, commands.arms())
        .map_err(preparation_failed)?;
    super::commands::lower_compiled_step(commands, &snapshot, &context).map_err(preparation_failed)
}

struct PreparationSource {
    artifact: Arc<RetainedJobArtifact>,
    job_run_id: String,
    step: usize,
}

struct ExecutionAdmission {
    motion_authority: Arc<MotionAuthority>,
    camera_checks: Option<super::job_service::RunCameraChecks>,
    trace_context: Option<hebbian_contracts::TraceContext>,
    history: JobHistory,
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
            if preparation_seconds.is_some()
                && let Err(error) =
                    source
                        .artifact
                        .record_prepared_step(&source.job_run_id, source.step, &actions)
            {
                tracing::error!(%error, "Cannot serialize prepared step");
            }
            Ok((actions, source, preparation_seconds))
        }
    })
    .instrument(tracing::info_span!(target: "rua::jobs", "job.prepare_step", step = source_step))
    .await
    .map_err(|error| ExecutionFailure::DispatchNotStarted {
        step: source_step,
        detail: format!("Preparation worker failed: {error}"),
    })??;
    check_execution_cancellation(&cancellation, source_step)?;
    let dispatch = persist_dispatch_intent(&admission, progress, source_step, actions)
        .instrument(
            tracing::info_span!(target: "rua::jobs", "job.dispatch_intent", step = source_step),
        )
        .await?;
    let admission_started = preparation_seconds.map(|seconds| (seconds, std::time::Instant::now()));
    let result = admit_prepared_step(admission, dispatch, cancellation)
        .instrument(
            tracing::info_span!(target: "rua::jobs", "job.controller_handoff", step = source_step),
        )
        .await;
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

// INVARIANT: Each (run ID, step index) has at most one attempt. The handoff
// consumes a permit issued after the intent commits.
struct PersistedDispatchIntent {
    step: usize,
    actions: Vec<PreparedArmAction>,
}

async fn persist_dispatch_intent(
    admission: &ExecutionAdmission,
    progress: &ExecutionProgress,
    step: usize,
    actions: Vec<PreparedArmAction>,
) -> Result<PersistedDispatchIntent, ExecutionFailure> {
    let mut checkpoint = progress.subscribe().borrow().clone();
    if checkpoint.phase != (JobRunPhase::Preparing { step }) {
        return Err(ExecutionFailure::DispatchNotStarted {
            step,
            detail: "Job was no longer preparing this step".into(),
        });
    }
    checkpoint.phase = JobRunPhase::DispatchIntent { step };
    admission
        .history
        .append_run(checkpoint.clone())
        .await
        .map_err(|error| {
            tracing::error!(%error, "Cannot persist dispatch intent");
            ExecutionFailure::DispatchNotStarted {
                step,
                detail: "The dispatch intent could not be confirmed".into(),
            }
        })?;
    admission
        .owner
        .publish_run_checkpoint(progress.clone(), checkpoint)
        .await
        .map_err(|_| admission_lost(step))?;
    Ok(PersistedDispatchIntent { step, actions })
}

async fn admit_prepared_step(
    admission: Arc<ExecutionAdmission>,
    dispatch: PersistedDispatchIntent,
    cancellation: watch::Receiver<bool>,
) -> Result<Vec<ArmRecord>, ExecutionFailure> {
    let PersistedDispatchIntent {
        step: source_step,
        actions,
    } = dispatch;
    let first = actions
        .first()
        .and_then(|action| admission.links.get(action.arm()))
        .ok_or_else(|| ExecutionFailure::Runtime {
            step: source_step,
            detail: "A prepared step needs an arm".into(),
        })?;
    let mut fencing_tokens = BTreeMap::new();
    for action in &actions {
        let link = admission
            .links
            .get(action.arm())
            .ok_or_else(|| ExecutionFailure::Runtime {
                step: source_step,
                detail: format!("No arm named {}", action.arm()),
            })?;
        let token = link.fencing_token(&admission.reservation).ok_or_else(|| {
            ExecutionFailure::Authority {
                step: source_step,
                detail: format!("Missing arm reservation for {}", action.arm()),
            }
        })?;
        fencing_tokens.insert(action.arm().to_owned(), token);
    }
    let first = first.clone();
    let owner = admission.owner.clone();
    let reply = owner
        .decide(move |_| {
            admission.require_cameras(source_step)?;
            first
                .action_step_async(
                    actions,
                    fencing_tokens,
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
    let artifact = execution.artifact;
    let links = &admission.links;
    let barriers = &artifact.compilation.compiled.steps;
    let execution_updates = progress.subscribe();
    let (job_run_id, arms) = {
        let record = execution_updates.borrow();
        (record.id.clone(), record.arms.clone())
    };
    let (notifications, updates) = watch::channel(());
    let mut watchers = tokio::task::JoinSet::new();
    for arm in &arms {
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
    let mut wait = ExecutionWait {
        admission: &admission,
        authority_changes: admission.motion_authority.authority_changes(),
        cancellation,
        updates,
    };
    artifact.persist_execution_updates(execution_updates);
    let mut interrupted_records = Vec::new();
    let result = async {
        persist_initial_job(&admission, progress, 0).await?;
        let _ = initialized.send(());
        let step_count = barriers.len();
        for (source_step, barrier) in barriers.iter().enumerate() {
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
            let records = match wait.for_step(records, source_step)
                .instrument(tracing::info_span!(target: "rua::jobs", "job.wait_for_outcome", step = source_step))
                .await
            {
                Ok(records) => records,
                Err((detail, records)) => {
                    interrupted_records = records;
                    return Err(detail);
                }
            };
            let step_admission = Arc::clone(&admission);
            let cancellation = wait.cancellation.clone();
            let commands = barrier.clone();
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
            wait.for_holding(&arms, source_step + 1).await?;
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
    let mut running = progress.subscribe().borrow().clone();
    running.phase = JobRunPhase::Running { step };
    let mut checkpoint = running.clone();
    checkpoint.steps.push(records.to_vec());
    admission
        .history
        .append_run(checkpoint)
        .await
        .map_err(|error| {
            tracing::error!(%error, "Cannot persist controller receipts");
            ExecutionFailure::Runtime {
                step,
                detail: "Job history is unavailable".into(),
            }
        })?;
    admission
        .owner
        .publish_run_checkpoint(progress.clone(), running)
        .await
        .map_err(|_| admission_lost(step))?;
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
    let previous_phase = progress.subscribe().borrow().phase.clone();
    let dispatch_started = matches!(
        previous_phase,
        JobRunPhase::DispatchIntent { .. }
            | JobRunPhase::Running { .. }
            | JobRunPhase::Stopping { .. }
    );
    let step = failure_step(&failure);
    let stopping = match admission.owner.begin_stopping(progress.clone(), step).await {
        Ok(Some(stopping)) => Some(stopping),
        Ok(None) => return,
        Err(_) => None,
    };
    let persist_stopping = async {
        if let Some(mut checkpoint) = stopping {
            if let JobRunPhase::Preparing { .. } = previous_phase
                && !matches!(failure, ExecutionFailure::AdmissionUnknown { .. })
                && interrupted_records.is_empty()
            {
                // Keep proof that no motion was dispatched if the server restarts during the stop.
                checkpoint.phase = previous_phase;
            }
            if !interrupted_records.is_empty() {
                checkpoint.steps.push(interrupted_records.clone());
            }
            if let Err(error) = admission.history.append_run(checkpoint).await {
                tracing::error!(%error, "Cannot persist stopping job");
            }
        }
    };
    let (stopped, ()) = tokio::join!(stop_job_motion(admission, arms), persist_stopping);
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

fn failure_step(failure: &ExecutionFailure) -> usize {
    match failure {
        ExecutionFailure::Preparation { step, .. }
        | ExecutionFailure::Admission { step, .. }
        | ExecutionFailure::DispatchNotStarted { step, .. }
        | ExecutionFailure::AdmissionUnknown { step, .. }
        | ExecutionFailure::Execution { step, .. }
        | ExecutionFailure::Cancellation { step, .. }
        | ExecutionFailure::Authority { step, .. }
        | ExecutionFailure::Runtime { step, .. } => *step,
    }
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
    let run = progress.subscribe().borrow().clone();
    admission.history.append_run(run).await.map_err(|error| {
        tracing::error!(%error, "Cannot persist initial job state");
        ExecutionFailure::Runtime {
            step,
            detail: "Job history is unavailable".into(),
        }
    })
}

async fn update_execution(
    admission: &ExecutionAdmission,
    progress: &ExecutionProgress,
    observe: impl FnOnce() -> ExecutionUpdate + Send + 'static,
) -> Result<Result<StepAdvance, ExecutionFailure>, super::admission::AdmissionClosed> {
    let observed_progress = progress.clone();
    let (result, mut snapshot, finished_step) = admission
        .owner
        .decide(move |_| {
            let mut snapshot = observed_progress.subscribe().borrow().clone();
            let update = observe();
            let finished_step = match &update {
                ExecutionUpdate::StepFinished { step, .. } => Some(*step),
                ExecutionUpdate::Stopped { .. } => None,
            };
            let result = update.apply(&mut snapshot);
            (result, snapshot, finished_step)
        })
        .await?;
    if let Err(error) = admission.history.append_run(snapshot.clone()).await {
        tracing::error!(%error, "Cannot persist job state");
        if let Some(step) = finished_step {
            // INVARIANT: Keep the finished command records for the stopped
            // outcome, and leave the run active until its arms settle.
            snapshot.phase = JobRunPhase::Running { step };
            admission
                .owner
                .publish_run_checkpoint(progress.clone(), snapshot)
                .await?;
            return Ok(Err(ExecutionFailure::Runtime {
                step,
                detail: "Job history is unavailable".into(),
            }));
        }
    }
    if snapshot.phase.is_active() {
        admission
            .owner
            .publish_run_checkpoint(progress.clone(), snapshot)
            .await?;
    } else {
        admission
            .owner
            .finalize_run(
                progress.clone(),
                snapshot,
                Arc::clone(&admission.motion_authority),
                Arc::clone(&admission.reservation),
            )
            .await?;
    }
    Ok(result)
}

async fn stop_job_motion(admission: &ExecutionAdmission, arms: &[String]) -> bool {
    // INVARIANT: Keep these arms reserved while their stops settle.
    let mut settling_arms = tokio::task::JoinSet::new();
    for (arm, generation) in arms.iter().zip(admission.reservation.iter()) {
        let link = admission.links[arm].clone();
        if let Some(reply) = link.stop_run(generation) {
            settling_arms.spawn(async move {
                matches!(
                    tokio::time::timeout(Duration::from_secs(2), reply).await,
                    Ok(Ok(Ok(_)))
                ) && link.wait_for_execution_stop().await
            });
        }
    }
    let confirmations = settling_arms.join_all().await;
    confirmations.len() == arms.len() && confirmations.into_iter().all(|confirmed| confirmed)
}

impl ExecutionAdmission {
    async fn camera_unavailable(&self) {
        if let Some(checks) = &self.camera_checks {
            let mut changes = checks.unavailable_changes();
            if changes.wait_for(Option::is_some).await.is_ok() {
                return;
            }
        }
        std::future::pending::<()>().await;
    }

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
            () = self.admission.camera_unavailable() => Ok(()),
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
        let mut completions = tokio::task::JoinSet::new();
        for (index, record) in records
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.record.is_pending())
        {
            let link = self.admission.links[&record.arm].clone();
            let command_id = record.record.command_id.clone();
            completions.spawn(async move { (index, link.await_completion(command_id).await) });
        }
        loop {
            if let Err(failure) = self.admission.require_cameras(source_step) {
                return Err((failure, records));
            }
            let authority = execution_authority(self.admission, &self.cancellation);
            match step_status(source_step, authority, &records) {
                Ok(WaitDecision::Ready) => return Ok(records),
                Ok(WaitDecision::Pending) => {}
                Err(failure) => return Err((failure, records)),
            }
            tokio::select! {
                complete = completions.join_next() => match complete {
                    Some(Ok((index, Some(record)))) => records[index].record = record,
                    Some(Ok((_, None)) | Err(_)) | None => {
                        return Err((admission_lost(source_step), records));
                    }
                },
                changed = self.for_change(source_step) => {
                    if let Err(failure) = changed {
                        return Err((failure, records));
                    }
                }
            }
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
        .motion_authority
        .run_authorized(&admission.reservation, &admission.gates)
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
            detail: "Arms did not report holding before the next step".into(),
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
            .requested_joints(&record.arm)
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
    pub motion_authority: Arc<MotionAuthority>,
    pub camera_checks: super::job_service::RunCameraChecks,
    pub operation_id: super::submissions::OperationId,
    pub cancellation: watch::Sender<bool>,
    pub artifact: Arc<RetainedJobArtifact>,
    pub expected_revisions: BTreeMap<String, u64>,
    pub prior_run: Option<JobRun>,
    pub history: JobHistory,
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
        motion_authority,
        camera_checks,
        cancellation,
        artifact,
        expected_revisions,
        prior_run,
        history,
        trace_context,
    } = start;
    let id = operation_id.canonical_string();
    let (continuation, uncertain_prior) = if let Some(prior) = prior_run {
        let prior = executions.lookup(&prior.id).unwrap_or(prior);
        let (lineage, uncertain) = continuation_lineage(&prior)?;
        (Some(lineage), uncertain)
    } else {
        (None, false)
    };
    let mut execution = JobExecution {
        artifact,
        expected_revisions,
    };
    let arms = execution.artifact.compilation.compiled.arms.clone();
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
        phase: JobRunPhase::Preparing { step: 0 },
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
    let reservation = motion_authority
        .reserve_run(&arm_generations, || {
            executions.install(active);
            Ok::<_, ExecutionRefusal>(
                arms.iter()
                    .map(|arm| links[arm].fence_prior_submissions())
                    .collect(),
            )
        })
        .map_err(|failure| ExecutionRefusal::Admission(failure.detail))??;
    let admission = Arc::new(ExecutionAdmission {
        motion_authority,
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

struct RunLease {
    runtime: tokio::runtime::Handle,
    cleanup: Option<(Arc<ExecutionAdmission>, ExecutionProgress)>,
}

impl RunLease {
    fn new(admission: Arc<ExecutionAdmission>, progress: ExecutionProgress) -> Self {
        Self {
            runtime: tokio::runtime::Handle::current(),
            cleanup: Some((admission, progress)),
        }
    }

    fn disarm_if_finished(&mut self) {
        if self
            .cleanup
            .as_ref()
            .is_some_and(|(_, progress)| !progress.subscribe().borrow().phase.is_active())
        {
            self.cleanup = None;
        }
    }
}

impl Drop for RunLease {
    fn drop(&mut self) {
        let Some((admission, progress)) = self.cleanup.take() else {
            return;
        };
        self.runtime.spawn(async move {
            let snapshot = progress.subscribe().borrow().clone();
            let step = match snapshot.phase {
                JobRunPhase::Preparing { step }
                | JobRunPhase::DispatchIntent { step }
                | JobRunPhase::Running { step }
                | JobRunPhase::Stopping { step }
                | JobRunPhase::Canceling { step, .. } => step,
                JobRunPhase::Completed
                | JobRunPhase::Canceled { .. }
                | JobRunPhase::Stopped { .. } => return,
            };
            let failure = ExecutionFailure::AdmissionUnknown {
                step,
                detail: "The execution worker ended unexpectedly; the step may have acted".into(),
            };
            settle_stopped_job(&admission, &progress, &snapshot.arms, failure, Vec::new()).await;
        });
    }
}

fn spawn_job(
    admission: Arc<ExecutionAdmission>,
    execution: JobExecution,
    progress: ExecutionProgress,
    cancellation: watch::Receiver<bool>,
) -> StartedJob {
    let (persisted, initialized) = oneshot::channel();
    let spawn_progress = progress.clone();
    let mut lease = RunLease::new(Arc::clone(&admission), progress.clone());
    let updates = progress.subscribe();
    let span = tracing::info_span!(
        target: "rua::jobs",
        "job.execute",
        run_id = %updates.borrow().id,
        state = tracing::field::Empty,
    );
    tokio::spawn(
        async move {
            execute_job(
                admission,
                execution,
                &spawn_progress,
                cancellation,
                persisted,
            )
            .await;
            lease.disarm_if_finished();
            let state = match updates.borrow().phase {
                JobRunPhase::Completed => "completed",
                JobRunPhase::Canceled { .. } => "canceled",
                JobRunPhase::Stopped { .. } => "stopped",
                JobRunPhase::Preparing { .. }
                | JobRunPhase::DispatchIntent { .. }
                | JobRunPhase::Running { .. }
                | JobRunPhase::Stopping { .. }
                | JobRunPhase::Canceling { .. } => "interrupted",
            };
            tracing::Span::current().record("state", state);
        }
        .instrument(span),
    );
    StartedJob {
        progress,
        initialized,
    }
}

fn continuation_lineage(prior: &JobRun) -> Result<(JobContinuation, bool), ExecutionRefusal> {
    if prior.phase.is_active() {
        return Err(ExecutionRefusal::PriorRunning);
    }
    let parent_attempted_steps = prior.first_unattempted_step();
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
    Ok((
        JobContinuation {
            prior_job_run_id: prior.id.clone(),
            parent_attempted_steps,
        },
        uncertain,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::action_step::PreparedGripper;
    use hebbian_contracts::{
        CommandCompletion, CommandPhase, CommandPose, KnownCommandOutcome, RecordedCommand,
    };

    fn reserve_test_arm(
        handle: &LinkHandle,
        motion_authority: &MotionAuthority,
    ) -> Arc<[GenerationTicket]> {
        let generations = [handle.submission_generation()];
        motion_authority
            .reserve_run(&generations, || {
                Ok::<_, ()>(Arc::from([handle.fence_prior_submissions()]))
            })
            .unwrap()
            .unwrap()
    }

    fn admission_for_one_arm(
        handle: &LinkHandle,
        motion_authority: &Arc<MotionAuthority>,
        directory: &tempfile::TempDir,
    ) -> Arc<ExecutionAdmission> {
        Arc::new(ExecutionAdmission {
            motion_authority: Arc::clone(motion_authority),
            camera_checks: None,
            history: JobHistory::open(&directory.path().join("history.sqlite3"), || None).unwrap(),
            trace_context: None,
            owner: super::super::admission::AdmissionOwner::start(
                &tokio::runtime::Handle::current(),
                Arc::new(super::super::events::EventJournal::default()),
            ),
            links: BTreeMap::from([("arm".into(), handle.clone())]),
            gates: vec![handle.gate(Some(0))],
            reservation: reserve_test_arm(handle, motion_authority),
        })
    }

    #[tokio::test]
    async fn worker_panic_publishes_stopping_and_releases_the_reservation() {
        let config = crate::config::ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap();
        let authority = Arc::new(MotionAuthority::new());
        let (link, endpoint) =
            crate::control_link::Link::new(&config, Arc::clone(&authority)).unwrap();
        let handle = link.handle();
        let directory = tempfile::tempdir().unwrap();
        let admission = admission_for_one_arm(&handle, &authority, &directory);
        let (run, _) = pending_sequence_step();
        let progress = ActiveExecution::new(run).progress();
        let mut updates = progress.subscribe();
        let lease = RunLease::new(Arc::clone(&admission), progress);
        assert!(
            tokio::spawn(async move {
                let _lease = lease;
                panic!("simulated execution worker panic");
            })
            .await
            .unwrap_err()
            .is_panic()
        );
        tokio::time::timeout(
            Duration::from_secs(1),
            updates.wait_for(|run| matches!(run.phase, JobRunPhase::Stopping { step: 0 })),
        )
        .await
        .unwrap()
        .unwrap();
        drop(endpoint);
        let stopped = tokio::time::timeout(
            Duration::from_secs(1),
            updates.wait_for(|run| !run.phase.is_active()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(
            stopped.phase,
            JobRunPhase::Stopped {
                failure: ExecutionFailure::AdmissionUnknown { step: 0, .. },
            }
        ));
        let retry = reserve_test_arm(&handle, &authority);
        authority.release_run(&retry);
        drop(admission);
        link.close();
    }

    #[tokio::test]
    async fn restart_during_a_pre_dispatch_stop_leaves_the_step_unattempted() {
        let config = crate::config::ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap();
        let authority = Arc::new(MotionAuthority::new());
        let (link, endpoint) =
            crate::control_link::Link::new(&config, Arc::clone(&authority)).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let admission = admission_for_one_arm(&link.handle(), &authority, &directory);
        let (mut run, _) = pending_sequence_step();
        let id = uuid::Uuid::new_v4().to_string();
        run.id.clone_from(&id);
        run.phase = JobRunPhase::Preparing { step: 0 };
        let submission = serde_json::from_value(serde_json::json!({
            "request": {"kind": "compiled", "compilation_id": run.compilation_id}
        }))
        .unwrap();
        let operation_id = super::super::submissions::OperationId::parse(&id).unwrap();
        assert!(
            admission
                .history
                .reserve(operation_id, "original".into(), submission)
                .await
                .unwrap()
        );
        admission.history.append_run(run.clone()).await.unwrap();

        let mut history_changes = admission.history.subscribe();
        let progress = ActiveExecution::new(run).progress();
        let mut updates = progress.subscribe();
        let stopping_admission = Arc::clone(&admission);
        let worker = tokio::spawn(async move {
            settle_stopped_job(
                &stopping_admission,
                &progress,
                &["arm".into()],
                ExecutionFailure::Cancellation {
                    step: 0,
                    detail: "Client canceled".into(),
                },
                Vec::new(),
            )
            .await;
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            updates
                .wait_for(|run| matches!(run.phase, JobRunPhase::Stopping { step: 0 }))
                .await
                .unwrap();
            history_changes.changed().await.unwrap();
        })
        .await
        .unwrap();
        let restarted_history =
            JobHistory::open(&directory.path().join("history.sqlite3"), || None).unwrap();
        let recovered = restarted_history
            .inspect_run(id, "replacement".into())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            recovered.phase,
            JobRunPhase::Stopped {
                failure: ExecutionFailure::DispatchNotStarted { step: 0, .. }
            }
        ));
        assert_eq!(recovered.first_unattempted_step(), 0);
        drop(endpoint);
        worker.await.unwrap();
        link.close();
    }

    #[tokio::test]
    async fn a_required_camera_wakes_a_pending_completion() {
        let config = crate::config::ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap();
        let authority = Arc::new(MotionAuthority::new());
        let (link, _endpoint) =
            crate::control_link::Link::new(&config, Arc::clone(&authority)).unwrap();
        let handle = link.handle();
        let directory = tempfile::tempdir().unwrap();
        let mut admission = admission_for_one_arm(&handle, &authority, &directory);
        let (camera_changed, camera) = watch::channel(None);
        Arc::get_mut(&mut admission).unwrap().camera_checks = Some(
            super::super::job_service::RunCameraChecks::test_monitor(camera),
        );
        let (_, record) = pending_sequence_step();
        link.ensure_controller_record(record.clone());
        let (_cancel, cancellation) = watch::channel(false);
        let (_notify, updates) = watch::channel(());
        let mut wait = ExecutionWait {
            admission: &admission,
            authority_changes: authority.authority_changes(),
            cancellation,
            updates,
        };
        let completion = wait.for_step(
            vec![ArmRecord {
                arm: "arm".into(),
                record,
            }],
            0,
        );
        tokio::pin!(completion);
        tokio::select! {
            biased;
            result = &mut completion => panic!("Pending step returned early: {result:?}"),
            () = async {} => {},
        }
        camera_changed.send_replace(Some(
            hebbian_contracts::SnapshotName::try_from("overhead".to_owned()).unwrap(),
        ));
        let result = tokio::time::timeout(Duration::from_millis(200), &mut completion)
            .await
            .unwrap();
        assert!(
            matches!(result, Err((ExecutionFailure::Authority { detail, .. }, _)) if detail.contains("Required camera overhead"))
        );
        link.close();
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
        let directory = tempfile::tempdir().unwrap();
        let admission = admission_for_one_arm(&handle, &motion_authority, &directory);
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
        let directory = tempfile::tempdir().unwrap();
        let admission = admission_for_one_arm(&handle, &motion_authority, &directory);
        let prepared = vec![PreparedArmAction::gripper(
            "arm".into(),
            PreparedGripper {
                angle: hebbian_contracts::JawAngle::try_from(0.5).unwrap(),
                joint_speed: None,
            },
        )];
        let operation_id = uuid::Uuid::new_v4().to_string();
        let (mut run, _) = pending_sequence_step();
        run.id.clone_from(&operation_id);
        run.phase = JobRunPhase::Preparing { step: 0 };
        let history = &admission.history;
        assert!(
            history
                .reserve(
                    super::super::submissions::OperationId::parse(&operation_id).unwrap(),
                    "original".into(),
                    hebbian_contracts::JobSubmissionRecord {
                        request: hebbian_contracts::RecordedJobRequest {
                            program: hebbian_contracts::JobProgram::Source {
                                job: hebbian_contracts::Job {
                                    steps: run.requested_steps.clone()
                                },
                            },
                            expected_revisions: BTreeMap::new(),
                            await_first_admission: false,
                            capture_cameras: vec![],
                            required_cameras: vec![],
                        },
                        request_fingerprint: None,
                        purpose: None,
                        operator: None,
                        demonstration_label: None,
                        trace_context: None,
                    }
                )
                .await
                .unwrap()
        );
        let active = ActiveExecution::new(run);
        let progress = active.progress();
        persist_initial_job(&admission, &progress, 0).await.unwrap();
        let dispatch = persist_dispatch_intent(&admission, &progress, 0, prepared.clone())
            .await
            .unwrap();
        assert!(matches!(
            persist_dispatch_intent(&admission, &progress, 0, prepared).await,
            Err(ExecutionFailure::DispatchNotStarted { step: 0, .. })
        ));
        let reopened =
            JobHistory::open(&directory.path().join("history.sqlite3"), || None).unwrap();
        let recovered = reopened
            .inspect_run(operation_id, "replacement".into())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            recovered.phase,
            JobRunPhase::Stopped {
                failure: ExecutionFailure::AdmissionUnknown { step: 0, .. }
            }
        ));
        assert_eq!(recovered.steps, Vec::<Vec<ArmRecord>>::new());
        handle.fence_prior_submissions();
        let (_cancel, cancellation) = watch::channel(false);
        let result = admit_prepared_step(admission, dispatch, cancellation).await;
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
    async fn continuation_records_a_possible_attempt_when_the_controller_disconnects() {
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
            crate::control_link::Link::for_server(&config, Arc::clone(&motion_authority)).unwrap();
        let mut session = ServerSession::new(BTreeMap::from([("arm".into(), server_arm)]));
        let instance = ControllerInstanceId([1; 16]);
        session.activate(instance).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let admission = admission_for_one_arm(&link.handle(), &motion_authority, &directory);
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
                PersistedDispatchIntent {
                    step: 0,
                    actions: prepared,
                },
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
            let (lineage, uncertain) = continuation_lineage(&prior).unwrap();
            assert_eq!(
                lineage,
                JobContinuation {
                    prior_job_run_id: prior.id,
                    parent_attempted_steps: usize::from(!controller_refuses),
                }
            );
            assert_eq!(uncertain, !controller_refuses);
        }
        link.close();
    }

    #[test]
    fn continuation_requires_a_terminal_parent_and_uses_its_own_history() {
        let (mut parent, record) = pending_sequence_step();
        assert_eq!(
            continuation_lineage(&parent),
            Err(ExecutionRefusal::PriorRunning)
        );
        parent.phase = JobRunPhase::Completed;
        parent.steps.push(vec![ArmRecord {
            arm: "arm".into(),
            record,
        }]);
        parent.continuation = Some(JobContinuation {
            prior_job_run_id: "grandparent".into(),
            parent_attempted_steps: 4,
        });
        assert_eq!(
            continuation_lineage(&parent),
            Ok((
                JobContinuation {
                    prior_job_run_id: parent.id.clone(),
                    parent_attempted_steps: 1,
                },
                false
            ))
        );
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
        registry.install(left);
        registry.install(right);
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
        let step = CompiledStep::SingleArm {
            arm: "arm".into(),
            controller_group: None,
            op: hebbian_contracts::CompiledSingleArmOp::Rehome,
        };
        let arm_records = |record: CommandRecord| {
            vec![ArmRecord {
                arm: "arm".into(),
                record,
            }]
        };
        assert_eq!(
            finish_step(&mut job_run, arm_records(command.clone()), 3, &step,),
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
            finish_step(&mut job_run, arm_records(command.clone()), 3, &step,),
            StepAdvance::Continue
        );
        assert_eq!(job_run.phase, JobRunPhase::Preparing { step: 1 });
        job_run.phase = JobRunPhase::Running { step: 1 };
        let mut after_authority_loss = job_run.clone();
        let late_completion = ExecutionUpdate::StepFinished {
            step: 1,
            records: arm_records(command.clone()),
            step_count: 3,
            commands: step.clone(),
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
                finish_step(&mut execution, arm_records(record), 3, &step,),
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
