//! Framework-independent robot tool definitions and execution.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hebbian_contracts::{ObservationAnswer, ObservationRequest};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hebbian_contracts::{
    ArmRecord, CommandOutcome, ControlCommand, ExecutionFailure, Job, JobRunPhase,
    JobToolConfiguration, ModelOutcome, ObservationSource, ObserveArguments, PreviewPoseArguments,
    RobotCommand, RobotToolDefinition, RobotToolOperation, StopArguments, parse_job_tool_arguments,
    robot_tool_context,
};
use serde_json::Value;

use crate::job_images::{JobImageSelection, JobImages};
use crate::tool_operations::{ToolOperation, ToolOperationAnswer};
use crate::{CommandOptions, Error, RuaClient};

/// A model-produced call. Arguments are parsed before any server operation.
#[derive(Debug, Clone)]
pub struct RobotToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// An expected outcome of a call, retaining full payloads in original server units.
#[derive(Debug)]
pub enum RobotToolOutcome {
    Returned(Value),
    InvalidInput(String),
    /// The operation failed without a confirmed outcome.
    Failed(Error),
    /// An earlier operation was interrupted or did not complete.
    NotExecuted,
    Refused {
        reason: hebbian_contracts::RejectionReason,
        detail: String,
    },
    Incomplete(Value),
    /// A hard fault ended the operation and powered off the motors.
    Faulted(Value),
    /// A communication interruption ended the operation.
    Interrupted(Value),
}

/// A call result retains its identifier so a framework can associate it with the request.
#[derive(Debug)]
pub struct RobotToolResult {
    pub call_id: String,
    pub outcome: RobotToolOutcome,
    /// Explicitly requested observation images, labelled for application-owned model messages.
    pub cameras: BTreeMap<String, Arc<[u8]>>,
    pub job_images: Option<crate::JobImageHistory>,
}

impl RobotToolResult {
    pub(crate) fn new(call_id: String, outcome: RobotToolOutcome) -> Self {
        Self {
            call_id,
            outcome,
            job_images: None,
            cameras: BTreeMap::new(),
        }
    }

    /// Complete server payload in original units, or the execution error/refusal.
    /// Pass this value to a custom formatter without changing the outcome variant.
    #[must_use]
    pub fn data(&self) -> Value {
        match &self.outcome {
            RobotToolOutcome::Returned(value)
            | RobotToolOutcome::Incomplete(value)
            | RobotToolOutcome::Faulted(value)
            | RobotToolOutcome::Interrupted(value) => value.clone(),
            RobotToolOutcome::InvalidInput(detail) => Value::String(detail.clone()),
            RobotToolOutcome::Failed(error) => Value::String(error.to_string()),
            RobotToolOutcome::NotExecuted => Value::String("Tool call was not executed".into()),
            RobotToolOutcome::Refused { reason, detail } => {
                serde_json::json!({ "status": "refused", "reason": reason, "detail": detail })
            }
        }
    }

    /// Default concise model view. Application data and outcome variants remain intact.
    /// For a custom view, compose ordinary functions over [`Self::data`].
    #[must_use]
    pub fn model_data(&self) -> Value {
        crate::response_format::concise_response(self.data())
    }
}

/// Current server data and the conventions needed to interpret tool calls.
#[derive(Debug, serde::Serialize)]
pub struct RobotContext {
    pub conventions: Value,
    pub server: Value,
}

/// Robot tools for a server and default arm.
#[derive(Clone)]
pub struct RobotTools {
    server: RuaClient,
    arm: String,
    descriptions: BTreeMap<String, String>,
    job: JobToolConfiguration,
    capabilities: Vec<hebbian_contracts::RobotToolCapability>,
    cameras: Vec<String>,
    optional_cameras: Vec<String>,
    required_cameras: Vec<hebbian_contracts::SnapshotName>,
    job_images: JobImages,
}

impl RobotTools {
    #[must_use]
    pub fn new(server: RuaClient, arm: impl Into<String>) -> Self {
        Self {
            server: server.with_job_tracking(),
            arm: arm.into(),
            descriptions: BTreeMap::new(),
            cameras: Vec::new(),
            optional_cameras: Vec::new(),
            required_cameras: Vec::new(),
            job_images: JobImages::default(),
            job: JobToolConfiguration::default(),
            capabilities: hebbian_contracts::default_robot_tool_mapping(
                hebbian_contracts::all_robot_tool_capabilities(),
            ),
        }
    }

