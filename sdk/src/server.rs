#[path = "generated/server_commands.rs"]
mod commands;
#[path = "http.rs"]
mod http;

pub use http::CameraJpeg;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use backon::{ConstantBuilder, Retryable as _};
use hebbian_contracts::{
    ArmRecord, CommandAnswer, CommandCancellationRequest, CommandOutcome, CommandRecord,
    CommandSubmissionRequest, ContinueJobRequest, GroupCommandSubmissionRequest, Job, JobRun,
    LeaseCameraReport, LeaseHolder, LeaseRefusal, LeaseRevokeRequest, LeaseStatus, LeaseToken,
    MoveArmsCommand, OnInterruption, PoseOrientation, PosePreviewBatchRequest,
    PosePreviewCandidate, PoseProjection, PreviewAnswer, PreviewPose, RejectionReason,
    RobotCommand, RobotState, RunCompiledJobRequest, RunEvent, ServerInstance, StartJobRequest,
    TraceContext, TraceSpan,
};
use tokio::sync::{broadcast, watch};

use crate::authentication::ServerAuthentication;
use crate::connection::{
    DiagnosticReporter, EVENT_STREAM_CLOSED, HandshakeError, RunUpdate, Shared,
};
use crate::error::{Error, Result};

pub const DEFAULT_SERVER: &str = "http://127.0.0.1:8792";
/// Default address of the direct media listener, for clients opting out of forwarding.
pub const DEFAULT_MEDIA_SERVER: &str = "http://127.0.0.1:8781";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a command's outcome is awaited across a lost connection.
const DISCONNECT_PATIENCE: Duration = Duration::from_secs(30);

/// Where to connect and what to resume.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// The server's HTTP base URL.
    pub server: String,
    /// Resume the run telemetry stream after this sequence number; `Some(0)`
    /// replays everything retained, `None` starts at the newest record.
    pub run_after: Option<u64>,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            server: DEFAULT_SERVER.to_owned(),
            run_after: None,
        }
    }
}

/// What a command carries beyond its arm and body.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommandOptions {
    /// The operation identity to use for retries, status, and cancellation.
    pub operation_id: Option<uuid::Uuid>,
    /// Optional joint acceleration cap for planned arm moves, in rad/s².
    pub max_joint_acceleration: Option<f64>,
    /// Optional joint jerk cap for planned arm moves, in rad/s³.
    pub max_joint_jerk: Option<f64>,
    /// The caller's trace context; the command's record carries it.
    pub trace_context: Option<TraceContext>,
    pub job_trace_context: Option<hebbian_contracts::JobTraceContext>,
    /// Per arm, the revision the caller last read (`ArmState::revision`); the
    /// server refuses a command as `StaleRevision` once that arm's revision has
    /// moved on, so nothing acts on an interrupted view of the world.
    pub expected_revisions: BTreeMap<String, u64>,
}

/// What a client asks for when it acquires or takes the lease on every arm.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LeaseRequest {
    pub holder: LeaseHolder,
    pub label: String,
    /// Cameras the holder cannot work without.
    pub required_cameras: Vec<String>,
    pub on_interruption: OnInterruption,
}

impl LeaseRequest {
    #[must_use]
    pub fn new(holder: LeaseHolder, label: impl Into<String>) -> Self {
        Self {
            holder,
            label: label.into(),
            required_cameras: Vec::new(),
            on_interruption: OnInterruption::default(),
        }
    }
}

struct EventReader {
    task: tokio::task::JoinHandle<()>,
    runtime: tokio::runtime::Handle,
}

impl Drop for EventReader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A connection to a server. Cheap to clone; its event stream closes when the last
/// clone (and every [`LeaseGuard`]) is dropped.
#[derive(Clone)]
pub struct RuaClient {
    pub(crate) shared: Arc<Shared>,
    reader: Arc<EventReader>,
    http: reqwest::Client,
    server: String,
}

/// Optional metadata for a source job submission.
#[derive(Debug, Default)]
pub struct JobSubmissionOptions {
    pub capture_cameras: Vec<hebbian_contracts::SnapshotName>,
    pub demonstration_label: Option<String>,
    pub trace_context: Option<hebbian_contracts::JobTraceContext>,
}

/// An accepted job run bound to the server instance that admitted it.
pub struct JobRunHandle {
    server: RuaClient,
    instance_id: String,
    job_run_id: String,
}

impl JobRunHandle {
    #[must_use]
    pub fn id(&self) -> &str {
        &self.job_run_id
    }

    #[must_use]
    pub fn server_instance_id(&self) -> &str {
        &self.instance_id
    }

    /// # Errors
    /// The server changed or no longer retains this execution.
    pub async fn status(&self) -> Result<JobRun> {
        self.server
            .inspect_instance_run(&self.instance_id, &self.job_run_id)
            .await
    }

    /// # Errors
    /// The server changed or cannot report completion.
    pub async fn wait(&self) -> Result<JobRun> {
        loop {
            if let Some(record) = retry_operation_request(|| {
                self.server
                    .wait_instance_job_run_completion(&self.instance_id, &self.job_run_id)
            })
            .await?
            {
                return Ok(record);
            }
        }
    }

    /// # Errors
    /// The server changed or cannot cancel the execution.
    pub async fn cancel(&self) -> Result<()> {
        self.server
            .cancel_instance_job_run(&self.instance_id, &self.job_run_id)
            .await
    }
}

impl RuaClient {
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

    /// Connect to a server at its HTTP base URL, such as `http://127.0.0.1:8792`.
    ///
    /// # Errors
    /// [`Error::Connection`] when the server cannot be reached.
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

    /// Connect through a gateway using an optional bearer token scoped to the server origin.
    ///
    /// # Errors
    /// The options or token are invalid, or the server cannot be reached.
    pub async fn connect_with_token(
        options: ConnectOptions,
        bearer_token: Option<&str>,
    ) -> Result<(Self, broadcast::Receiver<RunUpdate>)> {
        let (server, run_updates) = Self::open_with_token(options, bearer_token)?;
        server.wait_until_connected().await?;
        Ok((server, run_updates))
    }

