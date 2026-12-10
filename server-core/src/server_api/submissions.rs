use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use hebbian_contracts::{
    ArmRecord, CommandAnswer, CommandSubmissionRequest, JobRun, OperationStatus,
};
use tokio::sync::watch;
use uuid::Uuid;

const MAX_RETAINED_SUBMISSIONS: usize = 10_000;

type RequestOutcome<Reply, Failure> = Result<Reply, Failure>;

// INVARIANT: Every started submission publishes an outcome, even if its worker exits early.
pub(super) struct SubmissionCompletion<Reply, Failure> {
    pending: Option<PendingCompletion<Reply, Failure>>,
}

struct PendingCompletion<Reply, Failure> {
    outcome: watch::Sender<Option<RequestOutcome<Reply, Failure>>>,
    failure: Failure,
}

impl<Reply, Failure> SubmissionCompletion<Reply, Failure> {
    pub(super) fn start(
        outcome: watch::Sender<Option<RequestOutcome<Reply, Failure>>>,
        failure: Failure,
        start: impl FnOnce(Self),
    ) -> watch::Receiver<Option<RequestOutcome<Reply, Failure>>> {
        let response = outcome.subscribe();
        start(Self {
            pending: Some(PendingCompletion { outcome, failure }),
        });
        response
    }

    pub(super) fn publish(mut self, result: RequestOutcome<Reply, Failure>) {
        if let Some(pending) = self.pending.take() {
            pending.outcome.send_replace(Some(result));
        }
    }
}

impl<Reply, Failure> Drop for SubmissionCompletion<Reply, Failure> {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.outcome.send_replace(Some(Err(pending.failure)));
        }
    }
}

pub(super) async fn wait_for_outcome<Reply: Clone, Failure: Clone>(
    mut response: watch::Receiver<Option<RequestOutcome<Reply, Failure>>>,
) -> Result<RequestOutcome<Reply, Failure>, watch::error::RecvError> {
    loop {
        if let Some(outcome) = response.borrow_and_update().clone() {
            return Ok(outcome);
        }
        response.changed().await?;
    }
}

#[derive(Clone, PartialEq, serde::Serialize)]
pub(crate) enum JobSubmissionRequest {
    Source(hebbian_contracts::StartJobRequest),
    Continue(hebbian_contracts::ContinueJobRequest),
    Compiled(hebbian_contracts::RunCompiledJobRequest),
}

impl JobSubmissionRequest {
    pub(super) fn purpose(&self) -> &str {
        match self {
            Self::Source(request) => &request.purpose,
            Self::Continue(request) => &request.purpose,
            Self::Compiled(request) => &request.purpose,
        }
    }

    pub(super) fn trace_context(&self) -> Option<hebbian_contracts::JobTraceContext> {
        match self {
            Self::Source(request) => request.trace_context.clone(),
            Self::Continue(request) => request.trace_context.clone(),
            Self::Compiled(request) => request.trace_context.clone(),
        }
    }

    pub(super) fn request_id(&self) -> &str {
        match self {
            Self::Source(request) => &request.request_id,
            Self::Continue(request) => &request.request_id,
            Self::Compiled(request) => &request.request_id,
        }
    }

    pub(super) fn fingerprint(&self) -> serde_json::Result<String> {
        use sha2::{Digest, Sha256};

        let canonical = serde_json::to_vec(self)?;
        Ok(format!("{:x}", Sha256::digest(canonical)))
    }

    pub(super) fn saved_request(&self) -> hebbian_contracts::RecordedJobRequest {
        use hebbian_contracts::RecordedJobRequest;
        match self {
            Self::Source(request) => RecordedJobRequest::Source {
                job: request.job.clone(),
            },
            Self::Compiled(request) => RecordedJobRequest::Compiled {
                compilation_id: request.compilation_id.clone(),
                expected_revisions: request.expected_revisions.clone(),
                continuation: request.continuation.clone(),
            },
            Self::Continue(request) => RecordedJobRequest::Continuation {
                prior_job_run_id: request.prior_job_run_id.clone(),
                remaining: request.remaining.clone(),
            },
        }
    }
}