    /// Select cameras sampled during model jobs, independently of recording.
    #[must_use]
    pub fn with_cameras(mut self, cameras: Vec<String>) -> Self {
        self.cameras = cameras
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self
    }

    /// Sample these cameras when available; missing frames leave the observation usable.
    #[must_use]
    pub fn with_optional_cameras(mut self, cameras: Vec<String>) -> Self {
        self.optional_cameras = cameras;
        self
    }

    /// Require these cameras during motion jobs.
    #[must_use]
    pub fn with_required_cameras(mut self, cameras: Vec<hebbian_contracts::SnapshotName>) -> Self {
        self.required_cameras = cameras;
        self
    }

    /// Selected historical images for the application's next model observation.
    #[must_use]
    pub fn job_images(&self) -> Option<crate::JobImageHistory> {
        self.job_images.snapshot()
    }

    /// # Errors
    /// The job configuration enables no actions or has invalid arm names.
    pub fn with_job(mut self, job: JobToolConfiguration) -> std::result::Result<Self, String> {
        job.validate()?;
        for capability in &mut self.capabilities {
            if let hebbian_contracts::RobotToolCapability::Job(configuration) = capability {
                configuration.clone_from(&job);
            }
        }
        self.job = job;
        Ok(self)
    }

    /// Select independently available tools, including standalone operations.
    #[must_use]
    pub fn with_operations(mut self, operations: &BTreeSet<RobotToolOperation>) -> Self {
        self.capabilities = hebbian_contracts::all_robot_tool_capabilities()
            .into_iter()
            .filter(|capability| operations.contains(&capability.operation()))
            .map(|capability| match capability {
                hebbian_contracts::RobotToolCapability::Job(_) => {
                    hebbian_contracts::RobotToolCapability::Job(self.job.clone())
                }
                other => other,
            })
            .collect();
        self
    }

    /// Transform capabilities while sharing the same server.
    ///
    /// # Errors
    /// The transformation repeats a tool or leaves an invalid job definition.
    pub fn map_tools(
        mut self,
        transform: impl FnOnce(
            Vec<hebbian_contracts::RobotToolCapability>,
        ) -> Vec<hebbian_contracts::RobotToolCapability>,
    ) -> std::result::Result<Self, String> {
        use hebbian_contracts::RobotToolCapability;
        let transformed = transform(self.capabilities);
        let mut seen_operations = BTreeSet::new();
        for capability in &transformed {
            let operation = capability.operation();
            if !seen_operations.insert(operation) {
                return Err("A tool appears more than once".into());
            }
            if let RobotToolCapability::Job(job) = capability {
                job.validate()?;
                self.job.clone_from(job);
            }
        }
        self.capabilities = transformed;
        Ok(self)
    }

    /// Override descriptions for this controller without changing command behavior.
    #[must_use]
    pub fn with_descriptions(mut self, descriptions: BTreeMap<String, String>) -> Self {
        self.descriptions = descriptions;
        self
    }

