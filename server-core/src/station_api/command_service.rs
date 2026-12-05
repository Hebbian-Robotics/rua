use std::collections::BTreeMap;
use std::sync::Arc;

use hebbian_contracts::LeasedStopOutcome;
use tokio::sync::oneshot;

use crate::arm::{Rejection, rejection};
use crate::control_link::{LinkHandle, SubmissionAuthority};

use super::admission::{AdmissionClosed, AdmissionState};
use super::http_state::StationHttpState;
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

pub(super) enum CancellationFailure {
    ArmsUnavailable,
    AdmissionUnavailable(AdmissionClosed),
    LeaseLost,
    Expired,
    WrongLease,
    AdmissionOutcomeLost,
    CommandOutcome(CommandOutcomeUnknown),
    StopUnavailable,
    WorkerOutcomeLost,
}

pub(super) async fn cancel_operation(
    station_state: Arc<StationHttpState>,
    id: OperationId,
    lease_token: String,
) -> Result<(), CancellationFailure> {
    use super::submissions::{CancellationResult, CancellationTarget};

    let lease_link = station_state
        .lease_link()
        .ok_or(CancellationFailure::ArmsUnavailable)?
        .clone();
    // INVARIANT: A cancellation handed to the station survives the caller dropping its response.
    tokio::spawn(async move {
        let token = lease_token.clone();
        let cancellation = match station_state
            .admission
            .decide(move |state| {
                if lease_link.with_lease(&token, || {}).is_some() {
                    Ok(state.operations.cancel(id, &token))
                } else {
                    Err(CancellationFailure::LeaseLost)
                }
            })
            .await
            .map_err(CancellationFailure::AdmissionUnavailable)??
        {
            CancellationResult::AlreadyStopped | CancellationResult::ProgramSignalled => {
                return Ok(());
            }
            CancellationResult::Expired => {
                return Err(CancellationFailure::Expired);
            }
            CancellationResult::Conflict => {
                return Err(CancellationFailure::WrongLease);
            }
            CancellationResult::Requested(target) => target,
        };

        let records = match cancellation {
            CancellationTarget::Commands(records) => records,
            CancellationTarget::AwaitAdmission(response) => {
                match wait_for_outcome(response).await {
                    Ok(Ok(hebbian_contracts::CommandAnswer::Accepted { records })) => records,
                    Ok(Ok(hebbian_contracts::CommandAnswer::Refused { .. })) => {
                        return Ok(());
                    }
                    Ok(Err(failure)) => {
                        return Err(CancellationFailure::CommandOutcome(failure));
                    }
                    Err(_) => {
                        return Err(CancellationFailure::AdmissionOutcomeLost);
                    }
                }
            }
        };
        let arms = station_state
            .arms()
            .cloned()
            .ok_or(CancellationFailure::ArmsUnavailable)?;
        station_state
            .admission
            .decide(move |_| {
                let mut failure = None;
                for entry in records
                    .into_iter()
                    .filter(|entry| entry.record.is_pending())
                {
                    if let Some(link) = arms.get(&entry.arm) {
                        let error = match link
                            .cancel_leased_command(&lease_token, entry.record.command_id)
                        {
                            LeasedStopOutcome::Submitted => continue,
                            LeasedStopOutcome::LeaseLost => CancellationFailure::LeaseLost,
                            LeasedStopOutcome::Unavailable => CancellationFailure::StopUnavailable,
                        };
                        failure.get_or_insert(error);
                    }
                }
                failure.map_or(Ok(()), Err)
            })
            .await
            .map_err(CancellationFailure::AdmissionUnavailable)?
    })
    .await
    .map_err(|_| CancellationFailure::WorkerOutcomeLost)?
}

pub(super) async fn release_lease(
    station: &StationHttpState,
    link: LinkHandle,
    lease_token: String,
) -> Result<bool, AdmissionClosed> {
    station
        .admission
        .decide(move |state| {
            link.release_lease_with(&lease_token, || state.executions.cancel_owner(&lease_token))
        })
        .await
}