#[derive(Clone)]
pub(crate) enum JobSubmissionError {
    Unavailable(&'static str),
    Cancelled,
    PreviouslySubmitted,
    InvalidDemonstrationLabel,
    MissingPurpose,
    MissingCompilation,
    IncompatibleCompilation,
    ExecutionRefused(super::executions::ExecutionRefusal),
    CompilationRejected(hebbian_contracts::CompilationDiagnostic),
    Internal(String),
}

type JobOutcome = Option<RequestOutcome<String, JobSubmissionError>>;

struct JobSubmission {
    request: JobSubmissionRequest,
    outcome: watch::Sender<JobOutcome>,
    cancellation: watch::Sender<bool>,
    progress: Weak<watch::Sender<JobRun>>,
    active_step: Option<Vec<ArmRecord>>,
}

impl JobSubmission {
    fn operation_status(&self) -> Option<OperationStatus> {
        let progress = self.progress.upgrade()?;
        let run = progress.borrow();
        let status = match &run.phase {
            hebbian_contracts::JobRunPhase::Running { .. } => match &self.active_step {
                Some(step) if !*self.cancellation.borrow() => OperationStatus::Active {
                    records: step.clone(),
                },
                _ => OperationStatus::Pending,
            },
            hebbian_contracts::JobRunPhase::Canceling { .. } => OperationStatus::Pending,
            hebbian_contracts::JobRunPhase::Completed
            | hebbian_contracts::JobRunPhase::Canceled { .. }
            | hebbian_contracts::JobRunPhase::Stopped { .. } => OperationStatus::Finished {
                records: run.steps.iter().flatten().cloned().collect(),
            },
        };
        Some(status)
    }
}

pub(super) enum JobReservation {
    New {
        outcome: watch::Sender<JobOutcome>,
        cancellation: watch::Sender<bool>,
    },
    Existing(watch::Receiver<JobOutcome>),
    Cancelled,
    Conflict,
    Expired,
    Full,
}

struct SubmissionHistory<T, Id = Uuid> {
    retained: HashMap<Id, T>,
    seen: HashSet<Id>,
}

impl<T, Id> Default for SubmissionHistory<T, Id> {
    fn default() -> Self {
        Self {
            retained: HashMap::new(),
            seen: HashSet::new(),
        }
    }
}

enum ReservationUnavailable {
    Expired,
    Full,
}

impl<T, Id: Copy + Eq + std::hash::Hash> SubmissionHistory<T, Id> {
    fn reserve_slot(
        &mut self,
        id: Id,
        completed: impl Fn(&T) -> bool,
    ) -> Result<Option<&T>, ReservationUnavailable> {
        if self.seen.contains(&id) {
            return self
                .retained
                .get(&id)
                .map(Some)
                .ok_or(ReservationUnavailable::Expired);
        }
        if !self.make_room(completed) {
            return Err(ReservationUnavailable::Full);
        }
        Ok(None)
    }

    fn make_room(&mut self, completed: impl Fn(&T) -> bool) -> bool {
        if self.retained.len() < MAX_RETAINED_SUBMISSIONS {
            return true;
        }
        let completed_id = self
            .retained
            .iter()
            .find_map(|(id, submission)| completed(submission).then_some(*id));
        if let Some(id) = completed_id {
            self.retained.remove(&id);
            true
        } else {
            false
        }
    }

