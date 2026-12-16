use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use hebbian_contracts::{
    ArmCommand, ArmMode, CommandSubmissionRequest, Job, JobProgram, JobRunPhase, JobStep,
    RejectionReason, SubmitJobRunRequest,
};
use hebbian_rua_controller::arm::Rejection;
use hebbian_rua_controller::control_link::LinkHandle;

use super::{JobRuntime, SubmissionContext, WorkAuthority};

const COMPLETION_POLL: Duration = Duration::from_secs(60);

/// Whether an arm holds itself up, so that cutting its torque could drop it.
fn is_powered(link: &LinkHandle) -> bool {
    matches!(
        link.current_mode(),
        Some(ArmMode::Holding | ArmMode::Moving)
    )
}

impl JobRuntime {
    /// Stop an arm and return it home before its torque is cut.
    // ROBOT-SAFETY: An arm that could not reach home stays powered. Only an
    // explicit immediate disable cuts torque away from the rest pose.
    pub(super) async fn return_home_before_disable(
        self: &Arc<Self>,
        request: &CommandSubmissionRequest,
    ) -> Result<(), Rejection> {
        let Some(link) = self.arms().and_then(|arms| arms.get(&request.arm)) else {
            return Ok(());
        };
        if !is_powered(link) {
            return Ok(());
        }
        match self.stop_and_rehome(link, request).await {
            Ok(()) => Ok(()),
            // WHY: An immediate disable can overtake the return home.
            Err(_) if !is_powered(link) => Ok(()),
            Err(detail) => Err(Rejection {
                reason: RejectionReason::ArmBusy,
                detail: format!(
                    "The arm did not return home, so it is still powered: {detail}. \
                     To cut torque where it is, support the arm and disable it with immediately"
                ),
            }),
        }
    }

    async fn stop_and_rehome(
        self: &Arc<Self>,
        link: &LinkHandle,
        request: &CommandSubmissionRequest,
    ) -> Result<(), String> {
        link.interrupt_async(request.trace_context.clone())
            .map_err(|refusal| refusal.detail)?
            .await
            .map_err(|_| "the controller did not confirm the stop")?
            .map_err(|refusal| refusal.detail)?;
        if !link.wait_for_execution_stop().await {
            return Err("the arm did not stop in time".into());
        }
        let run_id = self
            .submit_authorized_job_with_context(
                SubmitJobRunRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    server_instance_id: self.instance_id.clone(),
                    program: JobProgram::Source {
                        job: Job {
                            steps: vec![JobStep::single(&request.arm, ArmCommand::Rehome)],
                        },
                    },
                    purpose: format!("Return {} home before disabling it", request.arm),
                    expected_revisions: request.expected_revision.map_or_default(|revision| {
                        BTreeMap::from([(request.arm.clone(), revision)])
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
                    authority: WorkAuthority::ReturnHome,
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
                JobRunPhase::Completed => Ok(()),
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