    /// # Panics
    /// Panics if the built-in catalog cannot describe a selected operation or a validated job.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "All job configurations are validated before storage."
    )]
    pub fn definitions(&self) -> Vec<RobotToolDefinition> {
        self.capabilities
            .iter()
            .map(|capability| {
                let mut definition = capability
                    .definition()
                    .expect("validated job configuration");
                if let Some(description) = self.descriptions.get(definition.name) {
                    definition.description.clone_from(description);
                }
                definition
            })
            .collect()
    }

    /// Read the current server context and shared robot conventions.
    ///
    /// # Errors
    /// Returns a server connection error when state is unavailable.
    pub async fn context(&self) -> crate::Result<RobotContext> {
        Ok(RobotContext {
            conventions: robot_tool_context(),
            server: crate::response_format::concise_response(
                serde_json::to_value(self.server.state().await?)
                    .map_err(|error| Error::Connection(error.to_string()))?,
            ),
        })
    }

    fn motion_options(&self, options: CommandOptions) -> CommandOptions {
        CommandOptions {
            required_cameras: self.required_cameras.clone(),
            ..options
        }
    }

    /// Execute one call and wait for its individual operation to finish.
    ///
    /// # Errors
    /// Returns a connection, HTTP, or timeout error when the server cannot be reached.
    pub async fn execute(
        &self,
        call: RobotToolCall,
        options: CommandOptions,
    ) -> crate::Result<RobotToolResult> {
        let options = self.motion_options(options);
        let operation = match normalize_robot_tool_arguments(call.arguments.clone())
            .and_then(|arguments| self.parse_operation(&call.name, arguments))
        {
            Ok(operation) => operation,
            Err(detail) => {
                return Ok(RobotToolResult {
                    job_images: None,
                    cameras: std::collections::BTreeMap::new(),
                    call_id: call.id,
                    outcome: RobotToolOutcome::InvalidInput(detail),
                });
            }
        };
        let server = &self.server;
        let answer = match operation {
            ToolOperation::PosePreviews { poses } => ToolOperationAnswer::PosePreviews {
                results: server
                    .preview_pose_candidates(
                        &self.arm,
                        poses.into_iter().map(|pose| (None, pose)).collect(),
                    )
                    .await?,
            },
            ToolOperation::MoveArms { command, .. } => {
                match self
                    .server
                    .run_arm_group_records(command, options.clone())
                    .await
                {
                    Ok(records) => {
                        return Ok(RobotToolResult {
                            job_images: None,
                            cameras: std::collections::BTreeMap::new(),
                            call_id: call.id,
                            outcome: command_records_outcome(&records, true)?,
                        });
                    }
                    Err(Error::Refused { reason, detail }) => {
                        ToolOperationAnswer::Refused { reason, detail }
                    }
                    Err(error) => return Err(error),
                }
            }
            ToolOperation::SetGripper {
                arm,
                opening,
                max_joint_speed,
            } => {
                let outcome = self
                    .run_single_command(
                        &arm,
                        RobotCommand::SetGripper {
                            opening,
                            max_joint_speed,
                        },
                        options,
                    )
                    .await?;
                return Ok(RobotToolResult::new(call.id, outcome));
            }
            ToolOperation::Job { job, purpose } => {
                let outcome = self.run_job(&call.id, job, purpose, options).await?;
                return Ok(RobotToolResult::new(call.id, outcome));
            }
            ToolOperation::Stop { arm } => {
                let outcome = single_command_outcome(
                    &arm,
                    server.run_with(&arm, ControlCommand::Stop, options).await,
                )?;
                return Ok(RobotToolResult::new(call.id, outcome));
            }
            ToolOperation::Rehome { arm } => {
                let outcome = self.rehome(&arm, options).await?;
                return Ok(RobotToolResult::new(call.id, outcome));
            }
            ToolOperation::Observe {
                source,
                wait_seconds,
            } => {
                return self.observe_tool(call.id, source, wait_seconds).await;
            }
            ToolOperation::DescribeRobot => {
                let data = serde_json::to_value(server.describe_robot().await?)
                    .map_err(|error| Error::Connection(error.to_string()))?;
                return Ok(RobotToolResult::new(
                    call.id,
                    RobotToolOutcome::Returned(data),
                ));
            }
        };
        let outcome = self.operation_outcome(answer).await?;
        Ok(RobotToolResult {
            job_images: None,
            cameras: std::collections::BTreeMap::new(),
            call_id: call.id,
            outcome,
        })
    }

    async fn observe_tool(
        &self,
        call_id: String,
        source: ObservationSource,
        wait_seconds: f64,
    ) -> crate::Result<RobotToolResult> {
        tokio::time::sleep(std::time::Duration::from_secs_f64(wait_seconds)).await;
        if source == ObservationSource::LastJobRun {
            if self.job_images().is_none()
                && let Some(selection) = self.job_images.selection()
            {
                self.refresh_job_images(&selection).await;
            }
            return Ok(self.history_observation(call_id));
        }
        let server = &self.server;
        let (state, frames) = match server
            .capture_observation_http(&ObservationRequest {
                arms: Vec::new(),
                wait: None,
                required_cameras: self
                    .cameras
                    .iter()
                    .map(|name| hebbian_contracts::SnapshotName::try_from(name.clone()))
                    .collect::<Result<_, _>>()?,
                optional_cameras: self
                    .optional_cameras
                    .iter()
                    .cloned()
                    .map(hebbian_contracts::SnapshotName::try_from)
                    .collect::<Result<_, _>>()?,
            })
            .await?
        {
            ObservationAnswer::ObservationCaptured { state, cameras, .. } => (state, cameras),
            ObservationAnswer::ObservationArmDisconnected { arm } => {
                return Err(crate::Error::Connection(format!(
                    "Arm {arm} is disconnected"
                )));
            }
            ObservationAnswer::ObservationRevisionChanged { arm } => {
                return Err(crate::Error::Refused {
                    reason: hebbian_contracts::RejectionReason::StaleRevision,
                    detail: format!("Arm {arm} changed during observation"),
                });
            }
            ObservationAnswer::ObservationRecoveryEnded { arm, mode } => {
                return Err(crate::Error::Connection(format!("Arm {arm} is {mode:?}")));
            }
            ObservationAnswer::ObservationWaitTimedOut => {
                return Err(crate::Error::Connection(
                    "Observation wait timed out".into(),
                ));
            }
            ObservationAnswer::ObservationRequiredCameraUnavailable { camera } => {
                return Err(crate::Error::CameraUnavailable {
                    name: camera,
                    listed: Vec::new(),
                    last_error: None,
                });
            }
        };
        let cameras = frames
            .into_iter()
            .map(|(name, frame)| {
                STANDARD
                    .decode(frame.jpeg_base64)
                    .map(|jpeg| (name, jpeg.into()))
                    .map_err(|error| {
                        crate::Error::Connection(format!("Invalid observation frame: {error}"))
                    })
            })
            .collect::<crate::Result<BTreeMap<_, _>>>()?;

        Ok(RobotToolResult {
            call_id,
            job_images: None,
            cameras,
            outcome: self
                .operation_outcome(ToolOperationAnswer::Observation { state })
                .await?,
        })
    }

    fn history_observation(&self, call_id: String) -> RobotToolResult {
        let Some(history) = self.job_images() else {
            return RobotToolResult {
                call_id,
                job_images: None,
                cameras: std::collections::BTreeMap::new(),
                outcome: RobotToolOutcome::InvalidInput(
                    "No job image history is available; none was captured or it expired.".into(),
                ),
            };
        };
        let cameras = history
            .images
            .iter()
            .enumerate()
            .map(|(index, image)| {
                (
                    format!(
                        "Job run {} image {}: {}, +{:.3}s, {}; retrieved {:?} Unix seconds",
                        history.call_id,
                        index + 1,
                        image.camera,
                        image.elapsed_seconds,
                        image.boundary,
                        image.retrieved_between_unix_seconds
                    ),
                    image.jpeg.clone(),
                )
            })
            .collect();
        let data = serde_json::json!({
            "source": "last_job_run", "job_call_id": history.call_id,
            "missed_samples": history.missed_samples, "truncated": history.truncated,
            "images": history.images.iter().map(|image| serde_json::json!({
                "camera": image.camera, "elapsed_seconds": image.elapsed_seconds,
                "retrieved_between_unix_seconds": image.retrieved_between_unix_seconds,
                "boundary": image.boundary,
            })).collect::<Vec<_>>(),
        });
        RobotToolResult {
            call_id,
            job_images: Some(history),
            cameras,
            outcome: RobotToolOutcome::Returned(data),
        }
    }

    /// Cancel jobs submitted by this tool instance, including an in-flight submission.
    ///
    /// # Errors
    /// A cancellation could not reach the server.
    pub async fn cancel_active_jobs(&self) -> crate::Result<()> {
        self.server.cancel_tracked_jobs().await
    }

    async fn run_job(
        &self,
        call_id: &str,
        request: Job,
        purpose: String,
        options: CommandOptions,
    ) -> crate::Result<RobotToolOutcome> {
        let mut trace_context =
            options
                .job_trace_context
                .unwrap_or(hebbian_contracts::JobTraceContext {
                    task_id: None,
                    turn_id: None,
                    tool_call_id: None,
                    trace: None,
                });
        trace_context.tool_call_id = Some(call_id.to_owned());
        trace_context.trace = trace_context.trace.or(options.trace_context);
        let cameras = self
            .cameras
            .iter()
            .chain(&self.optional_cameras)
            .cloned()
            .map(hebbian_contracts::SnapshotName::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        let capture = !cameras.is_empty();
        let submission = self.job_images.begin_submission(call_id);
        let execution = match self
            .server
            .start_job_execution_with(
                request,
                purpose,
                crate::JobSubmissionOptions {
                    expected_revisions: options.expected_revisions,
                    capture_cameras: cameras,
                    required_cameras: self.required_cameras.clone(),
                    operator: Some(hebbian_contracts::JobOperator {
                        holder: hebbian_contracts::OperatorRole::Agent,
                        label: "Agent".into(),
                    }),
                    trace_context: Some(trace_context),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(id) => id,
            Err(Error::Refused { reason, detail }) => {
                return self
                    .operation_outcome(ToolOperationAnswer::Refused { reason, detail })
                    .await;
            }
            Err(error) => return Err(error),
        };
        let selection = submission.complete(capture.then(|| execution.id()));
        let outcome = self
            .operation_outcome(ToolOperationAnswer::Job { execution })
            .await;
        if let Some(selection) = selection
            && outcome.is_ok()
        {
            self.refresh_job_images(&selection).await;
        }
        outcome
    }

    async fn refresh_job_images(&self, selection: &JobImageSelection) {
        let history = self.server.get_job_camera_history(selection.job_run_id());
        if let Ok(Ok(Some(history))) =
            tokio::time::timeout(std::time::Duration::from_secs(2), history).await
        {
            self.job_images.cache(selection, history);
        }
    }

    async fn rehome(&self, arm: &str, options: CommandOptions) -> crate::Result<RobotToolOutcome> {
        single_command_outcome(
            arm,
            self.server
                .run_server_command(arm, RobotCommand::Rehome, options)
                .await,
        )
    }

    async fn run_single_command(
        &self,
        arm: &str,
        command: RobotCommand,
        options: CommandOptions,
    ) -> crate::Result<RobotToolOutcome> {
        single_command_outcome(
            arm,
            self.server.run_server_command(arm, command, options).await,
        )
    }

    /// Execute model calls concurrently and return results in input order.
    /// Individual errors are returned as [`RobotToolOutcome::Failed`].
    pub async fn execute_calls(
        &self,
        calls: Vec<RobotToolCall>,
        options: CommandOptions,
    ) -> Vec<RobotToolResult> {
        futures_util::future::join_all(calls.into_iter().map(|call| {
            let call_id = call.id.clone();
            let options = options.clone();
            async move {
                self.execute(call, options)
                    .await
                    .unwrap_or_else(|error| RobotToolResult {
                        job_images: None,
                        cameras: std::collections::BTreeMap::new(),
                        call_id,
                        outcome: RobotToolOutcome::Failed(error),
                    })
            }
        }))
        .await
    }

    fn parse_operation(
        &self,
        name: &str,
        arguments: Value,
    ) -> std::result::Result<ToolOperation, String> {
        fn parse<T: serde::de::DeserializeOwned>(value: Value) -> std::result::Result<T, String> {
            serde_json::from_value(value).map_err(|error| error.to_string())
        }
        use hebbian_contracts::RobotToolCapability;
        let capability = self
            .capabilities
            .iter()
            .find(|capability| capability.name() == name)
            .ok_or_else(|| format!("Tool {name} is not available"))?;
        Ok(match capability {
            RobotToolCapability::DescribeRobot => {
                let _: StopArguments = parse(arguments)?;
                ToolOperation::DescribeRobot
            }
            RobotToolCapability::PreviewPose => ToolOperation::PosePreviews {
                poses: parse::<PreviewPoseArguments>(arguments)?
                    .poses
                    .into_iter()
                    .map(|candidate| candidate.pose)
                    .collect(),
            },
            RobotToolCapability::MoveArms => ToolOperation::MoveArms {
                command: parse(arguments)?,
            },
            RobotToolCapability::SetArmGripper => {
                let mut fields = arguments.as_object().cloned().ok_or("expected an object")?;
                let Some(Value::String(arm)) = fields.remove("arm") else {
                    return Err("arm must be a string".into());
                };
                if fields.contains_key("kind") {
                    return Err("kind is supplied by the tool name".into());
                }
                fields.insert("kind".into(), Value::String("set_gripper".into()));
                let RobotCommand::SetGripper {
                    opening,
                    max_joint_speed,
                } = parse(Value::Object(fields))
                    .map_err(|error| format!("Invalid gripper opening or speed: {error}"))?
                else {
                    return Err("expected a gripper command".into());
                };
                ToolOperation::SetGripper {
                    arm,
                    opening,
                    max_joint_speed,
                }
            }
            RobotToolCapability::Job(configuration) => {
                let arguments = parse_job_tool_arguments(arguments, configuration, &self.arm)?;
                ToolOperation::Job {
                    purpose: arguments.purpose,
                    job: Job {
                        steps: arguments.steps,
                    },
                }
            }
            RobotToolCapability::Stop => {
                let _: StopArguments = parse(arguments)?;
                ToolOperation::Stop {
                    arm: self.arm.clone(),
                }
            }
            RobotToolCapability::Rehome => {
                let _: StopArguments = parse(arguments)?;
                ToolOperation::Rehome {
                    arm: self.arm.clone(),
                }
            }
            RobotToolCapability::Observe => {
                let input: ObserveArguments = parse(arguments)?;
                if !(0.0..=10.0).contains(&input.wait_seconds) {
                    return Err("wait_seconds must be between 0 and 10".into());
                }
                ToolOperation::Observe {
                    source: input.source,
                    wait_seconds: input.wait_seconds,
                }
            }
        })
    }

    async fn operation_outcome(
        &self,
        answer: ToolOperationAnswer,
    ) -> crate::Result<RobotToolOutcome> {
        let value = match answer {
            ToolOperationAnswer::Refused { reason, detail } => {
                return Ok(RobotToolOutcome::Refused { reason, detail });
            }
            ToolOperationAnswer::PosePreviews { results } => {
                serde_json::json!({ "results": results.into_iter().map(|candidate| serde_json::json!({"answer": candidate.answer})).collect::<Vec<_>>() })
            }
            ToolOperationAnswer::Observation { state } => {
                serde_json::to_value(state).map_err(|error| {
                    Error::Connection(format!("cannot serialize tool result: {error}"))
                })?
            }
            ToolOperationAnswer::Job { execution } => {
                let job = execution.wait().await?;
                let incomplete = !matches!(job.phase, JobRunPhase::Completed);
                let value = serde_json::to_value(&job).map_err(|error| {
                    Error::Connection(format!("cannot serialize tool result: {error}"))
                })?;
                let uncertain_admission = matches!(
                    job.phase,
                    JobRunPhase::Stopped {
                        failure: ExecutionFailure::AdmissionUnknown { .. }
                            | ExecutionFailure::Authority { .. }
                            | ExecutionFailure::Runtime { .. },
                    }
                );
                return Ok(classify_motion_outcome(
                    job.steps
                        .iter()
                        .flatten()
                        .filter_map(|record| record.record.outcome())
                        .chain(uncertain_admission.then_some(CommandOutcome::Interrupted)),
                    incomplete,
                    value,
                ));
            }
        };
        Ok(RobotToolOutcome::Returned(value))
    }
}

fn single_command_outcome(
    arm: &str,
    result: crate::Result<hebbian_contracts::CommandRecord>,
) -> crate::Result<RobotToolOutcome> {
    let record = match result {
        Ok(record) => record,
        Err(Error::Incomplete { record, .. }) => *record,
        Err(Error::Refused { reason, detail }) => {
            return Ok(RobotToolOutcome::Refused { reason, detail });
        }
        Err(error) => return Err(error),
    };
    command_records_outcome(
        &[ArmRecord {
            arm: arm.to_owned(),
            record,
        }],
        false,
    )
}

fn command_records_outcome(
    records: &[ArmRecord],
    grouped: bool,
) -> crate::Result<RobotToolOutcome> {
    let mut payloads = Vec::with_capacity(records.len());
    let mut targets = Vec::with_capacity(records.len());
    let group_id = records
        .first()
        .and_then(|record| record.record.group_id())
        .map(str::to_owned);
    for record in records {
        let class = record
            .record
            .outcome()
            .map_or(ModelOutcome::Incomplete, ModelOutcome::from);
        targets.push(class.goal_status(record.record.was_limited()));
        payloads.push(serde_json::to_value(&record.record).map_err(|error| {
            Error::Connection(format!("cannot serialize tool result: {error}"))
        })?);
    }
    let status = hebbian_contracts::MODEL_GROUP_STATUSES
        .into_iter()
        .rev()
        .find(|status| targets.contains(status))
        .unwrap_or(hebbian_contracts::GoalStatus::Partial);
    let incomplete = status != hebbian_contracts::GoalStatus::Reached;
    let value = if grouped {
        serde_json::json!({ "group_id": group_id, "status": status, "commands": payloads })
    } else {
        payloads
            .into_iter()
            .next()
            .ok_or_else(|| Error::Connection("missing command record".into()))?
    };
    Ok(classify_motion_outcome(
        records.iter().filter_map(|record| record.record.outcome()),
        incomplete,
        value,
    ))
}

fn classify_motion_outcome(
    outcomes: impl Iterator<Item = CommandOutcome>,
    incomplete: bool,
    value: Value,
) -> RobotToolOutcome {
    let mut interrupted = false;
    for outcome in outcomes.map(ModelOutcome::from) {
        if outcome == ModelOutcome::Faulted {
            return RobotToolOutcome::Faulted(value);
        }
        interrupted |= outcome == ModelOutcome::Interrupted;
    }
    if interrupted {
        RobotToolOutcome::Interrupted(value)
    } else if incomplete {
        RobotToolOutcome::Incomplete(value)
    } else {
        RobotToolOutcome::Returned(value)
    }
}

/// Convert explicit robot tool units and inferred variant tags into server JSON.
///
/// # Errors
/// Returns an error for unlabeled server units, invalid numeric conversions,
/// or a pose goal missing its orientation.
pub fn normalize_robot_tool_arguments(mut arguments: Value) -> std::result::Result<Value, String> {
    convert_model_arguments_to_server_units(&mut arguments)?;
    normalize_arguments(&mut arguments)?;
    if let Some(steps) = arguments.get_mut("steps") {
        hebbian_contracts::tag_job_actions(steps);
    }
    Ok(arguments)
}

// CONSTRAINT: Model-facing units are converted before server variants are parsed.
fn convert_model_arguments_to_server_units(value: &mut Value) -> std::result::Result<(), String> {
    use hebbian_contracts::{MODEL_INPUT_UNITS, ModelInputUnit};

    match value {
        Value::Object(object) => {
            for ModelInputUnit { server_field, .. } in MODEL_INPUT_UNITS {
                if object.contains_key(server_field) {
                    return Err(format!("use explicit model units for {server_field}"));
                }
            }
            for (key, child) in &mut *object {
                if matches!(key.as_str(), "arms" | "goals")
                    && let Value::Object(targets) = child
                {
                    for target in targets.values_mut() {
                        convert_model_arguments_to_server_units(target)?;
                    }
                } else {
                    convert_model_arguments_to_server_units(child)?;
                }
            }
            for ModelInputUnit {
                model_field,
                server_field,
                scale_to_server,
            } in MODEL_INPUT_UNITS
            {
                if let Some(mut field) = object.remove(model_field) {
                    scale_argument(&mut field, scale_to_server)?;
                    object.insert(server_field.into(), field);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                convert_model_arguments_to_server_units(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn scale_argument(value: &mut Value, factor: f64) -> std::result::Result<(), String> {
    match value {
        Value::Array(items) => {
            for item in items {
                scale_argument(item, factor)?;
            }
        }
        Value::Number(number) => {
            let scaled = number
                .as_f64()
                .and_then(|number| serde_json::Number::from_f64(number * factor))
                .ok_or("model unit conversion requires finite numbers")?;
            *number = scaled;
        }
        _ => {}
    }
    Ok(())
}

// CONSTRAINT: The server uses tagged variants while models may omit tags whose fields identify them.
fn normalize_arguments(value: &mut Value) -> std::result::Result<(), String> {
    match value {
        Value::Object(object) => {
            if let Some(at) = object.get_mut("at") {
                normalize_movement(at);
            }
            if let Some(goal) = object.get_mut("goal") {
                normalize_movement(goal);
                if goal.get("kind").and_then(Value::as_str) == Some("pose")
                    && goal.get("orientation").is_none()
                {
                    return Err("A pose goal requires an orientation".into());
                }
            }
            if let Some(Value::Object(targets)) = object.get_mut("goals") {
                for target in targets.values_mut() {
                    normalize_movement(target);
                }
            }
            if let Some(Value::Object(orientation)) = object.get_mut("orientation")
                && !orientation.contains_key("kind")
            {
                let kind = if orientation.contains_key("quaternion") {
                    Some("quaternion")
                } else if orientation.contains_key("approach") {
                    Some("grasp")
                } else {
                    None
                };
                if let Some(kind) = kind {
                    orientation.insert("kind".into(), Value::String(kind.into()));
                }
            }
            for child in object.values_mut() {
                normalize_arguments(child)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize_arguments(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn normalize_movement(value: &mut Value) {
    if let Value::Object(goal) = value
        && !goal.contains_key("kind")
    {
        let kind = if goal.contains_key("joints") {
            Some("joints")
        } else if goal.contains_key("position") {
            Some("pose")
        } else {
            None
        };
        if let Some(kind) = kind {
            goal.insert("kind".into(), Value::String(kind.into()));
        }
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::{RobotToolOutcome, command_records_outcome};
    use hebbian_contracts::ArmRecord;

    #[test]
    fn tool_input_units_match_the_server_contract() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/model-input-units.json"))
                .unwrap();
        let mut arguments = fixture["arguments"].clone();
        super::convert_model_arguments_to_server_units(&mut arguments).unwrap();
        assert_eq!(arguments, fixture["server_command"]);
    }

    #[test]
    fn grouped_motion_distinguishes_faults_from_interruptions() {
        let examples: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/model-command-outcomes.json"
        ))
        .unwrap();
        let record_with_outcome = |outcome: &str| {
            let mut record = examples[0]["record"].clone();
            if outcome == "interrupted" {
                record["phase"] = serde_json::json!({
                    "kind": "outcome_unknown",
                    "finished_unix_nano": "2000000000"
                });
            } else {
                record["phase"]["completion"]["outcome"] = serde_json::json!(outcome);
            }
            ArmRecord {
                arm: outcome.into(),
                record: serde_json::from_value(record).unwrap(),
            }
        };
        assert!(matches!(
            command_records_outcome(&[record_with_outcome("interrupted")], true).unwrap(),
            RobotToolOutcome::Interrupted(_)
        ));
        assert!(matches!(
            command_records_outcome(
                &[
                    record_with_outcome("interrupted"),
                    record_with_outcome("faulted")
                ],
                true,
            )
            .unwrap(),
            RobotToolOutcome::Faulted(_)
        ));
    }

    #[test]
    fn group_outcomes_match_the_shared_examples() {
        let examples: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../../tests/fixtures/model-command-outcomes.json"
        ))
        .unwrap();
        for example in examples {
            for grouped in [true, false] {
                let mut record_data = example["record"].clone();
                record_data["command"]["destination_joints"] = serde_json::json!([0.123_456_789]);
                record_data["command"]["joint_speed"] = serde_json::json!(0.123_456_789);
                let record: hebbian_contracts::CommandRecord =
                    serde_json::from_value(record_data.clone()).unwrap();
                assert_eq!(
                    serde_json::to_value(record.goal_status()).unwrap(),
                    example["expected_status"],
                );
                let outcome = command_records_outcome(
                    &[ArmRecord {
                        arm: "follower".into(),
                        record,
                    }],
                    grouped,
                )
                .unwrap();
                let incomplete = match &outcome {
                    RobotToolOutcome::Returned(_) => false,
                    RobotToolOutcome::Incomplete(_) => true,
                    actual => panic!("unexpected outcome: {actual:?}"),
                };
                assert_eq!(incomplete, example["expected_error"]);
                let result = super::RobotToolResult::new("test-call".into(), outcome);
                let value = result.data();
                let raw_record = if grouped {
                    &value["commands"][0]
                } else {
                    &value
                };
                assert_eq!(raw_record, &record_data);
                let model = result.model_data();
                let model_record = if grouped {
                    &model["commands"][0]
                } else {
                    &model
                };
                assert!(model_record.get("checkpoints").is_none());
                assert!(model_record.get("accepted_unix_nano").is_none());
                assert_eq!(
                    model_record["destination_joints_degrees"],
                    serde_json::json!([7.1])
                );
                assert_eq!(model_record["joint_speed_degrees_per_second"], 7.1);
                if grouped {
                    assert_eq!(value["status"], example["expected_status"]);
                } else {
                    assert_eq!(
                        value["phase"]["completion"]["outcome"],
                        example["record"]["phase"]["completion"]["outcome"]
                    );
                }
            }
        }
    }
}
