#[path = "generated/server_commands.rs"]
mod commands;
#[path = "http.rs"]
pub(crate) mod http;

pub use http::CameraJpeg;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use backon::Retryable as _;
use hebbian_contracts::{
    CommandAnswer, CommandOutcome, CommandRecord, CommandSubmissionRequest, ControlCommand,
    ControlGroupCommand, ControlGroupRecord, Job, JobContinuation, JobProgram, JobRun, JobStep,
    PoseOrientation, PosePreviewBatchRequest, PosePreviewCandidate, PreviewPose, RejectionReason,
    RobotState, RunEvent, ServerInstance, SubmitJobRunRequest, TraceContext, TraceSpan,
};
use tokio::sync::{Mutex, broadcast, watch};

use crate::api::{RobotSelector, RuaApi};
use crate::authentication::ServerAuthentication;
use crate::connection::{
    DiagnosticReporter, EVENT_STREAM_CLOSED, EventReader, HandshakeError, RunUpdate, Shared,
};
use crate::error::{Error, Result};
use crate::robot_location::{RobotEndpoint, RobotLocation};
use crate::session::ConnectionSlot;

/// The robot ID a synchronous open needs. Aliases need an API lookup.
pub const DEFAULT_SERVER: &str = "http://127.0.0.1:8792";
/// Default address of the direct media listener, for clients opting out of forwarding.
pub const DEFAULT_MEDIA_SERVER: &str = "http://127.0.0.1:8781";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// Allow time for groups that return home before disabling.
const RETURN_HOME_TIMEOUT: Duration = Duration::from_mins(5);
/// How long a command's outcome is awaited across a lost connection.
const DISCONNECT_PATIENCE: Duration = Duration::from_secs(30);

/// Where to connect and what to resume.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// The RUA API URL, such as `http://127.0.0.1:8792`.
    pub server: String,
    /// The robot ID or your alias for it. Without one, the API must offer exactly one robot.
    pub robot: Option<String>,
    /// Resume the run telemetry stream after this sequence number; `Some(0)`
    /// replays everything retained, `None` starts at the newest record.
    pub run_after: Option<u64>,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            server: DEFAULT_SERVER.to_owned(),
            robot: None,
            run_after: None,
        }
    }
}

impl ConnectOptions {
    /// Options for one robot of the API at `server`.
    #[must_use]
    pub fn robot(server: &str, robot: &str) -> Self {
        Self {
            server: server.to_owned(),
            robot: Some(robot.to_owned()),
            run_after: None,
        }
    }
}

/// What a command carries beyond its control group and body.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommandOptions {
    /// Camera availability required for motion jobs.
    pub required_cameras: Vec<hebbian_contracts::SnapshotName>,
    /// The operation identity to use for retries, status, and cancellation.
    pub operation_id: Option<uuid::Uuid>,
    /// Optional joint acceleration cap for planned control group moves, in rad/s².
    pub max_joint_acceleration: Option<f64>,
    /// Optional joint jerk cap for planned control group moves, in rad/s³.
    pub max_joint_jerk: Option<f64>,
    /// The caller's trace context; the command's record carries it.
    pub trace_context: Option<TraceContext>,
    pub job_trace_context: Option<hebbian_contracts::JobTraceContext>,
    /// Per control group, the revision the caller last read (`ControlGroupState::revision`); the
    /// server refuses a command as `StaleRevision` once that control group's revision has
    /// moved on, so nothing acts on an interrupted view of the world.
    pub expected_revisions: BTreeMap<String, u64>,
}

/// A connection to a server. Cheap to clone; its event stream closes when the last
/// clone is dropped.
#[derive(Clone)]
pub struct RuaClient {
    pub(crate) reader: Arc<EventReader>,
    pub(crate) endpoint: Arc<RobotEndpoint>,
    http: reqwest::Client,
    tracked_jobs: Option<Arc<Mutex<BTreeSet<String>>>>,
    pub(crate) connection: Arc<ConnectionSlot>,
}

/// Optional metadata for a source job submission.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JobSubmissionOptions {
    pub expected_revisions: BTreeMap<String, u64>,
    pub required_cameras: Vec<hebbian_contracts::SnapshotName>,
    pub operator: Option<hebbian_contracts::JobOperator>,
    pub operation_id: Option<uuid::Uuid>,
    pub capture_cameras: Vec<hebbian_contracts::SnapshotName>,
    pub demonstration_label: Option<String>,
    pub trace_context: Option<hebbian_contracts::JobTraceContext>,
}

/// Options for continuing a run or submitting a retained compilation.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetainedJobSubmissionOptions {
    pub operation_id: Option<uuid::Uuid>,
    pub required_cameras: Vec<hebbian_contracts::SnapshotName>,
    pub trace_context: Option<hebbian_contracts::JobTraceContext>,
}

/// Execution inputs for a continuation of a retained job.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JobContinuationOptions {
    pub operation_id: Option<uuid::Uuid>,
    pub expected_revisions: BTreeMap<String, u64>,
    pub capture_cameras: Vec<hebbian_contracts::SnapshotName>,
    pub required_cameras: Vec<hebbian_contracts::SnapshotName>,
    pub trace_context: Option<hebbian_contracts::JobTraceContext>,
}

