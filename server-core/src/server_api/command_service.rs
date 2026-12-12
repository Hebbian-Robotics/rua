use hebbian_contracts::{Command, ControlCommand, Interlock};
use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::oneshot;

use crate::arm::{Rejection, rejection};
use crate::control_link::{LinkHandle, SubmissionAuthority};

use super::admission::{AdmissionClosed, AdmissionState};
use super::http_state::ServerHttpState;
use super::submissions::{
    Admission, AdmissionFailure, AdmissionResponse, CommandOutcomeUnknown, ControlIdLedgerHealth,
    OperationId, PendingAdmission, SubmissionRequest, SubmissionReservation, wait_for_outcome,
};

#[derive(Debug)]
pub(super) enum SubmissionFailure {
    ArmsUnavailable,
    AssignmentUnavailable(&'static str),
    AdmissionUnavailable(AdmissionClosed),
    Conflict,
    Expired,
    Full,
    OutcomeLost,
    LedgerUnavailable,
    CommandOutcome(CommandOutcomeUnknown),
}

type CommandSubmissionOutcome = Option<AdmissionResponse>;

fn follow_or_start_submission(
    reservation: SubmissionReservation,
    start: impl FnOnce(PendingAdmission),
) -> Result<tokio::sync::watch::Receiver<CommandSubmissionOutcome>, SubmissionFailure> {
    match reservation {
        SubmissionReservation::Conflict => Err(SubmissionFailure::Conflict),
        SubmissionReservation::Expired => Err(SubmissionFailure::Expired),
        SubmissionReservation::Full => Err(SubmissionFailure::Full),
        SubmissionReservation::Existing(response) => Ok(response),
        SubmissionReservation::New { pending, response } => {
            start(pending);
            Ok(response)
        }
    }
}

type CommandAdmission<ReplyContext, ReplyRecords> = Result<
    (
        ReplyContext,
        oneshot::Receiver<Result<ReplyRecords, crate::arm::Rejection>>,
    ),
    Rejection,
>;

async fn command_submission_outcome<ReplyContext, ReplyRecords>(
    admitted: Result<CommandAdmission<ReplyContext, ReplyRecords>, AdmissionClosed>,
    into_arm_records: impl FnOnce(
        ReplyContext,
        ReplyRecords,
    )
        -> Result<Vec<hebbian_contracts::ArmRecord>, CommandOutcomeUnknown>,
) -> Admission {
    let (context, reply) = match admitted {
        Err(_) => return Err(CommandOutcomeUnknown::AdmissionWorker),
        Ok(Err(Rejection { reason, detail })) => {
            return Ok(hebbian_contracts::CommandAnswer::Refused { reason, detail });
        }
        Ok(Ok(pending)) => pending,
    };
    match reply.await {
        Ok(Ok(records)) => into_arm_records(context, records)
            .map(|records| hebbian_contracts::CommandAnswer::Accepted { records }),
        Ok(Err(error)) => Ok(hebbian_contracts::CommandAnswer::Refused {
            reason: error.reason,
            detail: error.detail,
        }),
        Err(_) => Err(CommandOutcomeUnknown::ControllerReplyLost),
    }
}

async fn submit_server_command<
    ReplyContext: Send + 'static,
    ReplyRecords: Send + 'static,
    Commit: FnOnce(&mut AdmissionState) -> CommandAdmission<ReplyContext, ReplyRecords> + Send + 'static,
>(
    server: Arc<ServerHttpState>,
    id: OperationId,
    request: SubmissionRequest,
    prepare: impl FnOnce(
        &BTreeMap<String, LinkHandle>,
        Vec<crate::motion_authority::GenerationTicket>,
    ) -> Result<Commit, Rejection>
    + Send
    + 'static,
    into_arm_records: impl FnOnce(
        ReplyContext,
        ReplyRecords,
    )
        -> Result<Vec<hebbian_contracts::ArmRecord>, CommandOutcomeUnknown>
    + Send
    + 'static,
) -> Result<hebbian_contracts::CommandAnswer, SubmissionFailure> {
    let links = server
        .arms()
        .ok_or(SubmissionFailure::ArmsUnavailable)?
        .clone();
    let SubmissionRequest::Single(input) = &request;
    let generation = links
        .get(&input.arm)
        .into_iter()
        .map(LinkHandle::submission_generation)
        .collect();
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
                    let readiness = match command {
                        ControlCommand::Enable => server.ensure_assignment_ready().await,
                        ControlCommand::ApproveRecovery => server.ensure_current_assignment().await,
                        ControlCommand::Disable
                        | ControlCommand::Stop
                        | ControlCommand::ClearFault => Ok(()),
                    };
                    if let Err(reason) = readiness {
                        let _ = server
                            .admission
                            .decide(move |_| {
                                pending
                                    .reject_claim(AdmissionFailure::AssignmentUnavailable(reason));
                            })
                            .await;
                        return;
                    }
                    // INVARIANT: Consume the ID before any controller work can be enqueued.
                    let ledger = Arc::clone(&server.control_ids);
                    let prepared = tokio::task::spawn_blocking(move || {
                        match ledger.claim(id, |health| apply_control_ledger_health(&links, health))
                        {
                            Ok(true) => Ok(prepare(&links, generation)),
                            Ok(false) => Err(AdmissionFailure::Expired),
                            Err(error) => {
                                tracing::error!(%error, "Cannot claim control request ID");
                                Err(AdmissionFailure::LedgerUnavailable)
                            }
                        }
                    })
                    .await;
                    let admitted = match prepared {
                        Ok(Err(failure)) => {
                            let _ = server
                                .admission
                                .decide(move |_| pending.reject_claim(failure))
                                .await;
                            return;
                        }
                        Ok(Ok(Ok(commit))) => server.admission.decide(commit).await,
                        Ok(Ok(Err(refusal))) => Ok(Err(refusal)),
                        Err(_) => Err(AdmissionClosed),
                    };
                    let outcome = command_submission_outcome(admitted, into_arm_records).await;
                    let Ok(unfinished) = server
                        .admission
                        .decide(move |_| pending.complete(outcome))
                        .await
                    else {
                        return;
                    };
                    if !unfinished.is_empty()
                        && let Some(links) = server.arms()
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
        .await
        .map_err(SubmissionFailure::AdmissionUnavailable)??;
    wait_for_outcome(response)
        .await
        .map_err(|_| SubmissionFailure::OutcomeLost)?
        .map_err(|failure| match failure {
            AdmissionFailure::AssignmentUnavailable(reason) => {
                SubmissionFailure::AssignmentUnavailable(reason)
            }
            AdmissionFailure::Expired => SubmissionFailure::Expired,
            AdmissionFailure::LedgerUnavailable => SubmissionFailure::LedgerUnavailable,
            AdmissionFailure::OutcomeUnknown(error) => SubmissionFailure::CommandOutcome(error),
        })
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
            // ROBOT-SAFETY: A write failure triggers an independent stop for every arm.
            // Never forward a command whose request ID could not be claimed.
            for (arm, link) in links {
                if let Err(error) = link.interrupt(None) {
                    tracing::error!(%arm, detail = %error.detail, "Cannot queue control history safety stop");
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
    mut records: Vec<hebbian_contracts::ArmRecord>,
) -> Result<Vec<hebbian_contracts::ArmRecord>, CommandOutcomeUnknown> {
    // WHY: Each wait registers with the link that owns terminal controller records.
    // Register every member concurrently so a short move's outcome survives a
    // longer move on another arm.
    let mut completions = tokio::task::JoinSet::new();
    for (index, entry) in records
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.record.is_pending())
    {
        let link = links
            .get(&entry.arm)
            .cloned()
            .ok_or_else(|| CommandOutcomeUnknown::MissingArm(entry.arm.clone()))?;
        let arm = entry.arm.clone();
        let command_id = entry.record.command_id.clone();
        completions.spawn(async move {
            let record = link
                .await_completion(command_id)
                .await
                .ok_or(CommandOutcomeUnknown::MissingCompletion(arm))?;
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

pub(super) async fn submit_command(
    server_state: Arc<ServerHttpState>,
    id: OperationId,
    input: hebbian_contracts::CommandSubmissionRequest,
) -> Result<hebbian_contracts::CommandAnswer, SubmissionFailure> {
    submit_server_command(
        server_state,
        id,
        SubmissionRequest::Single(input.clone()),
        move |links, generation| prepare_single_command(links, generation, input),
        |arm, record| Ok(vec![hebbian_contracts::ArmRecord { arm, record }]),
    )
    .await
}

fn prepare_single_command(
    links: &BTreeMap<String, LinkHandle>,
    generation: Vec<crate::motion_authority::GenerationTicket>,
    input: hebbian_contracts::CommandSubmissionRequest,
) -> Result<
    impl FnOnce(&mut AdmissionState) -> CommandAdmission<String, hebbian_contracts::CommandRecord>
    + use<>,
    Rejection,
> {
    let link = links
        .get(&input.arm)
        .ok_or(rejection(
            hebbian_contracts::RejectionReason::InvalidTarget,
            "Unknown arm".to_owned(),
        ))?
        .clone();
    let command = match input.command {
        ControlCommand::Stop => Command::Stop,
        ControlCommand::Enable => Command::Enable,
        ControlCommand::ApproveRecovery => Command::ApproveRecovery,
        ControlCommand::Disable => Command::Disable,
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
        Ok((input.arm, reply))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm_requests::{ArmRequest, SingleArmRequest};
    use crate::control_link::Link;
    use crate::controller_endpoint::ControllerEndpoint;
    use crate::motion_authority::MotionAuthority;
    use hebbian_contracts::{CommandSubmissionRequest, ControlCommand};
    use std::time::Duration;

    fn server_with_controller() -> (Arc<ServerHttpState>, Link, ControllerEndpoint) {
        let config = crate::config::ControllerConfig::parse(include_str!(
            "../../tests/support/two_joint_config.json"
        ))
        .unwrap();
        let authority = Arc::new(MotionAuthority::new());
        let (link, endpoint) = Link::new(&config, Arc::clone(&authority)).unwrap();
        let server = Arc::new(ServerHttpState::new(
            &tokio::runtime::Handle::current(),
            Arc::default(),
            Vec::new(),
            Arc::new(super::super::telemetry::DiscardTelemetry),
        ));
        server.attach_arms(
            BTreeMap::from([("arm".to_owned(), link.handle())]),
            authority,
            None,
        );
        (server, link, endpoint)
    }

    fn enable_request(server: &ServerHttpState) -> (OperationId, CommandSubmissionRequest) {
        let operation_id = uuid::Uuid::new_v4().to_string();
        (
            OperationId::parse(&operation_id).unwrap(),
            CommandSubmissionRequest {
                operation_id,
                server_instance_id: server.instance_id.clone(),
                arm: "arm".to_owned(),
                command: ControlCommand::Enable,
                expected_revision: None,
                trace_context: None,
            },
        )
    }

    async fn next_controller_request(endpoint: &ControllerEndpoint) -> ArmRequest {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(request) = endpoint.inbox.next() {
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
        request.command = ControlCommand::Disable;
        assert!(matches!(
            submit_command(Arc::clone(&server), id, request.clone()).await,
            Err(SubmissionFailure::LedgerUnavailable)
        ));
        let ArmRequest::Single(SingleArmRequest::Submit {
            command,
            fencing_token,
            ..
        }) = next_controller_request(&endpoint).await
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
            submit_command(Arc::clone(&server), id, request).await,
            Err(SubmissionFailure::LedgerUnavailable)
        ));
        assert!(endpoint.inbox.next().is_none());

        server.control_ids.set_read_only(false);
        let (fresh_id, fresh_request) = enable_request(&server);
        let fresh = tokio::spawn(submit_command(Arc::clone(&server), fresh_id, fresh_request));
        let ArmRequest::Single(SingleArmRequest::Submit { command, reply, .. }) =
            next_controller_request(&endpoint).await
        else {
            panic!("expected enable after the ledger recovered");
        };
        assert!(matches!(*command, Command::Enable));
        assert_eq!(handle.interlocks().0, []);
        drop(reply);
        assert!(matches!(
            fresh.await.unwrap(),
            Err(SubmissionFailure::CommandOutcome(
                CommandOutcomeUnknown::ControllerReplyLost
            ))
        ));
        link.close();
    }

    #[tokio::test]
    async fn an_evicted_disable_cannot_reach_the_controller_again() {
        let (server, link, endpoint) = server_with_controller();
        let (id, mut request) = enable_request(&server);
        request.command = ControlCommand::Disable;
        let first = tokio::spawn(submit_command(Arc::clone(&server), id, request.clone()));
        let ArmRequest::Single(SingleArmRequest::Submit { reply, .. }) =
            next_controller_request(&endpoint).await
        else {
            panic!("expected a controller submission");
        };
        drop(reply);
        assert!(matches!(
            first.await.unwrap(),
            Err(SubmissionFailure::CommandOutcome(
                CommandOutcomeUnknown::ControllerReplyLost
            ))
        ));

        let filler_request = request.clone();
        server
            .admission
            .with_operations(move |operations| {
                for _ in 0..2 * super::super::submissions::MAX_RETAINED_SUBMISSIONS {
                    let filler = OperationId::parse(&uuid::Uuid::new_v4().to_string()).unwrap();
                    let SubmissionReservation::New { pending, .. } = operations
                        .reserve(filler, SubmissionRequest::Single(filler_request.clone()))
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
            submit_command(Arc::clone(&server), id, request).await,
            Err(SubmissionFailure::Expired)
        ));
        assert!(endpoint.inbox.next().is_none());
        link.close();
    }

    #[tokio::test]
    async fn a_lost_reply_after_caller_disconnect_is_retained_for_retries() {
        let (server, link, endpoint) = server_with_controller();
        let (id, request) = enable_request(&server);
        let first = tokio::spawn(submit_command(Arc::clone(&server), id, request.clone()));
        let ArmRequest::Single(SingleArmRequest::Submit { reply, .. }) =
            next_controller_request(&endpoint).await
        else {
            panic!("expected a controller submission");
        };
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        drop(reply);

        for _ in 0..2 {
            let outcome = tokio::time::timeout(
                Duration::from_secs(3),
                submit_command(Arc::clone(&server), id, request.clone()),
            )
            .await
            .expect("retained command outcome");
            assert!(matches!(
                outcome,
                Err(SubmissionFailure::CommandOutcome(
                    CommandOutcomeUnknown::ControllerReplyLost
                ))
            ));
        }
        assert!(endpoint.inbox.next().is_none());
        link.close();
    }
}