    /// Connect with a credential provider called before authenticated requests and event reconnects.
    ///
    /// # Errors
    /// The options are invalid or the server handshake could not complete.
    pub async fn connect_with_token_provider<F, Fut>(
        options: ConnectOptions,
        provider: F,
    ) -> Result<(Self, broadcast::Receiver<RunUpdate>)>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<String>> + Send + 'static,
    {
        let url = Self::server_url(&options)?;
        let (server, updates) = Self::open_authenticated(
            options,
            ServerAuthentication::refreshing(url, provider),
            None,
        )?;
        server.wait_until_connected().await?;
        Ok((server, updates))
    }

    /// Start the event reader on the current Tokio runtime. Call
    /// `wait_until_connected` to await the first handshake.
    ///
    /// # Errors
    /// The server URL is invalid or the HTTP client could not be built.
    pub fn open(options: ConnectOptions) -> Result<(Self, broadcast::Receiver<RunUpdate>)> {
        Self::open_with_token(options, None)
    }

    /// Start the event reader with an optional bearer token scoped to the server origin.
    ///
    /// # Errors
    /// The server URL or token is invalid or the HTTP client could not be built.
    pub fn open_with_token(
        options: ConnectOptions,
        bearer_token: Option<&str>,
    ) -> Result<(Self, broadcast::Receiver<RunUpdate>)> {
        let authentication = ServerAuthentication::new(&Self::server_url(&options)?, bearer_token)?;
        Self::open_authenticated(options, authentication, None)
    }

    /// Open a connection whose background warnings go to the caller's logger.
    ///
    /// The reporter runs on Tokio and should return promptly.
    ///
    /// # Errors
    /// The server URL or token is invalid or the HTTP client could not be built.
    pub fn open_with_diagnostic_reporter(
        options: ConnectOptions,
        bearer_token: Option<&str>,
        reporter: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<(Self, broadcast::Receiver<RunUpdate>)> {
        let authentication = ServerAuthentication::new(&Self::server_url(&options)?, bearer_token)?;
        Self::open_authenticated(options, authentication, Some(Box::new(reporter)))
    }

    fn server_url(options: &ConnectOptions) -> Result<reqwest::Url> {
        let url = reqwest::Url::parse(&options.server)
            .map_err(|error| Error::Connection(error.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Error::Connection(
                "expected an http:// or https:// URL".into(),
            ));
        }
        Ok(url)
    }

    fn open_authenticated(
        options: ConnectOptions,
        authentication: ServerAuthentication,
        diagnostic_reporter: Option<DiagnosticReporter>,
    ) -> Result<(Self, broadcast::Receiver<RunUpdate>)> {
        let mut server = options.server;
        server.truncate(server.trim_end_matches('/').len());
        let http = authentication
            .configure(reqwest::Client::builder().timeout(REPLY_TIMEOUT))
            .build()?;
        let shared = Arc::new(
            Shared::new(server.clone(), options.run_after, authentication)
                .with_diagnostic_reporter(diagnostic_reporter),
        );
        let run_updates = shared.subscribe_run();
        let task = Arc::clone(&shared);
        let runtime = tokio::runtime::Handle::current();
        let reader = runtime.spawn(async move { task.keep_connected().await });
        let server = Self {
            shared,
            reader: Arc::new(EventReader {
                task: reader,
                runtime,
            }),
            http,
            server,
        };
        Ok((server, run_updates))
    }

    /// Stop the event reader and lease renewal for this server and its clones.
    /// A held lease is marked lost locally and expires on the server unless
    /// explicitly returned. Direct HTTP operations remain available.
    pub fn close_event_stream(&self) {
        let lease_lost = self.shared.close_event_stream();
        self.reader.task.abort();
        if lease_lost {
            // WHY: The caller may hold a read borrow on the lease-loss watch.
            let shared = Arc::clone(&self.shared);
            self.reader.runtime.spawn(async move {
                shared.publish_lease_loss_status();
            });
        }
    }

    /// Wait for the first usable stream handshake.
    ///
    /// # Errors
    /// The event stream was closed, the initial connection failed, or the deadline elapsed.
    pub async fn wait_until_connected(&self) -> Result<()> {
        // INVARIANT: A refused connection fails at once; a slow one gets CONNECT_TIMEOUT.
        let connected = tokio::time::timeout(
            CONNECT_TIMEOUT,
            self.shared
                .wait_for(crate::connection::Inner::handshake_result),
        )
        .await
        .map_err(|_| Error::Connection(format!("no connection to {}", self.shared.url)))?;
        connected.map_err(|error| match error {
            HandshakeError::Closed => Error::Connection(EVENT_STREAM_CLOSED.into()),
            HandshakeError::Refused(error) => Error::Connection(format!(
                "no server answered at {}: {error}. Check that `serve` is running and the server URL and port are right",
                self.shared.url
            )),
        })
    }

    /// The server's latest state: pushed ten times a second, so this is cached.
    ///
    /// # Errors
    /// [`Error::Timeout`] when no state arrives or [`Error::Connection`] when the event stream is closed.
    pub async fn state(&self) -> Result<RobotState> {
        tokio::time::timeout(CONNECT_TIMEOUT, self.wait_for_live_state(|_| true))
            .await
            .map_err(|_| Error::Timeout("the server state"))?
    }

    /// Waits for a state frame that satisfies `predicate`, for example every arm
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
        loop {
            let (cursor, state) = self
                .shared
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
            self.shared.wait_for_observation(cursor).await;
        }
    }

    /// Current state frame and reconnect generation, captured under one lock.
    #[must_use]
    pub fn observation_cursor(&self) -> (u64, u64) {
        self.shared.observation_cursor()
    }

    /// Wait until a state frame arrives or the connection drops.
    pub async fn wait_for_observation(&self, cursor: (u64, u64)) {
        self.shared.wait_for_observation(cursor).await;
    }