/// An accepted job run identified by its durable job ID.
pub struct JobRunHandle {
    server: RuaClient,
    job_run_id: String,
}

impl JobRunHandle {
    #[must_use]
    pub fn id(&self) -> &str {
        &self.job_run_id
    }

    /// # Errors
    /// The execution is unavailable.
    pub async fn status(&self) -> Result<JobRun> {
        self.server.inspect_run(&self.job_run_id).await
    }

    /// # Errors
    /// The server cannot report completion.
    pub async fn wait(&self) -> Result<JobRun> {
        loop {
            if let Some(record) =
                retry_operation_request(|| self.server.wait_job_run_completion(&self.job_run_id))
                    .await?
            {
                if let Some(tracked) = &self.server.tracked_jobs {
                    tracked.lock().await.remove(&self.job_run_id);
                }
                return Ok(record);
            }
        }
    }

    /// Wait for a single-group motion and return its command record.
    ///
    /// # Errors
    /// Returns a refusal or an incomplete outcome.
    async fn wait_for_command(&self) -> Result<CommandRecord> {
        let records = self.wait_for_motion_records().await?;
        let [entry]: [ControlGroupRecord; 1] = records
            .try_into()
            .map_err(|_| Error::Connection("expected one control group record".into()))?;
        completed(entry.record)
    }

    async fn wait_for_motion_records(&self) -> Result<Vec<ControlGroupRecord>> {
        let run = self.wait().await?;
        if run.requested_steps.len() != 1 {
            return Err(Error::Connection("expected a one-step motion job".into()));
        }
        self.server.motion_records(run).await
    }

    /// # Errors
    /// The server cannot confirm the cancellation request.
    pub async fn cancel(&self) -> Result<()> {
        self.server.cancel_job_run(&self.job_run_id).await
    }
}

impl RuaClient {
    async fn submission_instance(&self) -> Result<String> {
        if let Some(instance) = self.reader.observations().connected_instance() {
            return Ok(instance);
        }
        Ok(self.get_server_instance().await?.id)
    }

    pub(crate) fn with_job_tracking(mut self) -> Self {
        self.tracked_jobs = Some(Arc::default());
        self
    }

    pub(crate) async fn cancel_tracked_jobs(&self) -> Result<()> {
        let Some(tracked) = &self.tracked_jobs else {
            return Ok(());
        };
        let operations = tracked.lock().await.clone();
        let mut result = Ok(());
        for id in operations {
            match self.cancel_job_run(&id).await {
                Ok(()) => {
                    tracked.lock().await.remove(&id);
                }
                Err(error) => result = Err(error),
            }
        }
        result
    }

    /// Start a job and wait until it ends; inspect `phase` for how.
    ///
    /// # Errors
    /// As [`RuaClient::start_job`] and [`RuaClient::wait_for_job_run`].
    pub async fn run_job(&self, job: Job, purpose: String) -> Result<JobRun> {
        self.start_job_execution(job, Vec::new(), purpose)
            .await?
            .wait()
            .await
    }

    /// Submit an ordered job and return its identifier.
    ///
    /// # Errors
    /// [`Error::Refused`] when the server refuses the request.
    pub async fn start_job(&self, job: Job, purpose: String) -> Result<String> {
        self.start_job_with_cameras(job, Vec::new(), purpose).await
    }

    /// Start a job with best-effort server camera capture.
    /// # Errors
    /// The server refuses the request or the connection fails.
    pub async fn start_job_with_cameras(
        &self,
        job: Job,
        capture_cameras: Vec<hebbian_contracts::SnapshotName>,
        purpose: String,
    ) -> Result<String> {
        Ok(self
            .start_job_execution(job, capture_cameras, purpose)
            .await?
            .job_run_id)
    }

    /// Start a compiled job and return its durable job handle.
    /// # Errors
    /// The server refused admission or could not be reached.
    pub async fn start_job_execution(
        &self,
        job: Job,
        capture_cameras: Vec<hebbian_contracts::SnapshotName>,
        purpose: String,
    ) -> Result<JobRunHandle> {
        self.start_job_execution_with(
            job,
            purpose,
            JobSubmissionOptions {
                capture_cameras,
                ..JobSubmissionOptions::default()
            },
        )
        .await
    }

    /// Submit a job with optional recording and demonstration metadata.
    ///
    /// # Errors
    /// The server rejected the job or could not be reached.
    pub async fn start_job_execution_with(
        &self,
        job: Job,
        purpose: String,
        options: JobSubmissionOptions,
    ) -> Result<JobRunHandle> {
        Box::pin(self.start_program(JobProgram::Source { job }, purpose, options)).await
    }

