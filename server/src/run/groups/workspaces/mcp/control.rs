use hebbian_contracts::{
    CommandAnswer, CommandOutcome, CommandSubmissionRequest, ConnectRequest, ControlCommand,
    ControlGroupCommand, ControlGroupRecord, DisconnectRequest, Job, JobOperator, JobProgram,
    JobRun, JobRunPhase, JobStep, JobTraceContext, McpConnectRobotArguments,
    McpConnectedControlGroupArguments, McpControlGroupArguments, McpDisconnectRobotArguments,
    McpJobRunArguments, McpJobTarget, McpPreviewPoseArguments, OperationCompletion, OperatorRole,
    PosePreviewBatchRequest, PosePreviewBatchResponse, PosePreviewCandidate, RobotSession,
    ServerInstance, SessionConnection, SubmitJobRunRequest, concise_response,
    mcp_job_configuration, normalize_robot_tool_arguments, parse_job_tool_arguments,
};
use rmcp::model::{CallToolResult, ContentBlock};
use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::trace::CallingApp;
use super::{
    Caller, RobotCall, RobotToolServer, ToolRefusal, parse_answer, parse_arguments, parse_robot_id,
};

struct JobSubmission {
    purpose: String,
    job: Job,
    trace: Option<JobTraceContext>,
}

fn model_content(value: &impl Serialize) -> Result<Vec<ContentBlock>, ToolRefusal> {
    let value = serde_json::to_value(value)
        .map_err(|_| ToolRefusal("The robot's response could not be read".into()))?;
    Ok(vec![ContentBlock::text(
        concise_response(value).to_string(),
    )])
}

fn normalized(
    arguments: Option<Map<String, Value>>,
) -> Result<Option<Map<String, Value>>, ToolRefusal> {
    match normalize_robot_tool_arguments(Value::Object(arguments.unwrap_or_default())) {
        Ok(Value::Object(arguments)) => Ok(Some(arguments)),
        Ok(_) => Ok(None),
        Err(error) => Err(ToolRefusal(format!("Invalid arguments: {error}"))),
    }
}

fn parse_job_run_id(id: &str) -> Result<Uuid, ToolRefusal> {
    Uuid::parse_str(id).map_err(|_| {
        ToolRefusal("job_run_id must be one returned by run_job or rehome_control_group".into())
    })
}

fn command_result(records: &[ControlGroupRecord]) -> Result<CallToolResult, ToolRefusal> {
    let completed = records
        .iter()
        .all(|control_group| control_group.record.outcome() == Some(CommandOutcome::Completed));
    let content = model_content(&json!({ "records": records }))?;
    Ok(if completed {
        CallToolResult::success(content)
    } else {
        CallToolResult::error(content)
    })
}

fn job_result(job: &JobRun) -> Result<CallToolResult, ToolRefusal> {
    let mut content = model_content(job)?;
    content.insert(
        0,
        ContentBlock::text(json!({ "job_run_id": job.id }).to_string()),
    );
    Ok(match job.phase {
        JobRunPhase::Stopped { .. } | JobRunPhase::Canceled { .. } => {
            CallToolResult::error(content)
        }
        JobRunPhase::Completed => CallToolResult::success(content),
        JobRunPhase::Preparing { .. }
        | JobRunPhase::DispatchIntent { .. }
        | JobRunPhase::Running { .. }
        | JobRunPhase::Stopping { .. }
        | JobRunPhase::Canceling { .. } => {
            content.push(ContentBlock::text(
                "The job is still running. Call get_job with its job_run_id.",
            ));
            CallToolResult::success(content)
        }
    })
}

