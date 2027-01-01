use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, Weak};

use hebbian_contracts::{
    CommandAnswer, CommandSubmissionRequest, ControlGroupRecord, JobRun, OperationStatus,
    SubmitJobRunRequest,
};
use tokio::sync::watch;
use uuid::Uuid;

use super::{JobError, JobRuntime};
use hebbian_rua_controller::sync::LockUnpoisoned;

pub(super) const MAX_RETAINED_SUBMISSIONS: usize = 10_000;
const MAX_EARLY_JOB_CANCELLATIONS: usize = 1024;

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

pub(super) fn job_request_fingerprint(request: &SubmitJobRunRequest) -> serde_json::Result<String> {
    use sha2::{Digest, Sha256};

    let mut canonical_request = request.clone();
    canonical_request.server_instance_id.clear();
    let canonical = serde_json::to_vec(&canonical_request)?;
    Ok(hex::encode(Sha256::digest(canonical)))
}

type JobOutcome = Option<RequestOutcome<String, JobError>>;

struct JobSubmission {
    request: Arc<SubmitJobRunRequest>,
    outcome: watch::Sender<JobOutcome>,
    cancellation: watch::Sender<bool>,
    progress: Weak<watch::Sender<JobRun>>,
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

#[derive(Default)]
struct SubmissionHistory {
    retained: HashMap<OperationId, Submission>,
    retention_order: VecDeque<OperationId>,
    expired: HashSet<OperationId>,
    expiration_order: VecDeque<OperationId>,
    early_job_cancellations: VecDeque<OperationId>,
}

enum ReservationUnavailable {
    Expired,
    Full,
}

impl SubmissionHistory {
    fn reserve_slot(
        &mut self,
        id: OperationId,
    ) -> Result<Option<&Submission>, ReservationUnavailable> {
        if self.retained.contains_key(&id) {
            return Ok(self.retained.get(&id));
        }
        if self.expired.contains(&id) {
            return Err(ReservationUnavailable::Expired);
        }
        if !self.make_room() {
            return Err(ReservationUnavailable::Full);
        }
        Ok(None)
    }

    fn make_room(&mut self) -> bool {
        if self.retained.len() < MAX_RETAINED_SUBMISSIONS {
            return true;
        }
        let Some(index) = self
            .retention_order
            .iter()
            .position(|id| self.retained.get(id).is_some_and(Submission::is_evictable))
        else {
            return false;
        };
        let Some((id, _)) = self.remove_at(index) else {
            return false;
        };
        if self.expiration_order.len() == MAX_RETAINED_SUBMISSIONS
            && let Some(expired) = self.expiration_order.pop_front()
        {
            self.expired.remove(&expired);
        }
        self.expiration_order.push_back(id);
        self.expired.insert(id);
        true
    }

    fn remove_at(&mut self, index: usize) -> Option<(OperationId, Submission)> {
        let id = self.retention_order.remove(index)?;
        self.retained.remove_entry(&id)
    }

    fn reject_claim(&mut self, id: OperationId, failure: AdmissionFailure) {
        if !matches!(self.retained.get(&id), Some(Submission::Operation(_))) {
            return;
        }
        if let Some(index) = self
            .retention_order
            .iter()
            .position(|retained| *retained == id)
            && let Some((_, Submission::Operation(operation))) = self.remove_at(index)
        {
            operation.admission.send_replace(Some(Err(failure)));
        }
    }

    fn insert(&mut self, id: OperationId, submission: Submission) {
        self.retention_order.push_back(id);
        self.retained.insert(id, submission);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct OperationId(Uuid);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestError {
    InvalidOperationId,
    InstanceChanged,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidOperationId => "Expected a UUID v4 operation ID",
            Self::InstanceChanged => "Server instance changed; request outcome is unknown",
        })
    }
}

impl JobRuntime {
    pub(super) fn require_server_instance(&self, id: &str) -> Result<(), RequestError> {
        if self.instance_id == id {
            Ok(())
        } else {
            Err(RequestError::InstanceChanged)
        }
    }
}

impl std::str::FromStr for OperationId {
    type Err = RequestError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or(RequestError::InvalidOperationId)
    }
}