    pub(crate) async fn start_program(
        &self,
        program: JobProgram,
        purpose: String,
        options: JobSubmissionOptions,
    ) -> Result<JobRunHandle> {
        let submission = SubmitJobRunRequest {
            server_instance_id: self.submission_instance().await?,
            await_first_admission: false,
            purpose,
            trace_context: options.trace_context,
            request_id: options
                .operation_id
                .unwrap_or_else(uuid::Uuid::new_v4)
                .to_string(),
            program,
            expected_revisions: options.expected_revisions,
            capture_cameras: options.capture_cameras,
            required_cameras: options.required_cameras,
            demonstration_label: options.demonstration_label,
            operator: options.operator,
        };
        let job_run_id = if let Some(tracked) = &self.tracked_jobs {
            let mut pending = Arc::clone(tracked).lock_owned().await;
            pending.insert(submission.request_id.clone());
            let server = self.clone();
            // WHY: Finish admission even when the caller cancels its wait, so
            // cleanup cannot race ahead of the server's job reservation.
            tokio::spawn(async move {
                let result =
                    retry_operation_request(|| server.submit_job_run_http(&submission)).await;
                match &result {
                    Ok(job_run_id) => {
                        pending.remove(&submission.request_id);
                        pending.insert(job_run_id.clone());
                    }
                    Err(Error::Refused { .. }) => {
                        pending.remove(&submission.request_id);
                    }
                    Err(_) => {}
                }
                result
            })
            .await
            .map_err(|error| Error::Connection(format!("Job submission task failed: {error}")))??
        } else {
            retry_operation_request(|| self.submit_job_run_http(&submission)).await?
        };
        Ok(JobRunHandle {
            server: self.clone(),
            job_run_id,
        })
    }

    /// Start new work linked to a retained terminal execution.
    ///
    /// # Errors
    /// The prior execution is still running or unavailable, the replacement is invalid,
    /// or the server refuses admission.
    pub async fn continue_job_execution(
        &self,
        prior_job_run_id: &str,
        remaining: Job,
        options: JobContinuationOptions,
        purpose: String,
    ) -> Result<JobRunHandle> {
        let submission = SubmitJobRunRequest {
            server_instance_id: self.submission_instance().await?,
            await_first_admission: false,
            operator: None,
            demonstration_label: None,
            purpose,
            required_cameras: options.required_cameras,
            trace_context: options.trace_context,
            request_id: options
                .operation_id
                .unwrap_or_else(uuid::Uuid::new_v4)
                .to_string(),
            program: JobProgram::Continue {
                prior_job_run_id: prior_job_run_id.to_owned(),
                remaining,
            },
            expected_revisions: options.expected_revisions,
            capture_cameras: options.capture_cameras,
        };
        let job_run_id = retry_operation_request(|| self.submit_job_run_http(&submission)).await?;
        Ok(JobRunHandle {
            server: self.clone(),
            job_run_id,
        })
    }

    /// Submit a retained compilation with fresh authority and live admission checks.
    ///
    /// # Errors
    /// The compilation expired, became incompatible, or admission was refused.
    pub async fn start_compiled_job(
        &self,
        compilation_id: &str,
        expected_revisions: BTreeMap<String, u64>,
        required_cameras: Vec<hebbian_contracts::SnapshotName>,
        purpose: String,
    ) -> Result<String> {
        self.submit_compiled_job(
            compilation_id,
            expected_revisions,
            None,
            required_cameras,
            purpose,
        )
        .await
    }

    /// Run a new compilation linked to a finished execution.
    ///
    /// # Errors
    /// The parent is unavailable or active, or normal submission checks fail.
    pub async fn continue_compiled_job(
        &self,
        compilation_id: &str,
        expected_revisions: BTreeMap<String, u64>,
        prior_job_run_id: String,
        required_cameras: Vec<hebbian_contracts::SnapshotName>,
        purpose: String,
    ) -> Result<String> {
        self.submit_compiled_job(
            compilation_id,
            expected_revisions,
            Some(prior_job_run_id),
            required_cameras,
            purpose,
        )
        .await
    }

    ///
    /// # Errors
    /// The compilation is invalid or the server refused admission.
    pub async fn submit_compiled_job(
        &self,
        compilation_id: &str,
        expected_revisions: BTreeMap<String, u64>,
        prior_job_run_id: Option<String>,
        required_cameras: Vec<hebbian_contracts::SnapshotName>,
        purpose: String,
    ) -> Result<String> {
        Ok(self
            .start_compiled_job_execution(
                compilation_id,
                expected_revisions,
                prior_job_run_id,
                required_cameras,
                purpose,
            )
            .await?
            .job_run_id)
    }

    /// Start a compiled job and return its durable job handle.
    /// # Errors
    /// The server refused admission or could not be reached.
    pub async fn start_compiled_job_execution(
        &self,
        compilation_id: &str,
        expected_revisions: BTreeMap<String, u64>,
        prior_job_run_id: Option<String>,
        required_cameras: Vec<hebbian_contracts::SnapshotName>,
        purpose: String,
    ) -> Result<JobRunHandle> {
        self.start_compiled_job_execution_with_options(
            compilation_id,
            expected_revisions,
            prior_job_run_id,
            purpose,
            RetainedJobSubmissionOptions {
                required_cameras,
                ..Default::default()
            },
        )
        .await
    }

