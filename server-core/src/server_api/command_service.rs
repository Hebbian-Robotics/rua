use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::oneshot;

use crate::arm::{Rejection, rejection};
use crate::control_link::{LinkHandle, SubmissionAuthority};

use super::admission::{AdmissionClosed, AdmissionState};
use super::http_state::ServerHttpState;
use super::submissions::{
    Admission, CommandOutcomeUnknown, OperationId, PendingAdmission, SubmissionRequest,
    SubmissionReservation, wait_for_outcome,
};

#[derive(Debug)]
pub(super) enum SubmissionFailure {
    ArmsUnavailable,
    AdmissionUnavailable(AdmissionClosed),
    Conflict,
    Expired,
    Full,
    OutcomeLost,
    CommandOutcome(CommandOutcomeUnknown),
}

type CommandSubmissionOutcome = Option<Admission>;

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
        Vec<crate::lease::GenerationTicket>,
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
    let response = server
        .admission
        .clone()
        .decide(move |state| {
            let reservation = state.operations.reserve(id, request);
            follow_or_start_submission(reservation, |pending| {
                tokio::spawn(async move {
                    let prepared =
                        tokio::task::spawn_blocking(move || prepare(&links, generation)).await;
                    let admitted = match prepared {
                        Ok(Ok(commit)) => server.admission.decide(commit).await,
                        Ok(Err(refusal)) => Ok(Err(refusal)),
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
                            .decide(move |state| state.operations.motion_finished(id, result))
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
        .map_err(SubmissionFailure::CommandOutcome)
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
    generation: Vec<crate::lease::GenerationTicket>,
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
    let command = super::commands::arm_command(&link, &input.arm, input.command)?;
    Ok(move |state: &mut AdmissionState| {
        let reply = match command {
            hebbian_contracts::Command::Stop => link.interrupt_async(input.trace_context),
            hebbian_contracts::Command::FinishStream { .. } => Err(rejection(
                hebbian_contracts::RejectionReason::InvalidTarget,
                "Finishing a controller stream is unavailable over HTTP".to_owned(),
            )),
            command @ (hebbian_contracts::Command::Disable
            | hebbian_contracts::Command::Enable
            | hebbian_contracts::Command::ApproveRecovery
            | hebbian_contracts::Command::ClearFault
            | hebbian_contracts::Command::Shutdown
            | hebbian_contracts::Command::Move { .. }
            | hebbian_contracts::Command::StreamJoints { .. }
            | hebbian_contracts::Command::StreamPose { .. }
            | hebbian_contracts::Command::ReachPose { .. }
            | hebbian_contracts::Command::SetGripper { .. }) => link.submit_command_async(
                command,
                SubmissionAuthority {
                    claim: crate::lease::MotionClaim::Unleased,
                    generation: &generation,
                    clock: state.clock,
                },
                input.trace_context,
                input.expected_revision,
            ),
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
    use crate::lease::Lease;
    use hebbian_contracts::{CommandSubmissionRequest, RobotCommand};
    use std::time::Duration;

    fn server_with_controller() -> (Arc<ServerHttpState>, Link, ControllerEndpoint) {
        let config = crate::config::ControllerConfig::parse(include_str!(
            "../../tests/support/two_joint_config.json"
        ))
        .unwrap();
        let (link, endpoint) =
            Link::new(&config, Arc::new(Lease::new(crate::lease::LEASE))).unwrap();
        let server = Arc::new(ServerHttpState::new(
            &tokio::runtime::Handle::current(),
            Arc::default(),
            Vec::new(),
            Arc::new(super::super::telemetry::DiscardTelemetry),
        ));
        server.attach_arms(BTreeMap::from([("arm".to_owned(), link.handle())]), None);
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
                command: RobotCommand::Enable,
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