impl TryFrom<&str> for OperationId {
    type Error = RequestError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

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
pub(super) type AdmissionResponse = Result<CommandAnswer, AdmissionFailure>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AdmissionFailure {
    AssignmentUnavailable(&'static str),
    SessionRequired(String),
    Expired,
    LedgerUnavailable,
    OutcomeUnknown(CommandOutcomeUnknown),
}

#[derive(Default)]
pub(super) struct ControlIdLedger(Mutex<ControlIdLedgerState>);

#[derive(Default)]
struct ControlIdLedgerState {
    database: Option<ControlIdDatabase>,
    unavailable: bool,
}

#[derive(Clone, Copy)]
pub(super) enum ControlIdLedgerHealth {
    Recovered,
    Failed,
}

struct ControlIdDatabase {
    connection: rusqlite::Connection,
    _directory: tempfile::TempDir,
}

impl ControlIdDatabase {
    fn open() -> anyhow::Result<Self> {
        // WHY: Server instance IDs reject requests from earlier processes, so the ledger
        // can be deleted with the instance while preserving IDs through cache eviction.
        let directory = tempfile::tempdir()?;
        let connection = rusqlite::Connection::open(directory.path().join("controls.sqlite3"))?;
        connection.execute_batch(
            "PRAGMA synchronous = FULL;
             CREATE TABLE consumed_controls (id BLOB PRIMARY KEY NOT NULL) WITHOUT ROWID;",
        )?;
        Ok(Self {
            connection,
            _directory: directory,
        })
    }
}

impl ControlIdLedger {
    pub(super) fn claim(
        &self,
        id: OperationId,
        health_changed: impl FnOnce(ControlIdLedgerHealth),
    ) -> anyhow::Result<bool> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = state.claim(id);
        // INVARIANT: Apply health transitions in database order before another claim starts.
        if result.is_err() && !state.unavailable {
            state.unavailable = true;
            health_changed(ControlIdLedgerHealth::Failed);
        } else if matches!(result, Ok(true)) && state.unavailable {
            state.unavailable = false;
            health_changed(ControlIdLedgerHealth::Recovered);
        }
        result
    }

    #[cfg(test)]
    pub(super) fn set_read_only(&self, read_only: bool) {
        let mut state = self.0.lock().unwrap();
        let database = state
            .database
            .get_or_insert_with(|| ControlIdDatabase::open().unwrap());
        database
            .connection
            .pragma_update(None, "query_only", read_only)
            .unwrap();
    }
}

impl ControlIdLedgerState {
    fn claim(&mut self, id: OperationId) -> anyhow::Result<bool> {
        let database = match &mut self.database {
            Some(database) => database,
            empty @ None => empty.insert(ControlIdDatabase::open()?),
        };
        Ok(database.connection.execute(
            "INSERT INTO consumed_controls (id) VALUES (?1) ON CONFLICT(id) DO NOTHING",
            [id.0.as_bytes().as_slice()],
        )? == 1)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandOutcomeUnknown {
    AdmissionWorker,
    ControllerReplyLost,
    MissingControlGroup(String),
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
            Self::MissingControlGroup(control_group) => {
                write!(formatter, "Control group {control_group} disappeared")
            }
            Self::MissingCompletion(control_group) => {
                write!(
                    formatter,
                    "Completion for control group {control_group} is unavailable"
                )
            }
            Self::CompletionWorker(detail) => formatter.write_str(detail),
        }
    }
}

#[derive(Clone)]
pub(super) enum TerminalMotion {
    Finished(Vec<ControlGroupRecord>),
    Refused {
        reason: hebbian_contracts::RejectionReason,
        detail: String,
    },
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
            Self::OutcomeUnknown(failure) => OperationStatus::OutcomeUnknown {
                detail: failure.to_string(),
            },
        }
    }
}

enum OperationState {
    Pending,
    Active(Vec<ControlGroupRecord>),
    Terminal,
}

struct Operation {
    request: CommandSubmissionRequest,
    admission: watch::Sender<Option<AdmissionResponse>>,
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
}

impl Submission {
    fn is_evictable(&self) -> bool {
        match self {
            Self::Operation(operation) => matches!(operation.state, OperationState::Terminal),
            Self::Job(job) => job.outcome.borrow().is_some() && job.progress.strong_count() == 0,
        }
    }
}

#[derive(Clone, Default)]
pub struct Operations {
    history: Arc<Mutex<SubmissionHistory>>,
}

// INVARIANT: Only the admission worker can commit its result, including on early exit.
pub(super) struct PendingAdmission {
    operations: Operations,
    id: Option<OperationId>,
}

impl PendingAdmission {
    pub(super) fn reject_claim(mut self, failure: AdmissionFailure) {
        if let Some(id) = self.id.take() {
            self.operations.reject_claim(id, failure);
        }
    }