    /// Start a compiled job with a caller-supplied request ID and trace metadata.
    ///
    /// # Errors
    /// The compilation is invalid or the server refuses admission.
    pub async fn start_compiled_job_execution_with_options(
        &self,
        compilation_id: &str,
        expected_revisions: BTreeMap<String, u64>,
        prior_job_run_id: Option<String>,
        purpose: String,
        options: RetainedJobSubmissionOptions,
    ) -> Result<JobRunHandle> {
        let continuation = if let Some(prior_job_run_id) = prior_job_run_id {
            let prior = self.inspect_run(&prior_job_run_id).await?;
            Some(JobContinuation {
                prior_job_run_id,
                parent_attempted_steps: prior.first_unattempted_step(),
            })
        } else {
            None
        };
        let submission = SubmitJobRunRequest {
            server_instance_id: self.submission_instance().await?,
            await_first_admission: false,
            operator: None,
            demonstration_label: None,
            capture_cameras: vec![],
            purpose,
            required_cameras: options.required_cameras,
            trace_context: options.trace_context,
            request_id: options
                .operation_id
                .unwrap_or_else(uuid::Uuid::new_v4)
                .to_string(),
            program: JobProgram::Compiled {
                compilation_id: compilation_id.to_owned(),
                continuation,
            },
            expected_revisions,
        };
        let job_run_id = retry_operation_request(|| self.submit_job_run_http(&submission)).await?;
        Ok(JobRunHandle {
            server: self.clone(),
            job_run_id,
        })
    }

    /// Execute a retained compilation and wait for its actual outcome.
    ///
    /// # Errors
    /// Submission fails, or the server cannot report the execution outcome.
    pub async fn run_compiled_job(
        &self,
        compilation_id: &str,
        expected_revisions: BTreeMap<String, u64>,
        required_cameras: Vec<hebbian_contracts::SnapshotName>,
        purpose: String,
    ) -> Result<JobRun> {
        self.start_compiled_job_execution(
            compilation_id,
            expected_revisions,
            None,
            required_cameras,
            purpose,
        )
        .await?
        .wait()
        .await
    }

    /// Save an agent history event. Retries reuse its original event ID and payload.
    ///
    /// # Errors
    /// The server refused the event or could not be reached before the deadline.
    pub async fn record_agent_history_event(
        &self,
        event: &hebbian_contracts::AgentHistoryEvent,
    ) -> Result<()> {
        retry_operation_request(|| self.record_agent_history_event_http(event)).await
    }

    /// Connect to the only robot of the API at `server`, such as `http://127.0.0.1:8792`.
    ///
    /// # Errors
    /// [`Error::Connection`] when the server cannot be reached, or
    /// [`Error::RobotSelection`] when it does not offer exactly one robot.
    pub async fn connect(server: &str) -> Result<Self> {
        let options = ConnectOptions {
            server: server.to_owned(),
            ..ConnectOptions::default()
        };
        Ok(Self::connect_with(options).await?.0)
    }

    /// Connect, also returning the run telemetry stream from the first message
    /// on, resumed after `options.run_after`.
    ///
    /// # Errors
    /// [`Error::Connection`] when the URL is not http(s) or the server cannot be reached.
    pub async fn connect_with(
        options: ConnectOptions,
    ) -> Result<(Self, broadcast::Receiver<RunUpdate>)> {
        Self::connect_with_token(options, None).await
    }

    /// Connect with an optional bearer token scoped to the API origin. Resolves
    /// the robot's alias, or the only robot, through the API first.
    ///
    /// # Errors
    /// The options or token are invalid, no single robot matches, or the server cannot be reached.
    pub async fn connect_with_token(
        options: ConnectOptions,
        bearer_token: Option<&str>,
    ) -> Result<(Self, broadcast::Receiver<RunUpdate>)> {
        let api = RuaApi::open(&options.server, bearer_token)?;
        let server = Self::connect_through(&api, options).await?;
        let run_updates = server.run_updates();
        server.wait_until_connected().await?;
        Ok((server, run_updates))
    }

    /// Open a client for the robot `options.robot` selects, through an API client
    /// whose credentials it shares.
    ///
    /// # Errors
    /// No single robot matches, or the API cannot be reached.
    pub async fn connect_through(api: &RuaApi, options: ConnectOptions) -> Result<Self> {
        let selector = RobotSelector::parse(options.robot.as_deref());
        let robot = api.find_robot(&selector).await?;
        Self::open_robot(api, &robot.id, options.run_after)
    }

    /// Open a client for one robot by ID, sharing the API client's credentials.
    /// Starts no requests.
    ///
    /// # Errors
    /// The robot ID cannot extend the API URL, or the HTTP client could not be built.
    pub fn open_robot(api: &RuaApi, robot_id: &str, run_after: Option<u64>) -> Result<Self> {
        Self::open_authenticated(
            RobotLocation::known(api.robot_url(robot_id)?.as_str()),
            run_after,
            api.authentication().clone(),
            None,
        )
    }