    fn insert(&mut self, id: Id, submission: T) {
        self.seen.insert(id);
        self.retained.insert(id, submission);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubmissionRequest {
    Single(CommandSubmissionRequest),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct OperationId(Uuid);

impl OperationId {
    pub(super) fn parse(value: &str) -> Option<Self> {
        let id = Uuid::parse_str(value).ok()?;
        (id.get_version_num() == 4 && id.get_variant() == uuid::Variant::RFC4122)
            .then_some(Self(id))
    }

    pub(super) fn canonical_string(self) -> String {
        self.0.to_string()
    }
}

pub(super) type Admission = Result<CommandAnswer, CommandOutcomeUnknown>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CommandOutcomeUnknown {
    AdmissionWorker,
    ControllerReplyLost,
    MissingArm(String),
    MissingCompletion(String),
    CompletionWorker(String),
}

impl std::fmt::Display for CommandOutcomeUnknown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AdmissionWorker => {
                formatter.write_str("Command worker failed; outcome is unknown")
            }
            Self::ControllerReplyLost => {
                formatter.write_str("Control loop reply lost; command outcome is unknown")
            }
            Self::MissingArm(arm) => write!(formatter, "Arm {arm} disappeared"),
            Self::MissingCompletion(arm) => {
                write!(formatter, "Completion for arm {arm} is unavailable")
            }
            Self::CompletionWorker(detail) => formatter.write_str(detail),
        }
    }
}

#[derive(Clone)]
pub(super) enum TerminalMotion {
    Finished(Vec<ArmRecord>),
    Refused {
        reason: hebbian_contracts::RejectionReason,
        detail: String,
    },
    CancelledBeforeAdmission,
    OutcomeUnknown(CommandOutcomeUnknown),
}

impl TerminalMotion {
    fn status(&self) -> OperationStatus {
        match self {
            Self::Finished(records) => OperationStatus::Finished {
                records: records.clone(),
            },
            Self::Refused { reason, detail } => OperationStatus::Refused {
                reason: *reason,
                detail: detail.clone(),
            },
            Self::CancelledBeforeAdmission => OperationStatus::CancelledBeforeAdmission,
            Self::OutcomeUnknown(failure) => OperationStatus::OutcomeUnknown {
                detail: failure.to_string(),
            },
        }
    }
}

enum OperationState {
    Pending,
    Active(Vec<ArmRecord>),
    Terminal,
}

struct Operation {
    request: SubmissionRequest,
    admission: watch::Sender<Option<Admission>>,
    completion: watch::Sender<Option<TerminalMotion>>,
    state: OperationState,
}

impl Operation {
    fn finish(&self, result: TerminalMotion) -> OperationState {
        self.completion.send_replace(Some(result));
        OperationState::Terminal
    }
}

enum Submission {
    Operation(Box<Operation>),
    Job(Box<JobSubmission>),
    JobCancelledBeforeArrival,
}

impl Submission {
    fn is_evictable(&self) -> bool {
        match self {
            Self::Operation(operation) => matches!(operation.state, OperationState::Terminal),
            Self::Job(job) => job.outcome.borrow().is_some() && job.progress.strong_count() == 0,
            Self::JobCancelledBeforeArrival => true,
        }
    }
}

#[derive(Clone, Default)]
pub struct Operations {
    entries: Arc<Mutex<SubmissionHistory<Submission, OperationId>>>,
}

// INVARIANT: Only the admission worker can commit its result, including on early exit.
pub(super) struct PendingAdmission {
    operations: Operations,
    id: Option<OperationId>,
}

impl PendingAdmission {
    pub(super) fn complete(mut self, answer: Admission) -> Vec<ArmRecord> {
        self.id
            .take()
            .map_or_else(Vec::new, |id| self.operations.record_admission(id, answer))
    }
}

impl Drop for PendingAdmission {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.operations
                .record_admission(id, Err(CommandOutcomeUnknown::AdmissionWorker));
        }
    }
}

pub(super) enum SubmissionReservation {
    New {
        pending: PendingAdmission,
        response: watch::Receiver<Option<Admission>>,
    },
    Existing(watch::Receiver<Option<Admission>>),
    Conflict,
    Expired,
    Full,
}