    /// Wait for the next sequence snapshot after a caller's last revision.
    ///
    /// # Errors
    /// [`Error::Connection`] when the event stream is closed.
    pub async fn next_job_run(&self, revision: u64) -> Result<(u64, Option<JobRun>)> {
        self.shared
            .wait_for(|inner| {
                if inner.stream_closed() {
                    return Some(Err(Error::Connection(EVENT_STREAM_CLOSED.into())));
                }
                (inner.job_run_revision > revision)
                    .then(|| Ok((inner.job_run_revision, inner.job_run.clone())))
            })
            .await
    }

    /// Who holds the lease now, if anyone.
    ///
    /// # Errors
    /// As [`RuaClient::state`].
    pub async fn lease_status(&self) -> Result<Option<LeaseStatus>> {
        Ok(self.state().await?.lease)
    }

    /// Flips to true when this connection's lease ended: taken, revoked,
    /// returned for an interruption, lapsed or disconnected.
    #[must_use]
    pub fn lease_lost(&self) -> watch::Receiver<bool> {
        self.shared.subscribe_lease_lost()
    }

    /// The current or most recent job, as the server pushes it. A slow reader
    /// sees the newest value, not every intermediate one. The channel closes
    /// when the event reader closes.
    #[must_use]
    pub fn job_run_updates(&self) -> watch::Receiver<Option<JobRun>> {
        self.shared.subscribe_job_run()
    }

    /// Live run telemetry from now on; use [`RuaClient::connect_with`] to resume.
    /// The channel closes when the event reader closes.
    #[must_use]
    pub fn run_updates(&self) -> broadcast::Receiver<RunUpdate> {
        self.shared.subscribe_run()
    }

    /// Acquire the lease on every arm for this connection. The server retains
    /// it while the connection is alive, so holding the guard is enough;
    /// await [`LeaseGuard::return_lease`] to return it; dropping the guard only
    /// attempts a background release. The arms keep doing what they were told.
    ///
    /// # Errors
    /// [`Error::LeaseHeldElsewhere`] when someone else holds the lease.
    pub async fn acquire_lease(&self, request: LeaseRequest) -> Result<LeaseGuard> {
        self.request_lease(request, false).await
    }

    /// Take the lease from whoever holds it, stopping every arm first.
    ///
    /// # Errors
    /// Connection failures, or the arms could not be stopped.
    pub async fn take_lease(&self, request: LeaseRequest) -> Result<LeaseGuard> {
        self.request_lease(request, true).await
    }