    /// Open a client for the robot `selector` picks, sharing the API client's
    /// credentials and sending background warnings to the caller's logger.
    /// Starts no requests: an alias or the API's only robot is found on first use.
    ///
    /// # Errors
    /// A robot ID cannot extend the API URL, or the HTTP client could not be built.
    pub fn open_selected_robot_with_diagnostic_reporter(
        api: &RuaApi,
        selector: RobotSelector,
        run_after: Option<u64>,
        reporter: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::open_authenticated(
            RobotLocation::selected(api, selector)?,
            run_after,
            api.authentication().clone(),
            Some(Box::new(reporter)),
        )
    }

    fn open_authenticated(
        location: RobotLocation,
        run_after: Option<u64>,
        authentication: ServerAuthentication,
        diagnostic_reporter: Option<DiagnosticReporter>,
    ) -> Result<Self> {
        let http = authentication
            .configure(reqwest::Client::builder().timeout(REPLY_TIMEOUT))
            .build()?;
        let endpoint = Arc::new(RobotEndpoint {
            location,
            authentication,
        });
        let shared = Shared::new(Arc::clone(&endpoint), run_after)
            .with_diagnostic_reporter(diagnostic_reporter);
        Ok(Self {
            reader: Arc::new(EventReader::new(shared)),
            endpoint,
            http,
            tracked_jobs: None,
            connection: Arc::default(),
        })
    }

    /// Stop the event reader for this server and its clones.
    pub fn close_event_stream(&self) {
        self.reader.close();
    }

    /// Wait for the first usable stream handshake.
    ///
    /// # Errors
    /// The event stream was closed, the initial connection failed, or the deadline elapsed.
    pub async fn wait_until_connected(&self) -> Result<()> {
        // INVARIANT: A robot that cannot be found is a selection error, not a stream
        // outage. Finding it shares CONNECT_TIMEOUT with the handshake, and a refused
        // connection fails at once.
        let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
        let found = tokio::time::timeout_at(deadline, self.endpoint.location.url())
            .await
            .map_err(|_| Error::Timeout("finding the robot"))?;
        found?;
        let stream = self.reader.start();
        let connected = tokio::time::timeout_at(
            deadline,
            stream.wait_for(crate::connection::Inner::handshake_result),
        )
        .await
        .map_err(|_| Error::Connection(format!("no connection to {}", self.endpoint.location)))?;
        connected.map_err(|error| match error {
            HandshakeError::Closed => Error::Connection(EVENT_STREAM_CLOSED.into()),
            HandshakeError::Refused(error) => Error::Connection(format!(
                "no server answered at {}: {error}. Check that `serve` is running and the server URL and port are right",
                self.endpoint.location
            )),
        })
    }

    /// The server's latest state: pushed ten times a second, so this is cached.
    ///
    /// # Errors
    /// [`Error::Timeout`] when no state arrives or [`Error::Connection`] when the event stream is closed.
    pub async fn state(&self) -> Result<RobotState> {
        tokio::time::timeout(CONNECT_TIMEOUT, async {
            self.endpoint.location.url().await?;
            self.wait_for_live_state(|_| true).await
        })
        .await
        .map_err(|_| Error::Timeout("the server state"))?
    }

    /// Waits for a state frame that satisfies `predicate`, for example every control group
    /// reporting a sample after the server starts, and returns it. Checks the
    /// latest frame first.
    ///
    /// # Errors
    /// [`Error::Timeout`] when no frame satisfies it in time or [`Error::Connection`] when the event stream is closed.
    pub async fn wait_for_state(
        &self,
        predicate: impl FnMut(&RobotState) -> bool,
    ) -> Result<RobotState> {
        tokio::time::timeout(REPLY_TIMEOUT, self.wait_for_live_state(predicate))
            .await
            .map_err(|_| Error::Timeout("the awaited server state"))?
    }

    async fn wait_for_live_state(
        &self,
        mut predicate: impl FnMut(&RobotState) -> bool,
    ) -> Result<RobotState> {
        let stream = self.reader.start();
        loop {
            let (cursor, state) = stream
                .wait_for(|inner| {
                    if inner.stream_closed() {
                        return Some(Err(Error::Connection(EVENT_STREAM_CLOSED.into())));
                    }
                    Some(Ok((inner.observation_cursor(), inner.state.clone()?)))
                })
                .await?;
            if predicate(&state) {
                return Ok(state);
            }
            stream.wait_for_observation(cursor).await;
        }
    }

    /// Current state frame and reconnect generation, captured under one lock.
    #[must_use]
    pub fn observation_cursor(&self) -> (u64, u64) {
        self.reader.observations().observation_cursor()
    }

    /// Wait until a state frame arrives or the connection drops.
    pub async fn wait_for_observation(&self, cursor: (u64, u64)) {
        self.reader.start().wait_for_observation(cursor).await;
    }