pub(super) async fn revoke_current_lease(
    station: &StationHttpState,
    link: LinkHandle,
) -> Result<(), hebbian_contracts::LeaseRefusal> {
    let admission_link = link.clone();
    let pending = station
        .admission
        .decide(move |state| {
            admission_link.begin_lease_revocation(|token| {
                state.executions.cancel_owner(token);
            })
        })
        .await
        .map_err(|_| lease_unavailable("Station admission is unavailable".to_owned()))?
        .map_err(lease_refusal)?;
    if let Some(pending) = pending {
        tokio::task::spawn_blocking(move || link.finish_lease_revocation(pending))
            .await
            .map_err(|_| lease_unavailable("Lease revocation outcome is unknown".to_owned()))?
            .map_err(lease_refusal)?;
    }
    Ok(())
}

pub(super) fn lease_refusal(error: crate::lease::AcquireError) -> hebbian_contracts::LeaseRefusal {
    match error {
        crate::lease::AcquireError::Held(status) => {
            hebbian_contracts::LeaseRefusal::Held { status }
        }
        crate::lease::AcquireError::StopFailed { reason, detail } => {
            hebbian_contracts::LeaseRefusal::Denied { reason, detail }
        }
        crate::lease::AcquireError::Unavailable(_) => lease_unavailable(error.to_string()),
    }
}

pub(super) fn lease_unavailable(detail: String) -> hebbian_contracts::LeaseRefusal {
    hebbian_contracts::LeaseRefusal::Unavailable { detail }
}

type CommandSubmissionOutcome = Option<Admission>;