    pub(super) fn complete(mut self, answer: Admission) -> Vec<ControlGroupRecord> {
        self.id
            .take()
            .map_or_default(|id| self.operations.record_admission(id, answer))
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
        response: watch::Receiver<Option<AdmissionResponse>>,
    },
    Existing(watch::Receiver<Option<AdmissionResponse>>),
    Conflict,
    Expired,
    Full,
}

impl Operations {
    pub(super) fn has_unfinished_work(&self) -> bool {
        self.history
            .lock_unpoisoned()
            .retained
            .values()
            .any(|submission| match submission {
                Submission::Operation(operation) => {
                    !matches!(operation.state, OperationState::Terminal)
                }
                Submission::Job(job) => {
                    job.outcome.borrow().is_none()
                        || job
                            .progress
                            .upgrade()
                            .is_some_and(|progress| progress.borrow().phase.is_active())
                }
            })
    }

    fn reject_claim(&self, id: OperationId, failure: AdmissionFailure) {
        self.history.lock_unpoisoned().reject_claim(id, failure);
    }

    fn record_admission(&self, id: OperationId, answer: Admission) -> Vec<ControlGroupRecord> {
        let mut entries = self.history.lock_unpoisoned();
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
        operation
            .admission
            .send_replace(Some(answer.map_err(AdmissionFailure::OutcomeUnknown)));
        unfinished
    }