    /// Wait for the next sequence snapshot after a caller's last revision.
    ///
    /// # Errors
    /// [`Error::Connection`] when the event stream is closed.
    pub async fn next_job_run(&self, revision: u64) -> Result<(u64, Option<JobRun>)> {
        self.reader
            .start()
            .wait_for(|inner| {
                if inner.stream_closed() {
                    return Some(Err(Error::Connection(EVENT_STREAM_CLOSED.into())));
                }
                (inner.job_run_revision > revision)
                    .then(|| Ok((inner.job_run_revision, inner.job_run.clone())))
            })
            .await
    }

    /// The current or most recent job, as the server pushes it. A slow reader
    /// sees the newest value, not every intermediate one. The channel closes
    /// when the event reader closes.
    #[must_use]
    pub fn job_run_updates(&self) -> watch::Receiver<Option<JobRun>> {
        let updates = self.reader.observations().subscribe_job_run();
        self.reader.start();
        updates
    }

    /// Live run telemetry from now on; use [`RuaClient::connect_with`] to resume.
    /// The channel closes when the event reader closes.
    #[must_use]
    pub fn run_updates(&self) -> broadcast::Receiver<RunUpdate> {
        let updates = self.reader.observations().subscribe_run();
        self.reader.start();
        updates
    }

    async fn run_single_submission(
        &self,
        control_group: &str,
        command: ControlCommand,
        options: CommandOptions,
    ) -> Result<Vec<ControlGroupRecord>> {
        let submission = CommandSubmissionRequest {
            operation_id: options
                .operation_id
                .unwrap_or_else(uuid::Uuid::new_v4)
                .to_string(),
            server_instance_id: self.submission_instance().await?,
            control_group: control_group.to_owned(),
            command,
            expected_revision: options.expected_revisions.get(control_group).copied(),
            trace_context: options.trace_context,
        };
        self.submit_and_finish_command(
            &submission.operation_id,
            &submission.server_instance_id,
            match command {
                ControlCommand::Disable { immediately: false } => RETURN_HOME_TIMEOUT,
                ControlCommand::Disable { immediately: true }
                | ControlCommand::Enable
                | ControlCommand::ApproveRecovery
                | ControlCommand::ClearFault
                | ControlCommand::Stop => REPLY_TIMEOUT,
            },
            || self.submit_command_http(&submission),
        )
        .await
    }

    async fn submit_and_finish_command<
        SubmissionFuture: Future<Output = Result<CommandAnswer>> + Send,
    >(
        &self,
        operation_id: &str,
        server_instance_id: &str,
        submission_timeout: Duration,
        submit: impl Fn() -> SubmissionFuture + Send,
    ) -> Result<Vec<ControlGroupRecord>> {
        if let CommandAnswer::Refused { reason, detail } =
            retry_operation_request_within(submission_timeout, submit).await?
        {
            return Err(Error::Refused { reason, detail });
        }
        let instance = ServerInstance {
            id: server_instance_id.to_owned(),
        };
        let completion = loop {
            if let Some(completion) =
                retry_operation_request(|| self.wait_operation_http(operation_id, &instance))
                    .await?
            {
                break completion;
            }
        };
        let sequence = completion.state_sequence.parse().map_err(|_| {
            Error::Connection("Invalid server completion event sequence".to_owned())
        })?;
        tokio::time::timeout(
            REPLY_TIMEOUT,
            self.reader
                .observations()
                .wait_for_state_event(server_instance_id, sequence),
        )
        .await
        .map_err(|_| Error::Timeout("the server state after command completion"))?;
        Ok(completion.records)
    }

    /// Submit immediate control with a trace context and expected revision.
    ///
    /// # Errors
    /// Returns a server refusal or an incomplete outcome.
    pub async fn run_control(
        &self,
        control_group: &str,
        command: ControlCommand,
        options: CommandOptions,
    ) -> Result<CommandRecord> {
        let [finished]: [ControlGroupRecord; 1] = self
            .run_single_submission(control_group, command, options)
            .await?
            .try_into()
            .map_err(|_| Error::Connection("expected one finished record".into()))?;
        completed(finished.record)
    }

    pub(crate) async fn run_rehome_step(
        &self,
        control_group: &str,
        options: CommandOptions,
    ) -> Result<CommandRecord> {
        self.start_motion_step(
            JobStep::single(control_group, ControlGroupCommand::Rehome),
            options,
        )
        .await?
        .wait_for_command()
        .await
    }

    async fn start_motion_step(
        &self,
        step: JobStep,
        options: CommandOptions,
    ) -> Result<JobRunHandle> {
        let expected_revisions = options
            .expected_revisions
            .into_iter()
            .filter(|(control_group, _)| step.control_groups.contains_key(control_group))
            .collect();
        self.start_job_execution_with(
            Job { steps: vec![step] },
            "Execute a motion command".into(),
            JobSubmissionOptions {
                expected_revisions,
                operation_id: options.operation_id,
                required_cameras: options.required_cameras,
                trace_context: options.job_trace_context.or_else(|| {
                    options
                        .trace_context
                        .map(|trace| hebbian_contracts::JobTraceContext {
                            trace: Some(trace),
                            task_id: None,
                            turn_id: None,
                            tool_call_id: None,
                        })
                }),
                ..Default::default()
            },
        )
        .await
        .map_err(|error| match error {
            Error::Http { status: 422, body } => Error::Refused {
                reason: RejectionReason::InvalidTarget,
                detail: body,
            },
            other @ (Error::Connection(_)
            | Error::Refused { .. }
            | Error::Incomplete { .. }
            | Error::Timeout(_)
            | Error::CameraUnavailable { .. }
            | Error::FrameTooLarge(_)
            | Error::RobotSelection(_)
            | Error::Http { .. }) => other,
        })
    }