impl RobotToolServer {
    pub(super) async fn connect_robot(
        &self,
        caller: &Caller,
        arguments: McpConnectRobotArguments,
    ) -> Result<CallToolResult, ToolRefusal> {
        let robot_id = parse_robot_id(&arguments.robot_id)?;
        let request = ConnectRequest {
            client: CallingApp::of(&caller.actor)
                .name
                .try_into()
                .map_err(ToolRefusal)?,
            record: arguments.record,
        };
        let connection: SessionConnection = parse_answer(
            self.robot_request(
                caller,
                RobotCall::post(robot_id, "/session/connect", &request)?,
            )
            .await?,
        )?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            json!(connection).to_string(),
        )]))
    }

    pub(super) async fn disconnect_robot(
        &self,
        caller: &Caller,
        arguments: McpDisconnectRobotArguments,
    ) -> Result<CallToolResult, ToolRefusal> {
        let robot_id = parse_robot_id(&arguments.robot_id)?;
        let request = DisconnectRequest {
            connection_id: arguments.connection_id.try_into().map_err(ToolRefusal)?,
        };
        let session: Option<RobotSession> = parse_answer(
            self.robot_request(
                caller,
                RobotCall::post(robot_id, "/session/disconnect", &request)?,
            )
            .await?,
        )?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            json!({ "disconnected": true, "session": session }).to_string(),
        )]))
    }

    async fn server_instance(
        &self,
        caller: &Caller,
        robot_id: Uuid,
    ) -> Result<ServerInstance, ToolRefusal> {
        parse_answer(
            self.robot_request(caller, RobotCall::get(robot_id, "/instance")?)
                .await?,
        )
    }

    async fn run_command(
        &self,
        caller: &Caller,
        target: McpControlGroupArguments,
        connection_id: Option<&str>,
        command: ControlCommand,
    ) -> Result<CallToolResult, ToolRefusal> {
        let robot_id = parse_robot_id(&target.robot_id)?;
        let instance = self.server_instance(caller, robot_id).await?;
        let operation_id = Uuid::new_v4().to_string();
        let request = CommandSubmissionRequest {
            operation_id: operation_id.clone(),
            server_instance_id: instance.id.clone(),
            control_group: target.control_group,
            command,
            expected_revision: None,
            trace_context: None,
        };
        let mut call = RobotCall::post(robot_id, "/commands", &request)?;
        if let Some(connection_id) = connection_id {
            call = call.through(connection_id)?;
        }
        match parse_answer(self.robot_request(caller, call).await?)? {
            CommandAnswer::Refused { reason, detail } => Err(ToolRefusal(
                json!({ "refused": reason, "detail": detail }).to_string(),
            )),
            CommandAnswer::Accepted { .. } => {
                let path = format!("/operations/{operation_id}/completion");
                let completion: Option<OperationCompletion> = parse_answer(
                    self.robot_request(caller, RobotCall::post(robot_id, &path, &instance)?)
                        .await?,
                )?;
                self.confirm_access_after_wait(caller, robot_id).await?;
                completion.map_or_else(
                    || {
                        Ok(CallToolResult::success(vec![ContentBlock::text(
                            "The command was accepted but has not finished. Call observe_robot to check the control group before doing anything else.",
                        )]))
                    },
                    |completion| command_result(&completion.records),
                )
            }
        }
    }

    pub(super) async fn power_on(
        &self,
        caller: &Caller,
        arguments: McpConnectedControlGroupArguments,
    ) -> Result<CallToolResult, ToolRefusal> {
        let target = McpControlGroupArguments {
            robot_id: arguments.robot_id,
            control_group: arguments.control_group,
        };
        self.run_command(
            caller,
            target,
            Some(&arguments.connection_id),
            ControlCommand::Enable,
        )
        .await
    }

    // ROBOT-SAFETY: Stopping and powering off never need a connection, so an app
    // whose session has ended can still do both.
    pub(super) async fn make_safe(
        &self,
        caller: &Caller,
        target: McpControlGroupArguments,
        command: ControlCommand,
    ) -> Result<CallToolResult, ToolRefusal> {
        self.run_command(caller, target, None, command).await
    }

    pub(super) async fn preview_pose(
        &self,
        caller: &Caller,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, ToolRefusal> {
        let arguments: McpPreviewPoseArguments = parse_arguments(normalized(arguments)?)?;
        let robot_id = parse_robot_id(&arguments.robot_id)?;
        let request = PosePreviewBatchRequest {
            control_group: arguments.control_group,
            poses: arguments
                .poses
                .into_iter()
                .map(|candidate| PosePreviewCandidate {
                    id: Uuid::new_v4().to_string(),
                    label: None,
                    pose: candidate.pose,
                })
                .collect(),
        };
        let previews: PosePreviewBatchResponse = parse_answer(
            self.robot_request(
                caller,
                RobotCall::post(robot_id, "/pose_previews", &request)?,
            )
            .await?,
        )?;
        let answers: Vec<_> = previews
            .results
            .into_iter()
            .map(|result| json!({ "answer": result.answer }))
            .collect();
        Ok(CallToolResult::success(model_content(
            &json!({ "results": answers }),
        )?))
    }

    pub(super) async fn run_job(
        &self,
        caller: &Caller,
        arguments: Option<Map<String, Value>>,
        job_trace: Option<JobTraceContext>,
    ) -> Result<CallToolResult, ToolRefusal> {
        let mut arguments = normalized(arguments)?.unwrap_or_default();
        let target = ["robot_id", "connection_id"]
            .into_iter()
            .filter_map(|field| arguments.remove_entry(field))
            .collect();
        let target: McpJobTarget = parse_arguments(Some(target))?;
        let job = parse_job_tool_arguments(Value::Object(arguments), &mcp_job_configuration(), "")
            .map_err(|error| ToolRefusal(format!("Invalid arguments: {error}")))?;
        let job_run = JobSubmission {
            purpose: job.purpose,
            job: Job { steps: job.steps },
            trace: job_trace,
        };
        self.submit_job(caller, &target, job_run).await
    }

    pub(super) async fn rehome(
        &self,
        caller: &Caller,
        arguments: McpConnectedControlGroupArguments,
        job_trace: Option<JobTraceContext>,
    ) -> Result<CallToolResult, ToolRefusal> {
        let target = McpJobTarget {
            robot_id: arguments.robot_id,
            connection_id: arguments.connection_id,
        };
        let job = Job {
            steps: vec![JobStep::single(
                &arguments.control_group,
                ControlGroupCommand::Rehome,
            )],
        };
        let job_run = JobSubmission {
            purpose: "Return the control group home".into(),
            job,
            trace: job_trace,
        };
        self.submit_job(caller, &target, job_run).await
    }

    async fn submit_job(
        &self,
        caller: &Caller,
        target: &McpJobTarget,
        JobSubmission {
            purpose,
            job,
            trace: job_trace,
        }: JobSubmission,
    ) -> Result<CallToolResult, ToolRefusal> {
        let robot_id = parse_robot_id(&target.robot_id)?;
        let instance = self.server_instance(caller, robot_id).await?;
        let request = SubmitJobRunRequest {
            request_id: Uuid::new_v4().to_string(),
            server_instance_id: instance.id,
            purpose,
            program: JobProgram::Source { job },
            expected_revisions: std::collections::BTreeMap::new(),
            operator: Some(JobOperator {
                holder: OperatorRole::Agent,
                label: CallingApp::of(&caller.actor).name,
            }),
            demonstration_label: None,
            trace_context: job_trace,
            await_first_admission: false,
            capture_cameras: Vec::new(),
            required_cameras: Vec::new(),
        };
        let submission =
            RobotCall::post(robot_id, "/job-runs", &request)?.through(&target.connection_id)?;
        let job_run_id: String = parse_answer(self.robot_request(caller, submission).await?)?;
        // WHY: The job is already running, so a failure to read it must still
        // return the id that checks or cancels it.
        self.job_progress(caller, robot_id, parse_job_run_id(&job_run_id)?)
            .await
            .map_err(|ToolRefusal(detail)| {
                ToolRefusal(format!(
                    "Job {job_run_id} was submitted, but its progress could not be read: {detail}. Call get_job with this job_run_id. Do not submit it again."
                ))
            })
    }

    async fn job_progress(
        &self,
        caller: &Caller,
        robot_id: Uuid,
        job_run_id: Uuid,
    ) -> Result<CallToolResult, ToolRefusal> {
        let path = format!("/job-runs/{job_run_id}/completion");
        let finished: Option<JobRun> = parse_answer(
            self.robot_request(caller, RobotCall::get(robot_id, &path)?)
                .await?,
        )?;
        self.confirm_access_after_wait(caller, robot_id).await?;
        let job = match finished {
            Some(job) => job,
            None => parse_answer(
                self.robot_request(
                    caller,
                    RobotCall::get(robot_id, &format!("/job-runs/{job_run_id}"))?,
                )
                .await?,
            )?,
        };
        job_result(&job)
    }

    pub(super) async fn get_job(
        &self,
        caller: &Caller,
        arguments: McpJobRunArguments,
    ) -> Result<CallToolResult, ToolRefusal> {
        let robot_id = parse_robot_id(&arguments.robot_id)?;
        let job_run_id = parse_job_run_id(&arguments.job_run_id)?;
        self.job_progress(caller, robot_id, job_run_id).await
    }

    pub(super) async fn cancel_job(
        &self,
        caller: &Caller,
        arguments: McpJobRunArguments,
    ) -> Result<CallToolResult, ToolRefusal> {
        let robot_id = parse_robot_id(&arguments.robot_id)?;
        let job_run_id = parse_job_run_id(&arguments.job_run_id)?;
        self.robot_request(
            caller,
            RobotCall::new(
                axum::http::Method::POST,
                robot_id,
                &format!("/job-runs/{job_run_id}/cancel"),
                axum::body::Body::empty(),
            )?,
        )
        .await?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            "Cancellation requested. Call get_job to confirm that the job has ended.",
        )]))
    }
}