    pub(super) fn motion_finished(
        &self,
        id: OperationId,
        result: Result<Vec<ControlGroupRecord>, CommandOutcomeUnknown>,
    ) {
        let mut entries = self.history.lock_unpoisoned();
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
        let entries = self.history.lock_unpoisoned();
        Some(match entries.retained.get(&id)? {
            Submission::Job(_) => return None,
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
            let entries = self.history.lock_unpoisoned();
            match entries.retained.get(&id)? {
                Submission::Operation(operation) => operation.completion.subscribe(),
                Submission::Job(_) => return None,
            }
        };
        let result = completion.wait_for(Option::is_some).await.ok()?;
        result.clone()
    }

    pub(super) fn reserve(
        &self,
        id: OperationId,
        request: CommandSubmissionRequest,
    ) -> SubmissionReservation {
        let mut entries = self.history.lock_unpoisoned();
        match entries.reserve_slot(id) {
            Ok(Some(existing)) => {
                return match existing {
                    Submission::Operation(operation) if operation.request == request => {
                        SubmissionReservation::Existing(operation.admission.subscribe())
                    }
                    Submission::Operation(_) | Submission::Job(_) => {
                        SubmissionReservation::Conflict
                    }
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

    pub(super) fn job_completion(&self, id: OperationId) -> Option<watch::Receiver<JobRun>> {
        let entries = self.history.lock_unpoisoned();
        let Submission::Job(job) = entries.retained.get(&id)? else {
            return None;
        };
        job.progress.upgrade().map(|progress| progress.subscribe())
    }

    pub(super) fn track_job(
        &self,
        id: OperationId,
        progress: &super::execution_registry::ExecutionProgress,
    ) {
        let mut entries = self.history.lock_unpoisoned();
        if let Some(Submission::Job(job)) = entries.retained.get_mut(&id) {
            job.progress = progress.downgrade();
        }
    }

    pub(super) fn reserve_job(
        &self,
        id: OperationId,
        request: Arc<SubmitJobRunRequest>,
    ) -> JobReservation {
        self.history.lock_unpoisoned().reserve_job(id, request)
    }

    pub(super) fn cancel_job(&self, id: OperationId) -> bool {
        self.history.lock_unpoisoned().cancel_job(id)
    }
}

impl SubmissionHistory {
    fn reserve_job(
        &mut self,
        id: OperationId,
        request: Arc<SubmitJobRunRequest>,
    ) -> JobReservation {
        if self.early_job_cancellations.contains(&id) {
            return JobReservation::Cancelled;
        }
        match self.reserve_slot(id) {
            Ok(Some(existing)) => {
                return match existing {
                    Submission::Job(job) if job.request == request => {
                        JobReservation::Existing(job.outcome.subscribe())
                    }
                    Submission::Operation(_) | Submission::Job(_) => JobReservation::Conflict,
                };
            }
            Err(ReservationUnavailable::Expired) => return JobReservation::Expired,
            Err(ReservationUnavailable::Full) => return JobReservation::Full,
            Ok(None) => {}
        }
        let (outcome, _) = watch::channel(None);
        let (cancellation, _) = watch::channel(false);
        self.insert(
            id,
            Submission::Job(Box::new(JobSubmission {
                request,
                outcome: outcome.clone(),
                cancellation: cancellation.clone(),
                progress: Weak::new(),
            })),
        );
        JobReservation::New {
            outcome,
            cancellation,
        }
    }

    fn cancel_job(&mut self, id: OperationId) -> bool {
        match self.retained.get(&id) {
            Some(Submission::Job(job)) => {
                job.cancellation.send_replace(true);
                true
            }
            Some(Submission::Operation(_)) => false,
            None => {
                if !self.expired.contains(&id) && !self.early_job_cancellations.contains(&id) {
                    if self.early_job_cancellations.len() == MAX_EARLY_JOB_CANCELLATIONS {
                        self.early_job_cancellations.pop_front();
                    }
                    self.early_job_cancellations.push_back(id);
                }
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Operations, SubmissionReservation};
    use hebbian_contracts::{
        CommandAnswer, CommandSubmissionRequest, ControlCommand, RejectionReason,
    };
    use uuid::Uuid;

    #[tokio::test]
    async fn a_failed_worker_resolves_the_original_request_and_its_retry() {
        use super::{JobReservation, SubmissionCompletion, wait_for_outcome};
        use hebbian_contracts::SubmitJobRunRequest;
        use std::sync::Arc;

        let submissions = Operations::default();
        let request_id = super::OperationId(Uuid::new_v4());
        let request: SubmitJobRunRequest = serde_json::from_value(serde_json::json!({
            "request_id": request_id.canonical_string(),
            "server_instance_id": "instance",
            "purpose": "Preserve the result of failed admission",
            "program": {"kind": "source", "job": {"steps": []}}
        }))
        .unwrap();
        let request = Arc::new(request);
        let JobReservation::New { outcome, .. } =
            submissions.reserve_job(request_id, Arc::clone(&request))
        else {
            panic!("the first submission must reserve the request");
        };
        let response = SubmissionCompletion::start(
            outcome,
            super::JobError::Unavailable("Job outcome is unknown"),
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
                Err(super::JobError::Unavailable("Job outcome is unknown"))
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
            control_group: "left".into(),
            command: ControlCommand::Stop,
            expected_revision: None,
            trace_context: None,
        };
        let SubmissionReservation::New { pending, .. } =
            submissions.reserve(super::OperationId(id), request.clone())
        else {
            panic!("first submission must be new");
        };
        let SubmissionReservation::Existing(receiver) =
            submissions.reserve(super::OperationId(id), request.clone())
        else {
            panic!("retry must follow the original");
        };
        let outcome = CommandAnswer::Refused {
            reason: RejectionReason::ControlGroupBusy,
            detail: "busy".into(),
        };
        pending.complete(Ok(outcome.clone()));
        assert_eq!(*receiver.borrow(), Some(Ok(outcome.clone())));
        let SubmissionReservation::Existing(later) =
            submissions.reserve(super::OperationId(id), request.clone())
        else {
            panic!("completed retry must follow the original");
        };
        assert_eq!(*later.borrow(), Some(Ok(outcome)));
        let mut changed = request;
        changed.control_group = "right".into();
        assert!(matches!(
            submissions.reserve(super::OperationId(id), changed),
            SubmissionReservation::Conflict
        ));
    }

    #[test]
    fn an_abandoned_admission_is_terminal_for_retries_and_status() {
        let submissions = Operations::default();
        let id = Uuid::new_v4();
        let operation = super::OperationId(id);
        let request = CommandSubmissionRequest {
            operation_id: id.to_string(),
            server_instance_id: Uuid::new_v4().to_string(),
            control_group: "left".into(),
            command: ControlCommand::Enable,
            expected_revision: None,
            trace_context: None,
        };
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
        let failure = super::AdmissionFailure::OutcomeUnknown(failure);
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
                control_group: "left".into(),
                command: ControlCommand::Stop,
                expected_revision: None,
                trace_context: None,
            };
            let SubmissionReservation::New { pending, .. } =
                submissions.reserve(super::OperationId(id), request.clone())
            else {
                panic!(
                    "new commands must remain available after completed outcomes fill the cache"
                );
            };
            pending.complete(Err(super::CommandOutcomeUnknown::AdmissionWorker));
            requests.push((id, request));
        }
        let (oldest, request) = requests.remove(0);
        assert!(matches!(
            submissions.reserve(super::OperationId(oldest), request),
            SubmissionReservation::Expired
        ));
    }
}