    async fn motion_records(&self, run: JobRun) -> Result<Vec<ControlGroupRecord>> {
        let records = run.steps.into_iter().flatten().collect::<Vec<_>>();
        if records.is_empty()
            && let hebbian_contracts::JobRunPhase::Stopped { failure } = run.phase
        {
            return Err(Error::Refused {
                reason: match &failure {
                    hebbian_contracts::ExecutionFailure::Preparation { reason, .. }
                    | hebbian_contracts::ExecutionFailure::Admission { reason, .. } => *reason,
                    hebbian_contracts::ExecutionFailure::DispatchNotStarted { .. }
                    | hebbian_contracts::ExecutionFailure::AdmissionUnknown { .. }
                    | hebbian_contracts::ExecutionFailure::Execution { .. }
                    | hebbian_contracts::ExecutionFailure::Cancellation { .. }
                    | hebbian_contracts::ExecutionFailure::Authority { .. }
                    | hebbian_contracts::ExecutionFailure::Runtime { .. } => {
                        RejectionReason::ControlGroupBusy
                    }
                },
                detail: failure.detail().to_owned(),
            });
        }
        // WHY: The completion reply can reach the client ahead of its control group-state event.
        let _ = tokio::time::timeout(
            REPLY_TIMEOUT,
            self.reader.observations().wait_for(|inner| {
                if !inner.is_connected() {
                    return Some(());
                }
                let state = inner.state.as_ref()?;
                records
                    .iter()
                    .filter(|entry| !entry.record.is_pending())
                    .all(|entry| {
                        state.control_groups.iter().any(|sample| {
                            sample.control_group == entry.control_group
                                && sample.active_command.as_ref().is_none_or(|active| {
                                    active.command_id != entry.record.command_id
                                })
                                && (sample.sampled_unix_nano.is_none()
                                    || sample.last_command.as_ref().is_some_and(|last| {
                                        last.command_id == entry.record.command_id
                                            || last.finished_unix_nano()
                                                >= entry.record.finished_unix_nano()
                                    }))
                        })
                    })
                    .then_some(())
            }),
        )
        .await;
        Ok(records)
    }

    /// Wait for a command's record to finish, across reconnects.
    ///
    /// # Errors
    /// [`Error::Connection`] when the event stream closes before the record arrives
    /// or the server stays unreachable for 30 s.
    pub async fn wait_for_outcome(&self, command_id: &str) -> Result<CommandRecord> {
        let stream = self.reader.start();
        let finished = stream.wait_for(|inner| {
            if let Some(record) = inner
                .record(command_id)
                .filter(|record| !record.record.is_pending())
            {
                Some(Ok(record.clone()))
            } else {
                inner
                    .stream_closed()
                    .then(|| Err(Error::Connection(EVENT_STREAM_CLOSED.into())))
            }
        });
        let ControlGroupRecord {
            control_group: command_control_group,
            record,
        } = tokio::select! {
            record = finished => record?,
            () = stream.wait_for_continuous_disconnect(DISCONNECT_PATIENCE) => {
                return Err(Error::Connection(format!(
                    "{} has been unreachable for too long",
                    self.endpoint.location
                )));
            }
        };
        // CONSTRAINT: The server shows a command as its control group's last command only once it finished and
        // its resting sample was handled, so a state read afterwards shows where the control group
        // came to rest. Commands that finish in one cycle show only the latest, so the
        // wait ends at that control group's last command that finished at or after this one. A lost
        // connection ends it too.
        let finished_unix_nano = record.finished_unix_nano();
        stream
            .wait_for(|inner| {
                let Some(state) = &inner.state else {
                    return (!inner.is_connected()).then_some(());
                };
                let sample = state
                    .control_groups
                    .iter()
                    .find(|sample| sample.control_group == command_control_group)?;
                if sample
                    .active_command
                    .as_ref()
                    .is_some_and(|active| active.command_id.as_str() == command_id)
                {
                    return None;
                }
                sample
                    .last_command
                    .as_ref()
                    .is_some_and(|last| {
                        last.command_id.as_str() == command_id
                            || last.finished_unix_nano() >= finished_unix_nano
                    })
                    .then_some(())
            })
            .await;
        Ok(record)
    }