impl Operations {
    fn record_admission(&self, id: OperationId, answer: Admission) -> Vec<ArmRecord> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(Submission::Operation(operation)) = entries.retained.get_mut(&id) else {
            return Vec::new();
        };
        let mut unfinished = Vec::new();
        operation.state = match &answer {
            Ok(CommandAnswer::Accepted { records })
                if records.iter().any(|entry| entry.record.is_pending()) =>
            {
                unfinished.clone_from(records);
                OperationState::Active(records.clone())
            }
            Ok(CommandAnswer::Accepted { records }) => {
                operation.finish(TerminalMotion::Finished(records.clone()))
            }
            Ok(CommandAnswer::Refused { reason, detail }) => {
                operation.finish(TerminalMotion::Refused {
                    reason: *reason,
                    detail: detail.clone(),
                })
            }
            Err(detail) => operation.finish(TerminalMotion::OutcomeUnknown(detail.clone())),
        };
        operation.admission.send_replace(Some(answer));
        unfinished
    }

    pub(super) fn motion_finished(
        &self,
        id: OperationId,
        result: Result<Vec<ArmRecord>, CommandOutcomeUnknown>,
    ) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(Submission::Operation(operation)) = entries.retained.get_mut(&id)
            && matches!(operation.state, OperationState::Active(_))
        {
            operation.state = operation.finish(match result {
                Ok(records) => TerminalMotion::Finished(records),
                Err(detail) => TerminalMotion::OutcomeUnknown(detail),
            });
        }
    }

    pub(super) fn status(&self, id: OperationId) -> Option<OperationStatus> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(match entries.retained.get(&id)? {
            Submission::JobCancelledBeforeArrival => OperationStatus::CancelledBeforeAdmission,
            Submission::Job(job) => job.operation_status()?,
            Submission::Operation(operation) => match &operation.state {
                OperationState::Pending => OperationStatus::Pending,
                OperationState::Active(records) => OperationStatus::Active {
                    records: records.clone(),
                },
                OperationState::Terminal => operation.completion.borrow().as_ref()?.status(),
            },
        })
    }

    pub(super) async fn wait_for_completion(&self, id: OperationId) -> Option<TerminalMotion> {
        let mut completion = {
            let entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match entries.retained.get(&id)? {
                Submission::JobCancelledBeforeArrival => {
                    return Some(TerminalMotion::CancelledBeforeAdmission);
                }
                Submission::Operation(operation) => operation.completion.subscribe(),
                Submission::Job(_) => return None,
            }
        };
        let result = completion.wait_for(Option::is_some).await.ok()?;
        result.clone()
    }

    pub(super) fn track_job_admission(&self, id: OperationId, records: Vec<ArmRecord>) {
        self.set_job_admission(id, Some(records));
    }

    pub(super) fn clear_job_admission(&self, id: OperationId) {
        self.set_job_admission(id, None);
    }

    fn set_job_admission(&self, id: OperationId, active_step: Option<Vec<ArmRecord>>) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(Submission::Job(job)) = entries.retained.get_mut(&id) {
            job.active_step = active_step;
        }
    }

    pub(super) fn reserve(
        &self,
        id: OperationId,
        request: SubmissionRequest,
    ) -> SubmissionReservation {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match entries.reserve_slot(id, Submission::is_evictable) {
            Ok(Some(existing)) => {
                return match existing {
                    Submission::Operation(operation) if operation.request == request => {
                        SubmissionReservation::Existing(operation.admission.subscribe())
                    }
                    Submission::Operation(_)
                    | Submission::Job(_)
                    | Submission::JobCancelledBeforeArrival => SubmissionReservation::Conflict,
                };
            }
            Err(ReservationUnavailable::Expired) => return SubmissionReservation::Expired,
            Err(ReservationUnavailable::Full) => return SubmissionReservation::Full,
            Ok(None) => {}
        }
        let (admission, response) = watch::channel(None);
        entries.insert(
            id,
            Submission::Operation(Box::new(Operation {
                request,
                admission,
                completion: watch::channel(None).0,
                state: OperationState::Pending,
            })),
        );
        SubmissionReservation::New {
            pending: PendingAdmission {
                operations: self.clone(),
                id: Some(id),
            },
            response,
        }
    }

    pub(super) fn reserve_job(
        &self,
        id: OperationId,
        request: JobSubmissionRequest,
    ) -> JobReservation {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match entries.reserve_slot(id, Submission::is_evictable) {
            Ok(Some(existing)) => {
                return match existing {
                    Submission::Job(job) if job.request == request => {
                        JobReservation::Existing(job.outcome.subscribe())
                    }
                    Submission::JobCancelledBeforeArrival => JobReservation::Cancelled,
                    Submission::Operation(_) | Submission::Job(_) => JobReservation::Conflict,
                };
            }
            Err(ReservationUnavailable::Expired) => return JobReservation::Expired,
            Err(ReservationUnavailable::Full) => return JobReservation::Full,
            Ok(None) => {}
        }
        let (outcome, _) = watch::channel(None);
        let (cancellation, _) = watch::channel(false);
        entries.insert(
            id,
            Submission::Job(Box::new(JobSubmission {
                request,
                outcome: outcome.clone(),
                cancellation: cancellation.clone(),
                progress: Weak::new(),
                active_step: None,
            })),
        );
        JobReservation::New {
            outcome,
            cancellation,
        }
    }

    pub(super) fn job_completion(&self, id: OperationId) -> Option<watch::Receiver<JobRun>> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Submission::Job(job) = entries.retained.get(&id)? else {
            return None;
        };
        job.progress.upgrade().map(|progress| progress.subscribe())
    }

    pub(super) fn track_job(
        &self,
        id: OperationId,
        progress: &super::executions::ExecutionProgress,
    ) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(Submission::Job(job)) = entries.retained.get_mut(&id) {
            job.progress = progress.downgrade();
        }
    }

    pub(super) fn cancel_job(&self, id: OperationId) -> bool {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match entries.retained.get(&id) {
            Some(Submission::Job(job)) => {
                job.cancellation.send_replace(true);
                if let Some(progress) = job.progress.upgrade() {
                    progress.send_if_modified(|run| {
                        let hebbian_contracts::JobRunPhase::Running { step } = run.phase else {
                            return false;
                        };
                        run.phase = hebbian_contracts::JobRunPhase::Canceling { step };
                        true
                    });
                }
                true
            }
            Some(Submission::JobCancelledBeforeArrival) | None if entries.seen.contains(&id) => {
                true
            }
            Some(_) => false,
            None => {
                if !entries.make_room(Submission::is_evictable) {
                    return false;
                }
                entries.insert(id, Submission::JobCancelledBeforeArrival);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Operations, SubmissionRequest, SubmissionReservation};
    use hebbian_contracts::{
        CommandAnswer, CommandSubmissionRequest, RejectionReason, RobotCommand,
    };
    use uuid::Uuid;

    #[tokio::test]
    async fn a_failed_worker_resolves_the_original_request_and_its_retry() {
        use super::{JobReservation, JobSubmissionRequest, SubmissionCompletion, wait_for_outcome};

        let submissions = Operations::default();
        let request_id = super::OperationId(Uuid::new_v4());
        let request = JobSubmissionRequest::Source(
            serde_json::from_value(serde_json::json!({
                "request_id": request_id.canonical_string(),
                "server_instance_id": Uuid::new_v4(),
                "purpose": "Preserve the result of failed admission",
                "job": {"steps": []}
            }))
            .unwrap(),
        );
        let JobReservation::New { outcome, .. } =
            submissions.reserve_job(request_id, request.clone())
        else {
            panic!("the first submission must reserve the request");
        };
        let response = SubmissionCompletion::start(
            outcome,
            super::JobSubmissionError::Unavailable("Job outcome is unknown"),
            |completion| {
                let worker = tokio::spawn(async move {
                    std::future::pending::<()>().await;
                    completion.publish(Ok("execution".to_owned()));
                });
                worker.abort();
            },
        );
        let JobReservation::Existing(retry) = submissions.reserve_job(request_id, request) else {
            panic!("the retry must follow the same request");
        };
        for response in [response, retry] {
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                wait_for_outcome(response),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(matches!(
                outcome,
                Err(super::JobSubmissionError::Unavailable(
                    "Job outcome is unknown"
                ))
            ));
        }
    }

    #[test]
    fn retries_share_the_original_result_and_different_payloads_conflict() {
        let submissions = Operations::default();
        let id = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let request = CommandSubmissionRequest {
            operation_id: id.to_string(),
            server_instance_id: "22222222-2222-4222-8222-222222222222".into(),
            arm: "left".into(),
            command: RobotCommand::Stop,
            expected_revision: None,
            trace_context: None,
        };
        let SubmissionReservation::New { pending, .. } = submissions.reserve(
            super::OperationId(id),
            SubmissionRequest::Single(request.clone()),
        ) else {
            panic!("first submission must be new");
        };
        let SubmissionReservation::Existing(receiver) = submissions.reserve(
            super::OperationId(id),
            SubmissionRequest::Single(request.clone()),
        ) else {
            panic!("retry must follow the original");
        };
        let outcome = CommandAnswer::Refused {
            reason: RejectionReason::ArmBusy,
            detail: "busy".into(),
        };
        pending.complete(Ok(outcome.clone()));
        assert_eq!(*receiver.borrow(), Some(Ok(outcome.clone())));
        let SubmissionReservation::Existing(later) = submissions.reserve(
            super::OperationId(id),
            SubmissionRequest::Single(request.clone()),
        ) else {
            panic!("completed retry must follow the original");
        };
        assert_eq!(*later.borrow(), Some(Ok(outcome)));
        let mut changed = request;
        changed.arm = "right".into();
        assert!(matches!(
            submissions.reserve(super::OperationId(id), SubmissionRequest::Single(changed)),
            SubmissionReservation::Conflict
        ));
    }

    #[test]
    fn an_abandoned_admission_is_terminal_for_retries_and_status() {
        let submissions = Operations::default();
        let id = Uuid::new_v4();
        let operation = super::OperationId(id);
        let request = SubmissionRequest::Single(CommandSubmissionRequest {
            operation_id: id.to_string(),
            server_instance_id: Uuid::new_v4().to_string(),
            arm: "left".into(),
            command: RobotCommand::Enable,
            expected_revision: None,
            trace_context: None,
        });
        let SubmissionReservation::New {
            pending, response, ..
        } = submissions.reserve(operation, request.clone())
        else {
            panic!("first submission must be new");
        };
        drop(pending);
        let Some(hebbian_contracts::OperationStatus::OutcomeUnknown { detail }) =
            submissions.status(operation)
        else {
            panic!("the abandoned operation must be terminal");
        };
        let SubmissionReservation::Existing(retry) = submissions.reserve(operation, request) else {
            panic!("retry must follow the original");
        };
        let failure = super::CommandOutcomeUnknown::AdmissionWorker;
        assert_eq!(detail, failure.to_string());
        assert_eq!(*response.borrow(), Some(Err(failure.clone())));
        assert_eq!(*retry.borrow(), Some(Err(failure)));
    }

    #[test]
    fn completed_command_outcomes_can_be_evicted_without_reexecuting_old_ids() {
        let submissions = Operations::default();
        let mut requests = Vec::new();
        for _ in 0..=super::MAX_RETAINED_SUBMISSIONS {
            let id = Uuid::new_v4();
            let request = CommandSubmissionRequest {
                operation_id: id.to_string(),
                server_instance_id: Uuid::nil().to_string(),
                arm: "left".into(),
                command: RobotCommand::Stop,
                expected_revision: None,
                trace_context: None,
            };
            let SubmissionReservation::New { pending, .. } = submissions.reserve(
                super::OperationId(id),
                SubmissionRequest::Single(request.clone()),
            ) else {
                panic!(
                    "new commands must remain available after completed outcomes fill the cache"
                );
            };
            pending.complete(Err(super::CommandOutcomeUnknown::AdmissionWorker));
            requests.push((id, request));
        }
        assert!(requests.into_iter().any(|(id, request)| matches!(
            submissions.reserve(super::OperationId(id), SubmissionRequest::Single(request)),
            SubmissionReservation::Expired
        )));
    }
}