fn follow_or_start_submission(
    reservation: SubmissionReservation,
    start: impl FnOnce(PendingAdmission, tokio::sync::watch::Receiver<bool>),
) -> Result<tokio::sync::watch::Receiver<CommandSubmissionOutcome>, SubmissionFailure> {
    match reservation {
        SubmissionReservation::Conflict => Err(SubmissionFailure::Conflict),
        SubmissionReservation::Expired => Err(SubmissionFailure::Expired),
        SubmissionReservation::Full => Err(SubmissionFailure::Full),
        SubmissionReservation::Existing(response) => Ok(response),
        SubmissionReservation::Cancelled => {
            let (_, response) =
                tokio::sync::watch::channel(Some(Ok(hebbian_contracts::CommandAnswer::Refused {
                    reason: hebbian_contracts::RejectionReason::ArmBusy,
                    detail: "Command submission was cancelled".to_owned(),
                })));
            Ok(response)
        }
        SubmissionReservation::New {
            pending,
            response,
            cancellation,
        } => {
            start(pending, cancellation);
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

async fn submit_station_command<
    ReplyContext: Send + 'static,
    ReplyRecords: Send + 'static,
    Commit: FnOnce(&mut AdmissionState) -> CommandAdmission<ReplyContext, ReplyRecords> + Send + 'static,
>(
    station: Arc<StationHttpState>,
    id: OperationId,
    request: SubmissionRequest,
    prepare: impl FnOnce(
        &BTreeMap<String, LinkHandle>,
        Vec<crate::lease::GenerationTicket>,
        tokio::sync::watch::Receiver<bool>,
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
    let links = station
        .arms()
        .ok_or(SubmissionFailure::ArmsUnavailable)?
        .clone();
    let targets = match &request {
        SubmissionRequest::Single(input) => vec![&input.arm],
        SubmissionRequest::Group(input) => input.command.goals.keys().collect(),
    };
    let generation = targets
        .into_iter()
        .filter_map(|arm| links.get(arm))
        .map(LinkHandle::submission_generation)
        .collect();
    let response = station
        .admission
        .clone()
        .decide(move |state| {
            let reservation = state.operations.reserve(id, request);
            follow_or_start_submission(reservation, |pending, cancellation| {
                tokio::spawn(async move {
                    let prepared = tokio::task::spawn_blocking(move || {
                        prepare(&links, generation, cancellation)
                    })
                    .await;
                    let admitted = match prepared {
                        Ok(Ok(commit)) => station.admission.decide(commit).await,
                        Ok(Err(refusal)) => Ok(Err(refusal)),
                        Err(_) => Err(AdmissionClosed),
                    };
                    let outcome = command_submission_outcome(admitted, into_arm_records).await;
                    let Ok(unfinished) = station
                        .admission
                        .decide(move |_| pending.complete(outcome))
                        .await
                    else {
                        return;
                    };
                    if !unfinished.is_empty()
                        && let Some(links) = station.arms()
                    {
                        let result = await_motion_completion(links, unfinished).await;
                        let _ = station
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

// INVARIANT: Hold the watch read lock through enqueue, so cancel either
// prevents admission or waits for the exact command IDs from the controller.
fn fence_cancelled_submission(
    cancellation: &tokio::sync::watch::Receiver<bool>,
) -> Result<tokio::sync::watch::Ref<'_, bool>, Rejection> {
    let cancelled = cancellation.borrow();
    if *cancelled {
        return Err(rejection(
            hebbian_contracts::RejectionReason::ArmBusy,
            "Command submission was cancelled".to_owned(),
        ));
    }
    Ok(cancelled)
}

fn arm_busy(detail: &str) -> Rejection {
    rejection(
        hebbian_contracts::RejectionReason::ArmBusy,
        detail.to_owned(),
    )
}

pub(super) async fn submit_group_command(
    station_state: Arc<StationHttpState>,
    id: OperationId,
    input: hebbian_contracts::GroupCommandSubmissionRequest,
) -> Result<hebbian_contracts::CommandAnswer, SubmissionFailure> {
    submit_station_command(
        station_state,
        id,
        SubmissionRequest::Group(input.clone()),
        move |links, generation, cancellation| {
            let (link, actions, gates) =
                super::commands::plan_group_move(links, &input.command, &input.expected_revisions)?;
            let link = link.clone();
            let arms: Vec<_> = actions
                .iter()
                .map(|action| action.arm().to_owned())
                .collect();
            Ok(move |state: &mut AdmissionState| {
                let token = input.lease_token.as_deref();
                let targets: Vec<_> = arms.iter().map(String::as_str).collect();
                state
                    .executions
                    .check_command_conflict(token, &targets)
                    .map_err(arm_busy)?;
                let reply = link.action_step_async(
                    actions,
                    SubmissionAuthority {
                        claim: token.into(),
                        generation: &generation,
                        clock: state.clock,
                    },
                    &gates,
                    input.trace_context,
                    &cancellation,
                )?;
                Ok((arms, reply))
            })
        },
        |arms, records| {
            if arms.len() != records.len()
                || arms
                    .iter()
                    .zip(&records)
                    .any(|(arm, record)| *arm != record.arm)
            {
                return Err(CommandOutcomeUnknown::UnexpectedArmRecords);
            }
            Ok(records)
        },
    )
    .await
}

pub(super) async fn submit_command(
    station_state: Arc<StationHttpState>,
    id: OperationId,
    input: hebbian_contracts::CommandSubmissionRequest,
) -> Result<hebbian_contracts::CommandAnswer, SubmissionFailure> {
    submit_station_command(
        station_state,
        id,
        SubmissionRequest::Single(input.clone()),
        move |links, generation, cancellation| {
            prepare_single_command(links, generation, cancellation, input)
        },
        |arm, record| Ok(vec![hebbian_contracts::ArmRecord { arm, record }]),
    )
    .await
}

fn prepare_single_command(
    links: &BTreeMap<String, LinkHandle>,
    mut generation: Vec<crate::lease::GenerationTicket>,
    cancellation: tokio::sync::watch::Receiver<bool>,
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
        let _admission = fence_cancelled_submission(&cancellation)?;
        let token = input.lease_token.as_deref();
        let reply = match command {
            hebbian_contracts::Command::Stop => link.interrupt_async(input.trace_context),
            hebbian_contracts::Command::FinishStream { .. } => Err(rejection(
                hebbian_contracts::RejectionReason::InvalidTarget,
                "Release a stream through its job operation".to_owned(),
            )),
            hebbian_contracts::Command::Disable => {
                if let Some(token) = token {
                    link.stop_leased_motion_for_submission(token, &mut generation, || {
                        state.executions.cancel_owner(token)
                    })?;
                }
                link.submit_command_async(
                    command,
                    SubmissionAuthority {
                        claim: token.into(),
                        generation: &generation,
                        clock: state.clock,
                    },
                    input.trace_context,
                    input.expected_revision,
                )
            }
            command @ (hebbian_contracts::Command::Enable
            | hebbian_contracts::Command::ApproveRecovery
            | hebbian_contracts::Command::ClearFault
            | hebbian_contracts::Command::Shutdown
            | hebbian_contracts::Command::Move { .. }
            | hebbian_contracts::Command::StreamJoints { .. }
            | hebbian_contracts::Command::StreamPose { .. }
            | hebbian_contracts::Command::ReachPose { .. }
            | hebbian_contracts::Command::SetGripper { .. }) => {
                state
                    .executions
                    .check_command_conflict(token, &[&input.arm])
                    .map_err(arm_busy)?;
                link.submit_command_async(
                    command,
                    SubmissionAuthority {
                        claim: token.into(),
                        generation: &generation,
                        clock: state.clock,
                    },
                    input.trace_context,
                    input.expected_revision,
                )
            }
        }?;
        Ok((input.arm, reply))
    })
}

pub(super) async fn update_stream_goal(
    station: &StationHttpState,
    id: OperationId,
    input: hebbian_contracts::StreamGoalUpdateRequest,
) -> Admission {
    use hebbian_contracts::{ArmRecord, RejectionReason};
    let links = station.arms().cloned().unwrap_or_default();
    let admitted = station
        .admission
        .decide(move |state| {
            state.operations.update_stream(
                id,
                &input.lease_token,
                input.sequence,
                |arm, controller_stream, owner| {
                    if matches!(owner, super::submissions::StreamOwner::Command) {
                        state
                            .executions
                            .check_command_conflict(Some(&input.lease_token), &[arm])
                            .map_err(arm_busy)?;
                    }
                    let link = links.get(arm).ok_or(rejection(
                        RejectionReason::InvalidTarget,
                        "Unknown arm".to_owned(),
                    ))?;
                    let generation = [link.submission_generation()];
                    let command = super::commands::joint_stream(
                        link,
                        arm,
                        input.joints,
                        input.gripper_opening,
                        super::commands::StreamAdmission::Update(controller_stream),
                    )?;
                    let reply = link.submit_command_async(
                        command,
                        SubmissionAuthority {
                            claim: crate::lease::MotionClaim::Token(&input.lease_token),
                            generation: &generation,
                            clock: state.clock,
                        },
                        None,
                        input.expected_revision,
                    )?;
                    Ok((arm.to_owned(), reply))
                },
            )
        })
        .await;
    command_submission_outcome(admitted, |arm, record| Ok(vec![ArmRecord { arm, record }])).await
}

pub(super) async fn finish_stream(
    station: &StationHttpState,
    id: OperationId,
    input: hebbian_contracts::FinishStreamRequest,
) -> Admission {
    use hebbian_contracts::{ArmRecord, Command, RejectionReason};
    let links = station.arms().cloned().unwrap_or_default();
    let admitted = station
        .admission
        .decide(move |state| {
            let active = state
                .operations
                .job_stream_for_release(id, &input.lease_token)?;
            let link = links.get(&active.arm).ok_or_else(|| {
                rejection(RejectionReason::InvalidTarget, "Unknown arm".to_owned())
            })?;
            let generation = [link.submission_generation()];
            let reply = link.submit_command_async(
                Command::FinishStream {
                    stream_command_id: active.record.command_id,
                },
                SubmissionAuthority {
                    claim: crate::lease::MotionClaim::Token(&input.lease_token),
                    generation: &generation,
                    clock: state.clock,
                },
                None,
                None,
            )?;
            Ok((active.arm, reply))
        })
        .await;
    command_submission_outcome(admitted, |arm, record| Ok(vec![ArmRecord { arm, record }])).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_link::Link;
    use crate::controller_endpoint::ControllerEndpoint;
    use crate::handoff::{ArmRequest, SingleArmRequest};
    use crate::lease::{AcquireMode, Lease};
    use hebbian_contracts::{
        CommandAnswer, CommandRecord, CommandSubmissionRequest, ControlAction, LeaseHolder,
        LeaseRequest, OnInterruption, RecordedCommand, RobotCommand, UnixNanos,
    };
    use std::time::Duration;

    fn station_with_controller() -> (Arc<StationHttpState>, Link, ControllerEndpoint) {
        let config = crate::config::ControllerConfig::parse(include_str!(
            "../../tests/support/two_joint_config.json"
        ))
        .unwrap();
        let (link, endpoint) =
            Link::new(&config, Arc::new(Lease::new(crate::lease::LEASE))).unwrap();
        let station = Arc::new(StationHttpState::new(
            &tokio::runtime::Handle::current(),
            Arc::default(),
            Vec::new(),
            Arc::new(super::super::telemetry::DiscardTelemetry),
        ));
        station.attach_arms(BTreeMap::from([("arm".to_owned(), link.handle())]), None);
        (station, link, endpoint)
    }

    fn acquire_test_lease(link: &Link) -> String {
        link.handle()
            .acquire_lease(
                LeaseRequest {
                    holder: LeaseHolder::Agent,
                    label: "operator".to_owned(),
                    required_cameras: Vec::new(),
                    on_interruption: OnInterruption::WaitForApproval,
                },
                AcquireMode::WaitOrFail,
            )
            .unwrap()
            .lease_token
    }

    fn enable_request(
        station: &StationHttpState,
        lease_token: Option<String>,
    ) -> (OperationId, CommandSubmissionRequest) {
        let operation_id = uuid::Uuid::new_v4().to_string();
        (
            OperationId::parse(&operation_id).unwrap(),
            CommandSubmissionRequest {
                operation_id,
                server_instance_id: station.instance_id.clone(),
                arm: "arm".to_owned(),
                command: RobotCommand::Enable,
                lease_token,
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
    async fn cancellation_generation_change_and_lease_loss_each_fence_prepared_commands() {
        use hebbian_contracts::RejectionReason;

        enum Interruption {
            CancelOperation,
            AdvanceGeneration,
            ReleaseLease,
        }

        for (interruption, expected_reason, expected_detail) in [
            (
                Interruption::CancelOperation,
                RejectionReason::ArmBusy,
                "Command submission was cancelled",
            ),
            (
                Interruption::AdvanceGeneration,
                RejectionReason::ArmBusy,
                "The command was superseded by a stop",
            ),
            (
                Interruption::ReleaseLease,
                RejectionReason::LeaseHeldElsewhere,
                "The lease has ended; acquire it again",
            ),
        ] {
            let (station, link, endpoint) = station_with_controller();
            let lease_token = acquire_test_lease(&link);
            let (id, request) = enable_request(&station, Some(lease_token.clone()));
            let (preparation_started, preparation) = oneshot::channel();
            let (resume_preparation, resume) = std::sync::mpsc::channel();
            let submission = tokio::spawn(submit_station_command(
                Arc::clone(&station),
                id,
                SubmissionRequest::Single(request.clone()),
                move |links, generation, cancellation| {
                    let _ = preparation_started.send(cancellation.clone());
                    resume
                        .recv_timeout(Duration::from_secs(3))
                        .expect("resume preparation");
                    prepare_single_command(links, generation, cancellation, request)
                },
                |arm, record| Ok(vec![hebbian_contracts::ArmRecord { arm, record }]),
            ));
            let mut fence = preparation.await.unwrap();
            let cancellation = match interruption {
                Interruption::CancelOperation => {
                    let cancellation =
                        tokio::spawn(cancel_operation(Arc::clone(&station), id, lease_token));
                    tokio::time::timeout(
                        Duration::from_secs(3),
                        fence.wait_for(|cancelled| *cancelled),
                    )
                    .await
                    .expect("operation was fenced")
                    .unwrap();
                    Some(cancellation)
                }
                Interruption::AdvanceGeneration => {
                    link.handle().fence_prior_submissions();
                    None
                }
                Interruption::ReleaseLease => {
                    assert!(
                        release_lease(&station, link.handle(), lease_token)
                            .await
                            .unwrap()
                    );
                    None
                }
            };
            resume_preparation.send(()).unwrap();
            let outcome = tokio::time::timeout(Duration::from_secs(3), submission)
                .await
                .expect("prepared command outcome")
                .unwrap()
                .unwrap();
            assert_eq!(
                outcome,
                CommandAnswer::Refused {
                    reason: expected_reason,
                    detail: expected_detail.to_owned(),
                }
            );
            if let Some(cancellation) = cancellation {
                assert!(cancellation.await.unwrap().is_ok());
            }
            assert!(endpoint.inbox.next().is_none());
            link.close();
        }
    }

    #[tokio::test]
    async fn a_lost_reply_after_caller_disconnect_is_retained_for_retries() {
        let (station, link, endpoint) = station_with_controller();
        let (id, request) = enable_request(&station, None);
        let first = tokio::spawn(submit_command(Arc::clone(&station), id, request.clone()));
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
                submit_command(Arc::clone(&station), id, request.clone()),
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

    #[tokio::test]
    async fn cancellation_while_awaiting_acknowledgement_targets_the_admitted_command() {
        let (station, link, endpoint) = station_with_controller();
        let lease_token = acquire_test_lease(&link);
        let (id, request) = enable_request(&station, Some(lease_token.clone()));
        let first = tokio::spawn(submit_command(Arc::clone(&station), id, request.clone()));
        let ArmRequest::Single(SingleArmRequest::Submit { reply, .. }) =
            next_controller_request(&endpoint).await
        else {
            panic!("expected a controller submission");
        };
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let cancellation = tokio::spawn(cancel_operation(Arc::clone(&station), id, lease_token));
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = station.admission.decide(move |state| state.operations.status(id)).await.unwrap();
                if matches!(status, Some(hebbian_contracts::OperationStatus::Cancelling { records }) if records.is_empty()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }).await.expect("cancellation reached the admission worker before acknowledgement");
        assert!(endpoint.inbox.next().is_none());
        let command_id = hebbian_contracts::CommandId::from("acknowledged-command");
        let acknowledged = CommandRecord::new(
            command_id.clone(),
            "enable",
            UnixNanos(0),
            RecordedCommand::Control {
                action: ControlAction::Enable,
            },
        );
        link.publish_log(hebbian_contracts::LoggedEvent::record(acknowledged.clone()));
        reply.send(Ok(acknowledged.clone()));
        let ArmRequest::Single(SingleArmRequest::CancelCommand {
            command_id: cancelled_id,
            ..
        }) = next_controller_request(&endpoint).await
        else {
            panic!("expected cancellation of the acknowledged command");
        };
        assert_eq!(cancelled_id, command_id);
        assert!(cancellation.await.unwrap().is_ok());

        let mut stopped = acknowledged.clone();
        stopped.phase = hebbian_contracts::CommandPhase::NotStarted {
            finished_unix_nano: UnixNanos(1),
            outcome: hebbian_contracts::NotStartedOutcome::Stopped,
            detail: None,
        };
        link.publish_log(hebbian_contracts::LoggedEvent::record(stopped.clone()));
        let retry = submit_command(Arc::clone(&station), id, request)
            .await
            .unwrap();
        assert!(
            matches!(retry, CommandAnswer::Accepted { records } if records.len() == 1 && records[0].record == acknowledged)
        );
        let operations = station
            .admission
            .decide(|state| state.operations.clone())
            .await
            .unwrap();
        let terminal =
            tokio::time::timeout(Duration::from_secs(3), operations.wait_for_completion(id))
                .await
                .expect("retained terminal outcome");
        assert!(
            matches!(terminal, Some(super::super::submissions::TerminalMotion::Finished(records)) if records.len() == 1 && records[0].record == stopped)
        );
        assert!(endpoint.inbox.next().is_none());
        link.close();
    }
}
