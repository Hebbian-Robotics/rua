use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use hebbian_contracts::{
    CommandSubmissionRequest, ControlGroupCommand, ControlGroupMode, Job, JobProgram, JobRunPhase,
    JobStep, RejectionReason, SubmitJobRunRequest,
};
use hebbian_rua_controller::control_group::Rejection;
use hebbian_rua_controller::control_link::LinkHandle;
use hebbian_rua_controller::motion_authority::GenerationTicket;

use super::{JobRuntime, SubmissionContext, WorkAuthority};

const COMPLETION_POLL: Duration = Duration::from_secs(60);

fn is_powered(link: &LinkHandle) -> bool {
    matches!(
        link.current_mode(),
        Some(ControlGroupMode::Holding | ControlGroupMode::Moving)
    )
}

impl JobRuntime {
    // ROBOT-SAFETY: Confirm the stop before a normal disable. A conventional
    // group that cannot return home stays powered until an explicit immediate disable.
    pub(super) async fn return_home_before_disable(
        self: &Arc<Self>,
        request: &CommandSubmissionRequest,
        ticket: GenerationTicket,
    ) -> Result<GenerationTicket, Rejection> {
        let Some(link) = self
            .control_groups()
            .and_then(|control_groups| control_groups.get(&request.control_group))
        else {
            return Ok(ticket);
        };
        if !is_powered(link) {
            return Ok(ticket);
        }
        match self.stop_for_disable(link, request, &ticket).await {
            Ok(stopped) => Ok(stopped),
            Err(_) if !is_powered(link) => Ok(link.submission_generation()),
            Err(detail) if link.config().command_space.is_some() => Err(Rejection {
                reason: RejectionReason::ControlGroupBusy,
                detail: format!(
                    "Could not confirm a stop before disabling the control group: {detail}"
                ),
            }),
            Err(detail) => Err(Rejection {
                reason: RejectionReason::ControlGroupBusy,
                detail: format!(
                    "The control group did not return home, so it is still powered: {detail}. \
                     To cut torque where it is, support the control group and disable it with immediately"
                ),
            }),
        }
    }

    async fn stop_for_disable(
        self: &Arc<Self>,
        link: &LinkHandle,
        request: &CommandSubmissionRequest,
        ticket: &GenerationTicket,
    ) -> Result<GenerationTicket, String> {
        let (ticket, stopping) = link
            .stop_and_continue(ticket, request.trace_context.clone())
            .map_err(|refusal| refusal.detail)?;
        stopping
            .await
            .map_err(|_| "the controller did not confirm the stop")?
            .map_err(|refusal| refusal.detail)?;
        if !link.wait_for_execution_stop().await {
            return Err("the control group did not stop in time".into());
        }
        // ROBOT-SAFETY: Replaying the enable position can drive the base or change an actuator.
        if link.config().command_space.is_some() {
            return Ok(ticket);
        }
        let run_id = self
            .submit_authorized_job_with_context(
                SubmitJobRunRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    server_instance_id: self.instance_id.clone(),
                    program: JobProgram::Source {
                        job: Job {
                            steps: vec![JobStep::single(
                                &request.control_group,
                                ControlGroupCommand::Rehome,
                            )],
                        },
                    },
                    purpose: format!("Return {} home before disabling it", request.control_group),
                    expected_revisions: request.expected_revision.map_or_default(|revision| {
                        BTreeMap::from([(request.control_group.clone(), revision)])
                    }),
                    await_first_admission: false,
                    capture_cameras: Vec::new(),
                    required_cameras: Vec::new(),
                    operator: None,
                    demonstration_label: None,
                    trace_context: None,
                },
                None,
                SubmissionContext {
                    trace: request.trace_context.clone(),
                    authority: WorkAuthority::ReturnHome {
                        control_group: request.control_group.clone(),
                        ticket,
                    },
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        loop {
            let Some(run) = self
                .wait_job_run_completion(&run_id, COMPLETION_POLL)
                .await
                .map_err(|error| error.to_string())?
            else {
                continue;
            };
            return match run.phase {
                JobRunPhase::Completed => Ok(link.submission_generation()),
                JobRunPhase::Stopped { failure } => Err(failure.detail().to_owned()),
                JobRunPhase::Canceled { .. } => Err("the return home was canceled".into()),
                // INVARIANT: A completion reports only a terminal phase.
                JobRunPhase::Preparing { .. }
                | JobRunPhase::DispatchIntent { .. }
                | JobRunPhase::Running { .. }
                | JobRunPhase::Stopping { .. }
                | JobRunPhase::Canceling { .. } => continue,
            };
        }
    }
}
