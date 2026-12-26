use hebbian_contracts::{
    Command, CommandAnswer, CommandRecord, CommandSubmissionRequest, ControlCommand,
    ControlGroupRecord, Interlock,
};
use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::oneshot;

use hebbian_rua_controller::control_group::{Rejection, rejection};
use hebbian_rua_controller::control_link::{LinkHandle, SubmissionAuthority};

use super::admission::{AdmissionClosed, AdmissionState};
use super::submissions::{
    Admission, AdmissionFailure, AdmissionResponse, CommandOutcomeUnknown, ControlIdLedgerHealth,
    OperationId, PendingAdmission, SubmissionReservation, TerminalMotion, wait_for_outcome,
};
use super::{JobRuntime, RequestError, SubmissionContext};

#[derive(Debug)]
pub enum CommandError {
    Request(RequestError),
    NotRetained(String),
    Refused(String),
    StateUnavailable,
    ControlGroupsUnavailable,
    AssignmentUnavailable(&'static str),
    SessionRequired(String),
    AdmissionUnavailable,
    Conflict,
    Expired,
    Full,
    OutcomeLost,
    LedgerUnavailable,
    CommandOutcome(CommandOutcomeUnknown),
}

impl From<AdmissionClosed> for CommandError {
    fn from(_: AdmissionClosed) -> Self {
        Self::AdmissionUnavailable
    }
}

impl From<RequestError> for CommandError {
    fn from(error: RequestError) -> Self {
        Self::Request(error)
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request(error) => error.fmt(formatter),
            Self::NotRetained(id) => write!(formatter, "Operation {id} is not retained"),
            Self::Refused(detail) | Self::SessionRequired(detail) => formatter.write_str(detail),
            Self::StateUnavailable => formatter.write_str("Server state is unavailable"),
            Self::ControlGroupsUnavailable => {
                formatter.write_str("Robot control groups are not ready")
            }
            Self::AssignmentUnavailable(detail) => formatter.write_str(detail),
            Self::AdmissionUnavailable => formatter.write_str("Server admission is unavailable"),
            Self::Conflict => {
                formatter.write_str("Request ID already used for a different command")
            }
            Self::Expired => formatter.write_str("Request outcome is no longer retained"),
            Self::Full => formatter.write_str("Too many command submissions are still in flight"),
            Self::OutcomeLost => formatter.write_str("Command outcome is unknown"),
            Self::LedgerUnavailable => {
                formatter.write_str("Control request history is unavailable")
            }
            Self::CommandOutcome(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for CommandError {}

impl JobRuntime {
    pub async fn submit_command(
        self: &Arc<Self>,
        input: CommandSubmissionRequest,
    ) -> Result<CommandAnswer, CommandError> {
        self.submit_command_with_context(input, SubmissionContext::default())
            .await
    }

    pub(crate) async fn submit_command_with_context(
        self: &Arc<Self>,
        input: CommandSubmissionRequest,
        context: SubmissionContext,
    ) -> Result<CommandAnswer, CommandError> {
        if self.is_shutting_down() {
            return Err(CommandError::AssignmentUnavailable(super::SHUTTING_DOWN));
        }
        self.require_server_instance(&input.server_instance_id)?;
        let id = OperationId::try_from(input.operation_id.as_str())?;
        admit_command(Arc::clone(self), id, input, context).await
    }

    pub async fn operation_status(
        &self,
        id: &str,
    ) -> Result<hebbian_contracts::OperationStatus, CommandError> {
        self.admission
            .operation_status(OperationId::try_from(id)?)
            .await?
            .ok_or_else(|| CommandError::NotRetained(id.to_owned()))
    }

    pub async fn wait_operation(
        &self,
        id: &str,
        instance_id: &str,
        timeout: std::time::Duration,
    ) -> Result<Option<hebbian_contracts::OperationCompletion>, CommandError> {
        self.require_server_instance(instance_id)?;
        let completion = self
            .admission
            .operation_completion(OperationId::try_from(id)?)
            .await?;
        let result = tokio::time::timeout(timeout, async {
            let outcome = completion
                .await
                .ok_or_else(|| CommandError::NotRetained(id.to_owned()))?;
            let records = match outcome {
                TerminalMotion::Finished(records) => records,
                TerminalMotion::Refused { detail, .. } => {
                    return Err(CommandError::Refused(detail));
                }
                TerminalMotion::OutcomeUnknown(error) => {
                    return Err(CommandError::CommandOutcome(error));
                }
            };
            let sequence = self
                .events
                .state_reflecting(&records)
                .await
                .ok_or(CommandError::StateUnavailable)?;
            Ok(hebbian_contracts::OperationCompletion {
                records,
                state_sequence: sequence.to_string(),
            })
        })
        .await;
        result.ok().transpose()
    }

    // ROBOT-SAFETY: Disable, stop and fault recovery never need a session.
    async fn admits(
        &self,
        command: ControlCommand,
        context: &SubmissionContext,
    ) -> Result<(), AdmissionFailure> {
        match command {
            ControlCommand::Enable => {
                // WHY: A client cannot connect while the robot is unavailable, so
                // report that first.
                self.ensure_assignment_ready()
                    .await
                    .map_err(AdmissionFailure::AssignmentUnavailable)?;
                return self
                    .ensure_connected(context)
                    .map_err(AdmissionFailure::SessionRequired);
            }
            ControlCommand::ApproveRecovery => self.ensure_current_assignment().await,
            ControlCommand::Disable { .. } | ControlCommand::Stop | ControlCommand::ClearFault => {
                Ok(())
            }
        }
        .map_err(AdmissionFailure::AssignmentUnavailable)
    }
}

type CommandSubmissionOutcome = Option<AdmissionResponse>;

fn follow_or_start_submission(
    reservation: SubmissionReservation,
    start: impl FnOnce(PendingAdmission),
) -> Result<tokio::sync::watch::Receiver<CommandSubmissionOutcome>, CommandError> {
    match reservation {
        SubmissionReservation::Conflict => Err(CommandError::Conflict),
        SubmissionReservation::Expired => Err(CommandError::Expired),
        SubmissionReservation::Full => Err(CommandError::Full),
        SubmissionReservation::Existing(response) => Ok(response),
        SubmissionReservation::New { pending, response } => {
            start(pending);
            Ok(response)
        }
    }
}

type CommandAdmission =
    Result<(String, oneshot::Receiver<Result<CommandRecord, Rejection>>), Rejection>;

async fn command_submission_outcome(
    admitted: Result<CommandAdmission, AdmissionClosed>,
) -> Admission {
    let (control_group, reply) = match admitted {
        Err(_) => return Err(CommandOutcomeUnknown::AdmissionWorker),
        Ok(Err(Rejection { reason, detail })) => {
            return Ok(CommandAnswer::Refused { reason, detail });
        }
        Ok(Ok(pending)) => pending,
    };
    match reply.await {
        Ok(Ok(record)) => Ok(CommandAnswer::Accepted {
            records: vec![ControlGroupRecord {
                control_group,
                record,
            }],
        }),
        Ok(Err(error)) => Ok(CommandAnswer::Refused {
            reason: error.reason,
            detail: error.detail,
        }),
        Err(_) => Err(CommandOutcomeUnknown::ControllerReplyLost),
    }
}

async fn admit_command(
    server: Arc<JobRuntime>,
    id: OperationId,
    mut input: CommandSubmissionRequest,
    context: SubmissionContext,
) -> Result<CommandAnswer, CommandError> {
    let links = server
        .control_groups()
        .ok_or(CommandError::ControlGroupsUnavailable)?
        .clone();
    let request = input.clone();
    // INVARIANT: A retry can arrive in a different span without changing the reserved request.
    input.trace_context = input.trace_context.or(context.trace.clone());
    let generation = submission_generation(&links, &input.control_group);
    // INVARIANT: Fence the original request before any wait. Only a new
    // submission needs authority, so retained replies survive a disconnect.
    let command = input.command;
    let response = server
        .admission
        .clone()
        .with_operations(move |operations| {
            let reservation = operations.reserve(id, request);
            follow_or_start_submission(reservation, |pending| {
                tokio::spawn(async move {
                    if let Err(failure) = server.admits(command, &context).await {
                        let _ = server
                            .admission
                            .decide(move |_| pending.reject_claim(failure))
                            .await;
                        return;
                    }
                    // INVARIANT: Consume the ID before any controller work can be enqueued.
                    let admitted = match claim_control_id(&server, id, links.clone()).await {
                        Ok(Err(failure)) => {
                            let _ = server
                                .admission
                                .decide(move |_| pending.reject_claim(failure))
                                .await;
                            return;
                        }
                        Ok(Ok(())) => start_command(&server, &links, generation, input).await,
                        Err(closed) => Err(closed),
                    };
                    let outcome = command_submission_outcome(admitted).await;
                    let Ok(unfinished) = server
                        .admission
                        .decide(move |_| pending.complete(outcome))
                        .await
                    else {
                        return;
                    };
                    if !unfinished.is_empty()
                        && let Some(links) = server.control_groups()
                    {
                        let result = await_motion_completion(links, unfinished).await;
                        let _ = server
                            .admission
                            .with_operations(move |operations| {
                                operations.motion_finished(id, result);
                            })
                            .await;
                    }
                });
            })
        })
        .await??;
    wait_for_outcome(response)
        .await
        .map_err(|_| CommandError::OutcomeLost)?
        .map_err(|failure| match failure {
            AdmissionFailure::AssignmentUnavailable(reason) => {
                CommandError::AssignmentUnavailable(reason)
            }
            AdmissionFailure::SessionRequired(reason) => CommandError::SessionRequired(reason),
            AdmissionFailure::Expired => CommandError::Expired,
            AdmissionFailure::LedgerUnavailable => CommandError::LedgerUnavailable,
            AdmissionFailure::OutcomeUnknown(error) => CommandError::CommandOutcome(error),
        })
}

fn submission_generation(
    links: &BTreeMap<String, LinkHandle>,
    control_group: &str,
) -> Vec<hebbian_rua_controller::motion_authority::GenerationTicket> {
    links
        .get(control_group)
        .into_iter()
        .map(LinkHandle::submission_generation)
        .collect()
}

async fn claim_control_id(
    server: &JobRuntime,
    id: OperationId,
    links: BTreeMap<String, LinkHandle>,
) -> Result<Result<(), AdmissionFailure>, AdmissionClosed> {
    let ledger = Arc::clone(&server.control_ids);
    tokio::task::spawn_blocking(move || {
        match ledger.claim(id, |health| apply_control_ledger_health(&links, health)) {
            Ok(true) => Ok(()),
            Ok(false) => Err(AdmissionFailure::Expired),
            Err(error) => {
                tracing::error!(%error, "Cannot claim control request ID");
                Err(AdmissionFailure::LedgerUnavailable)
            }
        }
    })
    .await
    .map_err(|_| AdmissionClosed)
}

async fn start_command(
    server: &Arc<JobRuntime>,
    links: &BTreeMap<String, LinkHandle>,
    mut generation: Vec<hebbian_rua_controller::motion_authority::GenerationTicket>,
    input: CommandSubmissionRequest,
) -> Result<CommandAdmission, AdmissionClosed> {
    if matches!(
        input.command,
        ControlCommand::Disable { immediately: false }
    ) && let Some(ticket) = generation.pop()
    {
        generation = match server.return_home_before_disable(&input, ticket).await {
            Ok(ticket) => vec![ticket],
            Err(refusal) => return Ok(Err(refusal)),
        };
    }
    match prepare_single_command(links, generation, input) {
        Ok(commit) => server.admission.decide(commit).await,
        Err(refusal) => Ok(Err(refusal)),
    }
}

fn apply_control_ledger_health(
    links: &BTreeMap<String, LinkHandle>,
    health: ControlIdLedgerHealth,
) {
    match health {
        ControlIdLedgerHealth::Failed => {
            for link in links.values() {
                link.raise_interlock(Interlock::ControlLedgerUnavailable);
            }
            // ROBOT-SAFETY: A write failure triggers an independent stop for every control group.
            // Never forward a command whose request ID could not be claimed.
            for (control_group, link) in links {
                if let Err(error) = link.interrupt(None) {
                    tracing::error!(%control_group, detail = %error.detail, "Cannot queue control history safety stop");
                }
            }
        }
        ControlIdLedgerHealth::Recovered => {
            for link in links.values() {
                link.clear_interlocks(|interlock| {
                    *interlock == Interlock::ControlLedgerUnavailable
                });
            }
        }
    }
}

async fn await_motion_completion(
    links: &BTreeMap<String, LinkHandle>,
    mut records: Vec<ControlGroupRecord>,
) -> Result<Vec<ControlGroupRecord>, CommandOutcomeUnknown> {
    // WHY: Each wait registers with the link that owns terminal controller records.
    // Register every member concurrently so a short move's outcome survives a
    // longer move on another control group.
    let mut completions = tokio::task::JoinSet::new();
    for (index, entry) in records
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.record.is_pending())
    {
        let link = links.get(&entry.control_group).cloned().ok_or_else(|| {
            CommandOutcomeUnknown::MissingControlGroup(entry.control_group.clone())
        })?;
        let control_group = entry.control_group.clone();
        let command_id = entry.record.command_id.clone();
        completions.spawn(async move {
            let record = link
                .await_completion(command_id)
                .await
                .ok_or(CommandOutcomeUnknown::MissingCompletion(control_group))?;
            Ok::<_, CommandOutcomeUnknown>((index, record))
        });
    }
    while let Some(completion) = completions.join_next().await {
        let (index, record) = completion
            .map_err(|error| CommandOutcomeUnknown::CompletionWorker(error.to_string()))??;
        records[index].record = record;
    }
    Ok(records)
}

fn prepare_single_command(
    links: &BTreeMap<String, LinkHandle>,
    generation: Vec<hebbian_rua_controller::motion_authority::GenerationTicket>,
    input: CommandSubmissionRequest,
) -> Result<impl FnOnce(&mut AdmissionState) -> CommandAdmission + use<>, Rejection> {
    let link = links
        .get(&input.control_group)
        .ok_or(rejection(
            hebbian_contracts::RejectionReason::InvalidTarget,
            "Unknown control group".to_owned(),
        ))?
        .clone();
    if matches!(
        input.command,
        ControlCommand::Enable | ControlCommand::ApproveRecovery
    ) && super::compiled_jobs::motion_strategy(&link)
        == hebbian_contracts::MotionStrategy::ObservationOnly
    {
        return Err(rejection(
            hebbian_contracts::RejectionReason::InvalidTarget,
            "This control group is observation-only".to_owned(),
        ));
    }
    let command = match input.command {
        ControlCommand::Stop => Command::Stop,
        ControlCommand::Enable => Command::Enable,
        ControlCommand::ApproveRecovery => Command::ApproveRecovery,
        ControlCommand::Disable { .. } => Command::Disable,
        ControlCommand::ClearFault => Command::ClearFault,
    };
    Ok(move |_: &mut AdmissionState| {
        let reply = if input.command == ControlCommand::Stop {
            link.interrupt_async(input.trace_context)
        } else {
            link.submit_command_async(
                command,
                SubmissionAuthority {
                    reservation: None,
                    generation: &generation,
                },
                input.trace_context,
                input.expected_revision,
            )
        }?;
        Ok((input.control_group, reply))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_rua_controller::config::ControllerConfig;
    use hebbian_rua_controller::control_link::Link;
    use hebbian_rua_controller::controller_bridge::{PendingServerAnswer, ServerControlGroup};
    use hebbian_rua_controller::controller_transport::ControllerRequest;
    use hebbian_rua_controller::motion_authority::MotionAuthority;
    use std::time::Duration;

    fn server_with_controller() -> (Arc<JobRuntime>, Link, ServerControlGroup) {
        let config = ControllerConfig::parse(crate::TEST_CONTROLLER_CONFIG).unwrap();
        let authority = Arc::new(MotionAuthority::new());
        let (link, endpoint) = Link::for_server(&config, Arc::clone(&authority)).unwrap();
        let server = JobRuntime::new(&tokio::runtime::Handle::current(), Arc::default());
        server.install_control_groups(
            BTreeMap::from([("arm".to_owned(), link.handle())]),
            authority,
        );
        (server, link, endpoint)
    }

    fn enable_request(server: &JobRuntime) -> (OperationId, CommandSubmissionRequest) {
        let operation_id = uuid::Uuid::new_v4().to_string();
        (
            OperationId::parse(&operation_id).unwrap(),
            CommandSubmissionRequest {
                operation_id,
                server_instance_id: server.instance_id.clone(),
                control_group: "arm".to_owned(),
                command: ControlCommand::Enable,
                expected_revision: None,
                trace_context: None,
            },
        )
    }

    async fn next_controller_request(
        endpoint: &ServerControlGroup,
    ) -> (ControllerRequest, PendingServerAnswer) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(request) = endpoint.next_request() {
                    return request;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("controller request")
    }

    #[tokio::test]
    async fn a_ledger_write_failure_stops_the_arm_and_blocks_motion_until_recovery() {
        let (server, link, endpoint) = server_with_controller();
        server.control_ids.set_read_only(true);
        let (id, mut request) = enable_request(&server);
        request.command = ControlCommand::Disable { immediately: true };
        assert!(matches!(
            admit_command(
                Arc::clone(&server),
                id,
                request.clone(),
                SubmissionContext::default()
            )
            .await,
            Err(CommandError::LedgerUnavailable)
        ));
        let (
            ControllerRequest::Submit {
                command,
                fencing_token,
                ..
            },
            _,
        ) = next_controller_request(&endpoint).await
        else {
            panic!("expected a safety stop");
        };
        assert!(matches!(*command, Command::Stop));
        assert!(fencing_token > 0);

        let handle = link.handle();
        assert_eq!(
            handle.interlocks().0,
            vec![Interlock::ControlLedgerUnavailable]
        );
        assert_eq!(
            handle
                .submit_command_async(
                    Command::Enable,
                    SubmissionAuthority {
                        reservation: None,
                        generation: &[handle.submission_generation()],
                    },
                    None,
                    None,
                )
                .unwrap_err()
                .reason,
            hebbian_contracts::RejectionReason::Interlocked
        );
        assert!(matches!(
            admit_command(
                Arc::clone(&server),
                id,
                request,
                SubmissionContext::default()
            )
            .await,
            Err(CommandError::LedgerUnavailable)
        ));
        assert!(endpoint.next_request().is_none());

        server.control_ids.set_read_only(false);
        let (fresh_id, fresh_request) = enable_request(&server);
        let fresh = tokio::spawn(admit_command(
            Arc::clone(&server),
            fresh_id,
            fresh_request,
            SubmissionContext::default(),
        ));
        let (ControllerRequest::Submit { command, .. }, reply) =
            next_controller_request(&endpoint).await
        else {
            panic!("expected enable after the ledger recovered");
        };
        assert!(matches!(*command, Command::Enable));
        assert_eq!(handle.interlocks().0, []);
        drop(reply);
        assert!(matches!(
            fresh.await.unwrap(),
            Err(CommandError::CommandOutcome(
                CommandOutcomeUnknown::ControllerReplyLost
            ))
        ));
        link.close();
    }

    #[tokio::test]
    async fn an_evicted_disable_cannot_reach_the_controller_again() {
        let (server, link, endpoint) = server_with_controller();
        let (id, mut request) = enable_request(&server);
        request.command = ControlCommand::Disable { immediately: true };
        let first = tokio::spawn(admit_command(
            Arc::clone(&server),
            id,
            request.clone(),
            SubmissionContext::default(),
        ));
        let (ControllerRequest::Submit { .. }, reply) = next_controller_request(&endpoint).await
        else {
            panic!("expected a controller submission");
        };
        drop(reply);
        assert!(matches!(
            first.await.unwrap(),
            Err(CommandError::CommandOutcome(
                CommandOutcomeUnknown::ControllerReplyLost
            ))
        ));

        let filler_request = request.clone();
        server
            .admission
            .with_operations(move |operations| {
                for _ in 0..2 * super::super::submissions::MAX_RETAINED_SUBMISSIONS {
                    let filler = OperationId::parse(&uuid::Uuid::new_v4().to_string()).unwrap();
                    let SubmissionReservation::New { pending, .. } =
                        operations.reserve(filler, filler_request.clone())
                    else {
                        panic!("expected a fresh reservation");
                    };
                    pending.complete(Err(CommandOutcomeUnknown::AdmissionWorker));
                }
                assert!(operations.status(id).is_none());
            })
            .await
            .unwrap();

        assert!(matches!(
            admit_command(
                Arc::clone(&server),
                id,
                request,
                SubmissionContext::default()
            )
            .await,
            Err(CommandError::Expired)
        ));
        assert!(endpoint.next_request().is_none());
        link.close();
    }

    #[tokio::test]
    async fn a_lost_reply_after_caller_disconnect_is_retained_for_retries() {
        let (server, link, endpoint) = server_with_controller();
        let (id, request) = enable_request(&server);
        let trace = hebbian_contracts::TraceContext {
            traceparent: "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into(),
            tracestate: None,
        };
        let first = tokio::spawn(admit_command(
            Arc::clone(&server),
            id,
            request.clone(),
            SubmissionContext {
                trace: Some(trace.clone()),
                authority: super::super::WorkAuthority::Client(None),
            },
        ));
        let (ControllerRequest::Submit { trace_context, .. }, reply) =
            next_controller_request(&endpoint).await
        else {
            panic!("expected a controller submission");
        };
        assert_eq!(trace_context, Some(trace));
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        drop(reply);

        for _ in 0..2 {
            let outcome = tokio::time::timeout(
                Duration::from_secs(3),
                admit_command(
                    Arc::clone(&server),
                    id,
                    request.clone(),
                    SubmissionContext::default(),
                ),
            )
            .await
            .expect("retained command outcome");
            assert!(matches!(
                outcome,
                Err(CommandError::CommandOutcome(
                    CommandOutcomeUnknown::ControllerReplyLost
                ))
            ));
        }
        assert!(endpoint.next_request().is_none());
        link.close();
    }
}