    async fn request_lease(&self, request: LeaseRequest, take: bool) -> Result<LeaseGuard> {
        let Some(acquisition_generation) = self.shared.reserve_lease_acquisition() else {
            return Err(Error::Connection(
                "this client already holds or is acquiring a lease, or is disconnected".into(),
            ));
        };
        let mut acquisition = LeaseAcquisition {
            server: self,
            phase: LeaseAcquisitionPhase::Reserved,
        };
        let submission = hebbian_contracts::LeaseAcquireRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            server_instance_id: self.get_server_instance().await?.id,
            request: hebbian_contracts::LeaseRequest {
                holder: request.holder,
                label: request.label,
                required_cameras: request
                    .required_cameras
                    .into_iter()
                    .map(hebbian_contracts::SnapshotName::try_from)
                    .collect::<std::result::Result<_, _>>()?,
                on_interruption: request.on_interruption,
            },
            take,
        };
        let deadline = tokio::time::Instant::now() + REPLY_TIMEOUT;
        let grant = loop {
            match self.acquire_lease_http(&submission).await {
                Ok(grant) => break grant,
                Err(Error::Http { status: 409, body }) => {
                    if let Ok(LeaseRefusal::Held { status }) = serde_json::from_str(&body) {
                        return Err(Error::LeaseHeldElsewhere(Some(Box::new(status))));
                    }
                    return Err(Error::Http { status: 409, body });
                }
                Err(Error::Connection(_)) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(error) => return Err(error),
            }
        };
        let token = LeaseToken {
            lease_token: grant.lease_token.clone(),
        };
        acquisition.phase = LeaseAcquisitionPhase::Granted(grant.lease_token.clone());
        let lease_duration = Duration::try_from_secs_f64(grant.lease_seconds)
            .ok()
            .filter(|duration| {
                !duration.is_zero() && std::time::Instant::now().checked_add(*duration).is_some()
            })
            .ok_or_else(|| {
                Error::Connection(format!(
                    "invalid granted lease duration: {}",
                    grant.lease_seconds
                ))
            })?;
        let installation = self.renew_lease_http(&token).await.and_then(|()| {
            if self
                .shared
                .install_lease(acquisition_generation, grant.lease_token.clone())
            {
                Ok(())
            } else {
                Err(Error::Connection(
                    "the server connection was lost while acquiring the lease".into(),
                ))
            }
        });
        if let Err(error) = installation {
            if self.release_lease_http(&token).await.is_ok() {
                acquisition.phase = LeaseAcquisitionPhase::Reserved;
            }
            return Err(error);
        }
        acquisition.phase = LeaseAcquisitionPhase::Installed;
        let renewal = self.start_lease_renewal(grant.lease_token.clone(), lease_duration);
        Ok(LeaseGuard {
            server: self.clone(),
            lease_token: grant.lease_token,
            lease_seconds: grant.lease_seconds,
            status: grant.status,
            renewal,
        })
    }

    fn release_lease_in_background(&self, lease_token: String) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let server = self.clone();
            runtime.spawn(async move {
                let _ = server.release_lease_http(&LeaseToken { lease_token }).await;
            });
        }
    }

    fn start_lease_renewal(
        &self,
        token: String,
        lease_duration: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let server = self.clone();
        tokio::spawn(async move {
            let interval = (lease_duration / 3).max(Duration::from_millis(100));
            let renew = async {
                loop {
                    tokio::time::sleep(interval).await;
                    let Some(observable) = server.shared.observes_lease(&token) else {
                        break;
                    };
                    let failure = if observable {
                        match tokio::time::timeout(
                            interval,
                            server.renew_lease_http(&LeaseToken {
                                lease_token: token.clone(),
                            }),
                        )
                        .await
                        {
                            Ok(Ok(())) => continue,
                            Ok(Err(Error::Http { status, .. })) => format!("HTTP {status}"),
                            Ok(Err(_)) => "request failed".to_owned(),
                            Err(_) => format!("timed out after {} ms", interval.as_millis()),
                        }
                    } else {
                        "server observations are unavailable".to_owned()
                    };
                    if server.shared.lose_lease_if_held_by(&token) {
                        server.shared.warn_diagnostic(&format!(
                            "Lease renewal failed ({failure}). The local control lease was lost."
                        ));
                    }
                    break;
                }
            };
            tokio::select! {
                () = server.shared.wait_for_lease_loss(&token) => {}
                () = renew => {}
            }
        })
    }

    /// Revoke the current holder and wait for the server to confirm the stop.
    ///
    /// # Errors
    /// The server could not be reached or refused to revoke the lease.
    pub async fn revoke_lease(&self) -> Result<()> {
        let held_token = self.shared.lease_token();
        let request = LeaseRevokeRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            server_instance_id: self.get_server_instance().await?.id,
        };
        retry_operation_request(|| self.revoke_lease_http(&request)).await?;
        if let Some(token) = held_token {
            self.shared.lose_lease_if_held_by(&token);
        }
        Ok(())
    }

    async fn run_single_submission(
        &self,
        arm: &str,
        command: RobotCommand,
        options: CommandOptions,
        expected_lease: Option<&str>,
    ) -> Result<Vec<ArmRecord>> {
        let lease_token = self.shared.lease_token();
        if expected_lease.is_some_and(|expected| lease_token.as_deref() != Some(expected)) {
            return Err(Error::Refused {
                reason: RejectionReason::LeaseHeldElsewhere,
                detail: "The lease is no longer held".into(),
            });
        }
        if lease_token.is_none()
            && !matches!(
                command,
                RobotCommand::Enable
                    | RobotCommand::Disable
                    | RobotCommand::Stop
                    | RobotCommand::ClearFault
                    | RobotCommand::ApproveRecovery
            )
        {
            return Err(Error::Refused {
                reason: RejectionReason::LeaseHeldElsewhere,
                detail: "The lease is no longer held".into(),
            });
        }
        let submission = CommandSubmissionRequest {
            operation_id: options
                .operation_id
                .unwrap_or_else(uuid::Uuid::new_v4)
                .to_string(),
            server_instance_id: self.get_server_instance().await?.id,
            arm: arm.to_owned(),
            command,
            lease_token,
            expected_revision: options.expected_revisions.get(arm).copied(),
            trace_context: options.trace_context,
        };
        self.submit_and_finish_command(
            &submission.operation_id,
            &submission.server_instance_id,
            submission
                .lease_token
                .as_ref()
                .map(|token| OperationCancellation {
                    id: submission.operation_id.clone(),
                    authorization: CommandCancellationRequest {
                        server_instance_id: submission.server_instance_id.clone(),
                        lease_token: token.clone(),
                    },
                }),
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
        cancellation: Option<OperationCancellation>,
        submit: impl Fn() -> SubmissionFuture + Send,
    ) -> Result<Vec<ArmRecord>> {
        let mut pending = PendingHttpCommand::new(self, cancellation);
        match retry_operation_request(submit).await {
            Ok(CommandAnswer::Accepted { .. }) => {}
            Ok(CommandAnswer::Refused { reason, detail }) => {
                pending.disarm();
                return Err(Error::Refused { reason, detail });
            }
            Err(error) => {
                if matches!(error, Error::Http { .. }) {
                    pending.disarm();
                }
                return Err(error);
            }
        }

        let instance = ServerInstance {
            id: server_instance_id.to_owned(),
            supports_operation_completion: None,
        };
        let completion = loop {
            if let Some(completion) =
                retry_operation_request(|| self.wait_operation_http(operation_id, &instance))
                    .await?
            {
                break completion;
            }
        };
        pending.disarm();
        let sequence = completion.state_sequence.parse().map_err(|_| {
            Error::Connection("Invalid server completion event sequence".to_owned())
        })?;
        tokio::time::timeout(
            REPLY_TIMEOUT,
            self.shared
                .wait_for_state_event(server_instance_id, sequence),
        )
        .await
        .map_err(|_| Error::Timeout("the server state after command completion"))?;
        Ok(completion.records)
    }

    fn accepted_records(&self, answer: CommandAnswer) -> Result<Vec<ArmRecord>> {
        match answer {
            CommandAnswer::Refused { reason, detail } => Err(Error::Refused { reason, detail }),
            CommandAnswer::Accepted { records } => {
                self.shared.update(|inner| {
                    for arm_record in &records {
                        inner.keep_record(arm_record.clone());
                    }
                });
                Ok(records)
            }
        }
    }

    /// [`RuaClient::run`] with a trace context and expected revisions.
    ///
    /// # Errors
    /// As [`RuaClient::run`].
    pub(crate) async fn run_with(
        &self,
        arm: &str,
        command: RobotCommand,
        options: CommandOptions,
    ) -> Result<CommandRecord> {
        self.run_with_lease(arm, command, options, None).await
    }

    async fn run_with_lease(
        &self,
        arm: &str,
        command: RobotCommand,
        options: CommandOptions,
        expected_lease: Option<&str>,
    ) -> Result<CommandRecord> {
        let [finished]: [ArmRecord; 1] = self
            .run_single_submission(arm, command, options, expected_lease)
            .await?
            .try_into()
            .map_err(|_| Error::Connection("expected one finished record".into()))?;
        completed(finished.record)
    }

    /// Run one of the server's power or recovery commands.
    ///
    /// # Errors
    /// Motion requires a lease. Other failures are reported by the server.
    pub async fn run_server_command(
        &self,
        arm: &str,
        command: RobotCommand,
        options: CommandOptions,
    ) -> Result<CommandRecord> {
        match command {
            RobotCommand::Enable
            | RobotCommand::Disable
            | RobotCommand::Stop
            | RobotCommand::ClearFault
            | RobotCommand::ApproveRecovery => self.run_with(arm, command, options).await,
            _ => Err(Error::Refused {
                reason: RejectionReason::LeaseHeldElsewhere,
                detail: "Motion requires a lease guard".into(),
            }),
        }
    }

    /// Wait for a command's record to finish, across reconnects.
    ///
    /// # Errors
    /// [`Error::Connection`] when the event stream closes before the record arrives
    /// or the server stays unreachable for 30 s.
    pub async fn wait_for_outcome(&self, command_id: &str) -> Result<CommandRecord> {
        let finished = self.shared.wait_for(|inner| {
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
        let ArmRecord {
            arm: command_arm,
            record,
        } = tokio::select! {
            record = finished => record?,
            () = self.unreachable_too_long() => {
                return Err(Error::Connection(format!(
                    "{} has been unreachable for too long",
                    self.shared.url
                )));
            }
        };
        // CONSTRAINT: The server shows a command as its arm's last command only once it finished and
        // its resting sample was handled, so a state read afterwards shows where the arm
        // came to rest. Commands that finish in one cycle show only the latest, so the
        // wait ends at that arm's last command that finished at or after this one. A lost
        // connection ends it too.
        let finished_unix_nano = record.finished_unix_nano();
        self.shared
            .wait_for(|inner| {
                let Some(state) = &inner.state else {
                    return (!inner.is_connected()).then_some(());
                };
                let arm = state.arms.iter().find(|arm| arm.arm == command_arm)?;
                if arm
                    .active_command
                    .as_ref()
                    .is_some_and(|active| active.command_id.as_str() == command_id)
                {
                    return None;
                }
                arm.last_command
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

    async fn unreachable_too_long(&self) {
        self.shared
            .wait_for_continuous_disconnect(DISCONNECT_PATIENCE)
            .await;
    }

    /// Where an arm would take the tool toward a pose; nothing moves.
    ///
    /// # Errors
    /// [`Error::Refused`] when no joints reach the pose.
    pub async fn preview_pose(&self, arm: &str, pose: PreviewPose) -> Result<PoseProjection> {
        let results = self
            .preview_pose_candidates(arm, vec![(None, pose)])
            .await?;
        let [result] = <[_; 1]>::try_from(results)
            .map_err(|_| Error::Connection("Unexpected preview result count".into()))?;
        match result.answer {
            PreviewAnswer::Projected { projection } => Ok(*projection),
            PreviewAnswer::Refused { reason, detail } => Err(Error::Refused { reason, detail }),
        }
    }

    /// Where an arm would take the tool toward each of several independent poses, in input
    /// order; nothing moves. Each answer is a projection or a refusal, never an error for the
    /// whole batch. Candidate ids are generated here.
    ///
    /// # Errors
    /// Connection or HTTP failures; an unknown arm.
    pub async fn preview_pose_candidates(
        &self,
        arm: &str,
        candidates: Vec<(Option<String>, PreviewPose)>,
    ) -> Result<Vec<hebbian_contracts::PosePreviewCandidateResult>> {
        let request = PosePreviewBatchRequest {
            arm: arm.to_owned(),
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

    pub(crate) async fn arm_state(&self, arm: &str) -> Result<hebbian_contracts::ArmState> {
        self.state()
            .await?
            .arms
            .into_iter()
            .find(|candidate| candidate.arm == arm)
            .ok_or_else(|| Error::Refused {
                reason: RejectionReason::InvalidTarget,
                detail: format!("The server has no arm {arm}"),
            })
    }

    async fn current_orientation(&self, arm: &str) -> Result<PoseOrientation> {
        let tool = self.arm_state(arm).await?.tool;
        tool.map(|tool| PoseOrientation::Quaternion {
            quaternion: tool.quaternion,
        })
        .ok_or_else(|| Error::Refused {
            reason: RejectionReason::NotEnabled,
            detail: format!("{arm} has no pose yet; is it enabled?"),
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
    /// [`Error::Connection`] when the server stays unreachable.
    pub async fn cancel_job_run(&self, job_run_id: &str) -> Result<()> {
        match self.cancel_job_run_http(job_run_id).await {
            Err(Error::Http { status: 404, .. }) if !job_run_id.contains('~') => Ok(()),
            result => result,
        }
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

/// The lease on the arms, held by one connection. Dropping it attempts to return
/// the lease in the background; use [`Self::return_lease`] to await its release.
pub struct LeaseGuard {
    pub(crate) server: RuaClient,
    lease_token: String,
    lease_seconds: f64,
    status: LeaseStatus,
    renewal: tokio::task::JoinHandle<()>,
}

impl LeaseGuard {
    ///
    /// # Errors
    /// The lease is stale, the server refused the command, or the command did not complete.
    pub async fn run_with_lease(
        &self,
        arm: &str,
        command: RobotCommand,
        options: CommandOptions,
    ) -> Result<CommandRecord> {
        self.server
            .run_with_lease(arm, command, options, Some(&self.lease_token))
            .await
    }
    /// Move several arms together, planned before any moves; one refusal refuses
    /// all, and if one arm does not complete the others stop. Dropping the
    /// future requests cancellation of the submitted group in the background.
    ///
    /// # Errors
    /// As [`RuaClient::run_with`]; the first arm that did not complete is reported.
    pub async fn run_arms(&self, command: MoveArmsCommand) -> Result<Vec<ArmRecord>> {
        self.run_arms_with(command, CommandOptions::default()).await
    }

    /// [`RuaClient::run_arms`] with a trace context and expected revisions.
    ///
    /// # Errors
    /// As [`RuaClient::run_arms`].
    pub async fn run_arms_with(
        &self,
        command: MoveArmsCommand,
        options: CommandOptions,
    ) -> Result<Vec<ArmRecord>> {
        let finished = self.run_arms_records(command, options).await?;
        for arm_record in &finished {
            completed(arm_record.record.clone())?;
        }
        Ok(finished)
    }

    ///
    /// # Errors
    /// The server refused the group or the connection failed before all outcomes arrived.
    pub async fn run_arms_records(
        &self,
        command: MoveArmsCommand,
        options: CommandOptions,
    ) -> Result<Vec<ArmRecord>> {
        let submission = GroupCommandSubmissionRequest {
            operation_id: options
                .operation_id
                .unwrap_or_else(uuid::Uuid::new_v4)
                .to_string(),
            server_instance_id: self.server.get_server_instance().await?.id,
            command,
            lease_token: Some(self.lease_token.clone()),
            trace_context: options.trace_context,
            expected_revisions: options.expected_revisions,
        };
        self.server
            .submit_and_finish_command(
                &submission.operation_id,
                &submission.server_instance_id,
                Some(OperationCancellation {
                    id: submission.operation_id.clone(),
                    authorization: CommandCancellationRequest {
                        server_instance_id: submission.server_instance_id.clone(),
                        lease_token: self.lease_token.clone(),
                    },
                }),
                || self.server.submit_group_command_http(&submission),
            )
            .await
    }

    /// As [`RuaClient::move_to_pose`], but `None` keeps the tool's current orientation.
    /// # Errors
    /// As [`RuaClient::run_with`].
    pub async fn move_to_pose_keeping_orientation(
        &self,
        arm: &str,
        position: [f64; 3],
        orientation: Option<PoseOrientation>,
        max_joint_speed: Option<hebbian_contracts::JointSpeed>,
    ) -> Result<CommandRecord> {
        self.move_to_pose_keeping_orientation_with(
            arm,
            position,
            orientation,
            max_joint_speed,
            CommandOptions::default(),
        )
        .await
    }

    /// As [`Self::move_to_pose_keeping_orientation`], with the command's options.
    /// # Errors
    /// As [`RuaClient::run_with`].
    pub async fn move_to_pose_keeping_orientation_with(
        &self,
        arm: &str,
        position: [f64; 3],
        orientation: Option<PoseOrientation>,
        max_joint_speed: Option<hebbian_contracts::JointSpeed>,
        options: CommandOptions,
    ) -> Result<CommandRecord> {
        let orientation = match orientation {
            Some(orientation) => orientation,
            None => self.server.current_orientation(arm).await?,
        };
        self.move_to_pose_with(arm, position, orientation, max_joint_speed, options)
            .await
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

    /// Submit an ordered job under this connection's lease and
    /// return its server-assigned identifier.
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

    /// Start a sequence and bind follow-up requests to its admitting instance.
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
        let submission = StartJobRequest {
            purpose,
            trace_context: options.trace_context,
            request_id: uuid::Uuid::new_v4().to_string(),
            server_instance_id: self.server.get_server_instance().await?.id,
            lease_token: self.lease_token.clone(),
            job,
            capture_cameras: options.capture_cameras,
            await_first_admission: false,
            demonstration_label: options.demonstration_label,
        };
        let job_run_id =
            retry_operation_request(|| self.server.start_job_http(&submission)).await?;
        Ok(JobRunHandle {
            server: self.server.clone(),
            instance_id: submission.server_instance_id,
            job_run_id,
        })
    }

    /// Replace a retained execution's unattempted steps and return a server-bound handle.
    ///
    /// # Errors
    /// The prior execution is still running or unavailable, the replacement is invalid,
    /// or the server refuses admission.
    pub async fn continue_job_execution(
        &self,
        prior_job_run_id: &str,
        remaining: Job,
        capture_cameras: Vec<hebbian_contracts::SnapshotName>,
        purpose: String,
    ) -> Result<JobRunHandle> {
        self.continue_job_execution_with_trace(
            prior_job_run_id,
            remaining,
            capture_cameras,
            None,
            purpose,
        )
        .await
    }

    /// Continue a job with trace metadata for the new run.
    ///
    /// # Errors
    /// The prior execution or replacement is invalid, or the server refuses admission.
    pub async fn continue_job_execution_with_trace(
        &self,
        prior_job_run_id: &str,
        remaining: Job,
        capture_cameras: Vec<hebbian_contracts::SnapshotName>,
        trace_context: Option<hebbian_contracts::JobTraceContext>,
        purpose: String,
    ) -> Result<JobRunHandle> {
        let submission = ContinueJobRequest {
            purpose,
            trace_context,
            request_id: uuid::Uuid::new_v4().to_string(),
            server_instance_id: self.server.get_server_instance().await?.id,
            lease_token: self.lease_token.clone(),
            prior_job_run_id: prior_job_run_id.to_owned(),
            remaining,
            capture_cameras,
        };
        let job_run_id =
            retry_operation_request(|| self.server.continue_job_http(&submission)).await?;
        Ok(JobRunHandle {
            server: self.server.clone(),
            instance_id: submission.server_instance_id,
            job_run_id,
        })
    }

    /// Submit a retained compilation with fresh authority and live admission checks.
    ///
    /// # Errors
    /// The compilation expired, became incompatible, or the lease is no longer current.
    pub async fn start_compiled_job(
        &self,
        compilation_id: &str,
        expected_revisions: BTreeMap<String, u64>,
        purpose: String,
    ) -> Result<String> {
        self.submit_compiled_job(compilation_id, expected_revisions, None, purpose)
            .await
    }

    /// Continue from an explicitly selected unattempted suffix of a finished execution.
    ///
    /// # Errors
    /// The prefix changed, an attempted step would repeat, or normal submission checks fail.
    pub async fn continue_compiled_job(
        &self,
        compilation_id: &str,
        expected_revisions: BTreeMap<String, u64>,
        continuation: hebbian_contracts::JobContinuation,
        purpose: String,
    ) -> Result<String> {
        self.submit_compiled_job(
            compilation_id,
            expected_revisions,
            Some(continuation),
            purpose,
        )
        .await
    }

    ///
    /// # Errors
    /// The compilation or lease is no longer valid, or the server refused admission.
    pub async fn submit_compiled_job(
        &self,
        compilation_id: &str,
        expected_revisions: BTreeMap<String, u64>,
        continuation: Option<hebbian_contracts::JobContinuation>,
        purpose: String,
    ) -> Result<String> {
        Ok(self
            .start_compiled_job_execution(compilation_id, expected_revisions, continuation, purpose)
            .await?
            .job_run_id)
    }

    /// Start a sequence and bind follow-up requests to its admitting instance.
    /// # Errors
    /// The server refused admission or could not be reached.
    pub async fn start_compiled_job_execution(
        &self,
        compilation_id: &str,
        expected_revisions: BTreeMap<String, u64>,
        continuation: Option<hebbian_contracts::JobContinuation>,
        purpose: String,
    ) -> Result<JobRunHandle> {
        self.start_compiled_job_execution_with_trace(
            compilation_id,
            expected_revisions,
            continuation,
            None,
            purpose,
        )
        .await
    }

    /// Start a compiled job with trace metadata for the run.
    ///
    /// # Errors
    /// The compilation or lease is invalid, or the server refuses admission.
    pub async fn start_compiled_job_execution_with_trace(
        &self,
        compilation_id: &str,
        expected_revisions: BTreeMap<String, u64>,
        continuation: Option<hebbian_contracts::JobContinuation>,
        trace_context: Option<hebbian_contracts::JobTraceContext>,
        purpose: String,
    ) -> Result<JobRunHandle> {
        let submission = RunCompiledJobRequest {
            purpose,
            trace_context,
            request_id: uuid::Uuid::new_v4().to_string(),
            server_instance_id: self.server.get_server_instance().await?.id,
            compilation_id: compilation_id.to_owned(),
            continuation,
            lease_token: self.lease_token.clone(),
            expected_revisions,
        };
        let job_run_id =
            retry_operation_request(|| self.server.run_compiled_job_http(&submission)).await?;
        Ok(JobRunHandle {
            server: self.server.clone(),
            instance_id: submission.server_instance_id,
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
        purpose: String,
    ) -> Result<JobRun> {
        self.start_compiled_job_execution(compilation_id, expected_revisions, None, purpose)
            .await?
            .wait()
            .await
    }

    /// Submit a command with a caller-selected identity and return its admission answer.
    ///
    /// # Errors
    /// Returns an error if the server cannot be reached or refuses the command.
    pub async fn send_operation(
        &self,
        arm: &str,
        operation_id: uuid::Uuid,
        command: RobotCommand,
        expected_revision: Option<u64>,
    ) -> Result<Vec<ArmRecord>> {
        let submission = CommandSubmissionRequest {
            operation_id: operation_id.to_string(),
            server_instance_id: self.server.get_server_instance().await?.id,
            arm: arm.to_owned(),
            command,
            lease_token: Some(self.lease_token.clone()),
            expected_revision,
            trace_context: None,
        };
        let mut pending = PendingHttpCommand::new(
            self.client(),
            Some(OperationCancellation {
                id: submission.operation_id.clone(),
                authorization: CommandCancellationRequest {
                    server_instance_id: submission.server_instance_id.clone(),
                    lease_token: self.lease_token.clone(),
                },
            }),
        );
        let answer =
            retry_operation_request(|| self.server.submit_command_http(&submission)).await?;
        pending.disarm();
        self.server.accepted_records(answer)
    }

    /// Update a stream with a strictly increasing sequence within the operation.
    ///
    /// # Errors
    /// Returns an error if the server cannot be reached or refuses the goal.
    pub async fn update_stream_goal(
        &self,
        operation_id: uuid::Uuid,
        sequence: u32,
        joints: Vec<f64>,
        gripper_opening: Option<hebbian_contracts::GripperOpening>,
        expected_revision: Option<u64>,
    ) -> Result<Vec<ArmRecord>> {
        let answer = self
            .server
            .update_stream_goal_http(
                &operation_id.to_string(),
                &hebbian_contracts::StreamGoalUpdateRequest {
                    server_instance_id: self.server.get_server_instance().await?.id,
                    lease_token: self.lease_token.clone(),
                    sequence,
                    joints,
                    gripper_opening,
                    expected_revision,
                },
            )
            .await?;
        self.server.accepted_records(answer)
    }

    /// Release a streaming job step. Wait for the job to confirm that braking succeeded.
    ///
    /// # Errors
    /// The server is unavailable or the stream cannot be released by this lease.
    pub async fn finish_stream(&self, operation_id: uuid::Uuid) -> Result<Vec<ArmRecord>> {
        let answer = self
            .server
            .finish_stream_http(
                &operation_id.to_string(),
                &hebbian_contracts::FinishStreamRequest {
                    server_instance_id: self.server.get_server_instance().await?.id,
                    lease_token: self.lease_token.clone(),
                },
            )
            .await?;
        self.server.accepted_records(answer)
    }

    /// Cancel the exact operation, including while admission is pending.
    ///
    /// # Errors
    /// Returns an error if the lease or the operation is no longer recognized.
    pub async fn cancel_operation(&self, operation_id: uuid::Uuid) -> Result<()> {
        self.server
            .cancel_operation_http(
                &operation_id.to_string(),
                &CommandCancellationRequest {
                    server_instance_id: self.server.get_server_instance().await?.id,
                    lease_token: self.lease_token.clone(),
                },
            )
            .await
    }

    /// The server this guard's lease lives on; commands sent through it run
    /// under the lease.
    #[must_use]
    pub fn client(&self) -> &RuaClient {
        &self.server
    }

    #[must_use]
    pub fn lease_seconds(&self) -> f64 {
        self.lease_seconds
    }

    #[must_use]
    pub fn status(&self) -> &LeaseStatus {
        &self.status
    }

    /// Resolves when the lease was taken, revoked, returned for an
    /// interruption, lapsed, or the connection dropped.
    pub async fn lost(&self) {
        self.server
            .shared
            .wait_for_lease_loss(&self.lease_token)
            .await;
    }

    /// Wait for a revision-stamped observation under this lease.
    ///
    /// # Errors
    /// As [`LeaseGuard::report_camera`].
    pub async fn wait_for_observation(
        &self,
        mut selection: hebbian_contracts::ObservationRequest,
        arm: &str,
        timeout_milliseconds: u32,
    ) -> Result<hebbian_contracts::ObservationAnswer> {
        selection.wait = Some(hebbian_contracts::ObservationWait {
            arm: arm.to_owned(),
            lease_token: self.lease_token.clone(),
            timeout_milliseconds,
        });
        self.server
            .capture_observation_http(&selection)
            .await
            .map_err(lease_checked_http_error)
    }

    /// Report whether a camera the lease requires gives frames; a fresh frame
    /// clears its interlock.
    ///
    /// # Errors
    /// [`Error::Refused`] as `lease_held_elsewhere` once this lease is not
    /// current, or [`Error::Connection`].
    pub async fn report_camera(&self, camera: &str, available: bool) -> Result<()> {
        self.server
            .report_lease_camera_http(&LeaseCameraReport {
                lease_token: self.lease_token.clone(),
                camera: hebbian_contracts::SnapshotName::try_from(camera.to_owned())?,
                available,
            })
            .await
            .map_err(lease_checked_http_error)
    }

    /// Stop an arm only while this lease is current; refused as
    /// `lease_held_elsewhere` once it is not.
    ///
    /// # Errors
    /// As [`LeaseGuard::report_camera`].
    pub async fn stop_arm(&self, arm: &str) -> Result<()> {
        self.server
            .stop_leased_arm_http(
                arm,
                &LeaseToken {
                    lease_token: self.lease_token.clone(),
                },
            )
            .await
            .map_err(lease_checked_http_error)
    }

    /// Stop the recording only while this lease is current.
    ///
    /// # Errors
    /// As [`LeaseGuard::report_camera`].
    pub async fn stop_recording(&self) -> Result<()> {
        self.server
            .stop_recording_for_lease(&LeaseToken {
                lease_token: self.lease_token.clone(),
            })
            .await
    }

    /// Give the lease up and wait for the server to acknowledge it.
    /// The arms keep doing what they were told.
    ///
    /// # Errors
    /// Returns an error if the release request fails. The local lease is cleared
    /// and a single best-effort release retry runs in the background.
    pub async fn return_lease(&self) -> Result<()> {
        self.renewal.abort();
        let result = self
            .server
            .release_lease_http(&LeaseToken {
                lease_token: self.lease_token.clone(),
            })
            .await;
        self.clear_local_lease();
        match result {
            Ok(()) | Err(Error::Http { status: 409, .. }) => Ok(()),
            Err(error) => {
                self.release_in_background();
                Err(error)
            }
        }
    }

    fn release_in_background(&self) {
        self.server
            .release_lease_in_background(self.lease_token.clone());
    }

    fn clear_local_lease(&self) -> bool {
        self.server
            .shared
            .release_lease_if_held_by(&self.lease_token)
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.renewal.abort();
        if self.clear_local_lease() {
            self.release_in_background();
        }
    }
}

async fn retry_operation_request<Reply, RequestFuture: Future<Output = Result<Reply>> + Send>(
    request: impl Fn() -> RequestFuture + Send,
) -> Result<Reply> {
    let retry_delay = Duration::from_millis(100);
    let deadline = tokio::time::Instant::now() + REPLY_TIMEOUT;
    let attempt = || {
        let request = request();
        async move {
            tokio::time::timeout_at(deadline, request)
                .await
                .map_err(|_| Error::Connection("Server operation request timed out".to_owned()))?
        }
    };
    attempt
        .retry(
            ConstantBuilder::new()
                .with_delay(retry_delay)
                .without_max_times(),
        )
        .sleep(tokio::time::sleep)
        .when(|error| {
            matches!(error, Error::Connection(_))
                && tokio::time::Instant::now() + retry_delay < deadline
        })
        .await
}

struct OperationCancellation {
    id: String,
    authorization: CommandCancellationRequest,
}

/// Cancel a leased submission if the caller stops waiting for completion.
struct PendingHttpCommand {
    server: RuaClient,
    cancellation: Option<OperationCancellation>,
}

impl PendingHttpCommand {
    fn new(server: &RuaClient, cancellation: Option<OperationCancellation>) -> Self {
        Self {
            server: server.clone(),
            cancellation,
        }
    }

    fn disarm(&mut self) {
        self.cancellation = None;
    }
}

impl Drop for PendingHttpCommand {
    fn drop(&mut self) {
        if let Some(cancellation) = self.cancellation.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let server = self.server.clone();
            runtime.spawn(async move {
                let _ = server
                    .cancel_operation_http(&cancellation.id, &cancellation.authorization)
                    .await;
            });
        }
    }
}

enum LeaseAcquisitionPhase {
    Reserved,
    Granted(String),
    Installed,
}

/// A grant stays owned by its acquisition until the connection installs it.
struct LeaseAcquisition<'a> {
    server: &'a RuaClient,
    phase: LeaseAcquisitionPhase,
}

impl Drop for LeaseAcquisition<'_> {
    fn drop(&mut self) {
        match std::mem::replace(&mut self.phase, LeaseAcquisitionPhase::Installed) {
            LeaseAcquisitionPhase::Reserved => self.server.shared.finish_lease_acquisition(),
            LeaseAcquisitionPhase::Granted(token) => {
                self.server.shared.finish_lease_acquisition();
                self.server.release_lease_in_background(token);
            }
            LeaseAcquisitionPhase::Installed => {}
        }
    }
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

fn lease_checked_http_error(error: Error) -> Error {
    match error {
        Error::Http { status: 403, body } => Error::Refused {
            reason: RejectionReason::LeaseHeldElsewhere,
            detail: body,
        },
        other => other,
    }
}