    /// Where a control group would take the tool toward each of several independent poses, in input
    /// order; nothing moves. Each answer is a projection or a refusal, never an error for the
    /// whole batch. Candidate ids are generated here.
    ///
    /// # Errors
    /// Connection or HTTP failures; an unknown control group.
    pub async fn preview_pose_candidates(
        &self,
        control_group: &str,
        candidates: Vec<(Option<String>, PreviewPose)>,
    ) -> Result<Vec<hebbian_contracts::PosePreviewCandidateResult>> {
        let request = PosePreviewBatchRequest {
            control_group: control_group.to_owned(),
            poses: candidates
                .into_iter()
                .map(|(label, pose)| PosePreviewCandidate {
                    id: uuid::Uuid::new_v4().to_string(),
                    label,
                    pose,
                })
                .collect(),
        };
        let response = self.preview_poses(&request).await?;
        if response.results.len() != request.poses.len() {
            return Err(Error::Connection("Unexpected preview result count".into()));
        }
        let mut results_by_id: BTreeMap<_, _> = response
            .results
            .into_iter()
            .map(|candidate| (candidate.id.clone(), candidate))
            .collect();
        request
            .poses
            .iter()
            .map(|candidate| {
                results_by_id
                    .remove(&candidate.id)
                    .ok_or_else(|| Error::Connection("missing preview candidate result".into()))
            })
            .collect()
    }

    pub(crate) async fn control_group_state(
        &self,
        control_group: &str,
    ) -> Result<hebbian_contracts::ControlGroupState> {
        self.state()
            .await?
            .control_groups
            .into_iter()
            .find(|candidate| candidate.control_group == control_group)
            .ok_or_else(|| Error::Refused {
                reason: RejectionReason::InvalidTarget,
                detail: format!("The server has no control group {control_group}"),
            })
    }

    /// Read the control group's current tool orientation.
    ///
    /// # Errors
    /// The control group has no tool feedback or the state is unavailable.
    pub async fn current_orientation(&self, control_group: &str) -> Result<PoseOrientation> {
        let tool = self.control_group_state(control_group).await?.tool;
        tool.map(|tool| PoseOrientation::Quaternion {
            quaternion: tool.quaternion,
        })
        .ok_or_else(|| Error::Refused {
            reason: RejectionReason::NotEnabled,
            detail: format!("{control_group} has no pose yet; is it enabled?"),
        })
    }

    /// Wait for the named execution to finish through the server's completion route.
    /// The event stream is independent of this wait.
    ///
    /// # Errors
    /// [`Error::Http`] when the server no longer remembers it.
    pub async fn wait_for_job_run(&self, job_run_id: &str) -> Result<JobRun> {
        loop {
            if let Some(record) =
                retry_operation_request(|| self.wait_job_run_completion(job_run_id)).await?
            {
                return Ok(record);
            }
        }
    }

    /// Ask the server to cancel an accepted job; waits for a reconnect like
    /// any request. Follow with [`RuaClient::wait_for_job_run`] to see it end.
    ///
    /// # Errors
    /// [`Error::Connection`] when the server stays unreachable or
    /// [`Error::Http`] when it cannot confirm the request.
    pub async fn cancel_job_run(&self, job_run_id: &str) -> Result<()> {
        self.cancel_job_run_http(job_run_id).await
    }

    /// Report a model-loop event to the viewer's live run.
    ///
    /// # Errors
    /// [`Error::Connection`] when not connected; callers usually ignore it.
    pub async fn record_run_event(&self, event: RunEvent) -> Result<()> {
        self.record_run_event_http(&event).await
    }

    /// Report trace spans: running ones as they start, then finished.
    ///
    /// # Errors
    /// As [`RuaClient::record_run_event`].
    pub async fn record_run_spans(&self, spans: Vec<TraceSpan>) -> Result<()> {
        self.record_run_spans_http(&hebbian_contracts::RunSpansRequest { spans })
            .await
    }
}

async fn retry_operation_request<Reply, RequestFuture: Future<Output = Result<Reply>> + Send>(
    request: impl Fn() -> RequestFuture + Send,
) -> Result<Reply> {
    retry_operation_request_within(REPLY_TIMEOUT, request).await
}

/// Repeat a request until it is answered. Each attempt names the same operation,
/// so a later attempt follows the work that an earlier one started.
async fn retry_operation_request_within<
    Reply,
    RequestFuture: Future<Output = Result<Reply>> + Send,
>(
    time_limit: Duration,
    request: impl Fn() -> RequestFuture + Send,
) -> Result<Reply> {
    let retries = request
        .retry(hebbian_contracts::Backoff::new(Duration::from_secs(1)))
        .sleep(tokio::time::sleep)
        .when(|error| matches!(error, Error::Connection(_)));
    tokio::time::timeout(time_limit, retries)
        .await
        .map_err(|_| Error::Connection("Server operation request timed out".to_owned()))?
}

fn completed(record: CommandRecord) -> Result<CommandRecord> {
    match record.outcome() {
        Some(CommandOutcome::Completed) => Ok(record),
        Some(outcome) => Err(Error::Incomplete {
            outcome,
            detail: record.detail().map(str::to_owned),
            record: Box::new(record),
        }),
        None => Err(Error::Connection("the command never finished".to_owned())),
    }
}
